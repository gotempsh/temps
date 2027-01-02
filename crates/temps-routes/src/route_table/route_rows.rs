// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The rows a route-table rebuild looks up by id: environments, their current
//! deployments, those deployments' containers, and projects.
//!
//! A rebuild walks every environment address, environment and custom domain,
//! and each one needs the same four rows. Reading them one at a time is four
//! statements per address, so a rebuild's round trips grew with the size of
//! the install. Here each loading phase first names the ids its loop is about
//! to look up (`read_*`), they are read in one statement per table, and the
//! loop's lookups (`environment`, `deployment`, `project`, `containers`) are
//! answered from memory.
//!
//! A lookup whose id no phase named still works: it reads that one row the
//! way the loop used to and counts it. So forgetting an id in a `read_*` call
//! costs a statement, never a route.

use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, IntoSimpleExpr, QueryFilter, QueryOrder, QueryTrait, Select,
};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use temps_entities::{deployment_containers, deployments, environments, projects};
use tracing::warn;

/// `column = ANY(<ids>)`, with the ids bound as one text parameter.
///
/// The statement is the same whatever the number of ids: one prepared
/// statement and one round trip for ten rows or a hundred thousand, and no
/// `IN (...)` list to run into the 65,535 bind-parameter limit.
fn id_in<C: ColumnTrait>(column: C, ids: &[i32]) -> SimpleExpr {
    let mut list = String::with_capacity(ids.len() * 7);
    for (index, id) in ids.iter().enumerate() {
        if index > 0 {
            list.push(',');
        }
        // Writing to a `String` cannot fail.
        let _ = write!(list, "{id}");
    }
    Expr::cust_with_exprs(
        "$1 = ANY(string_to_array($2, ',')::int4[])",
        [column.into_simple_expr(), Expr::val(list).into()],
    )
}

/// Run `query` and decode its rows one at a time.
///
/// A statement that fails is an error. A row that cannot be decoded (a value
/// written by a newer release, say) is left out and logged: read on its own,
/// as these rows used to be, such a row was dropped, and only that row. Its
/// id is then remembered as having no row.
async fn decodable_rows<E: EntityTrait>(
    db: &DatabaseConnection,
    query: Select<E>,
    table: &'static str,
) -> Result<Vec<E::Model>, DbErr> {
    let results = db.query_all(query.build(db.get_database_backend())).await?;
    let mut rows = Vec::with_capacity(results.len());
    for result in &results {
        match E::Model::from_query_result(result, "") {
            Ok(row) => rows.push(row),
            Err(error) => warn!(
                table,
                id = result.try_get::<i32>("", "id").ok(),
                %error,
                "Left a row that could not be decoded out of the route table"
            ),
        }
    }
    Ok(rows)
}

/// The ids in `ids` that `read` has no answer for yet, each once, in order.
fn unread<V>(read: &HashMap<i32, V>, ids: impl IntoIterator<Item = i32>) -> Vec<i32> {
    let mut unread: Vec<i32> = ids
        .into_iter()
        .filter(|id| !read.contains_key(id))
        .collect();
    unread.sort_unstable();
    unread.dedup();
    unread
}

/// The containers a deployment's routes are built from.
///
/// Retain paused containers' port metadata to distinguish workers from
/// unavailable web applications. Backend construction separately excludes
/// paused deployments, even when a container status is stale.
fn container_query(paused: bool) -> Select<deployment_containers::Entity> {
    let query = deployment_containers::Entity::find()
        .filter(deployment_containers::Column::DeletedAt.is_null());
    if paused {
        return query;
    }
    query.filter(
        Condition::any()
            .add(deployment_containers::Column::ContainerPort.is_null())
            .add(deployment_containers::Column::Status.is_null())
            .add(deployment_containers::Column::Status.eq("running")),
    )
}

fn is_paused(deployment: &deployments::Model) -> bool {
    deployment.state == "paused"
}

/// What a test asks of the next rebuilds' row reads and learns from the last.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RouteRowsProbe {
    /// Read every row with its own statement, as rebuilds did before.
    pub(crate) per_row_only: std::sync::atomic::AtomicBool,
    /// [`RouteRows::per_row_reads`] of the last rebuild that read its routes.
    pub(crate) per_row_reads: std::sync::atomic::AtomicUsize,
}

/// Rows read for one rebuild. `None` records an id that was read and has no
/// row (a deleted environment, a dangling reference), so it is not read again.
#[derive(Default)]
pub(super) struct RouteRows {
    environments: HashMap<i32, Option<Arc<environments::Model>>>,
    deployments: HashMap<i32, Option<Arc<deployments::Model>>>,
    projects: HashMap<i32, Option<Arc<projects::Model>>>,
    /// By deployment id and whether it was read as a paused deployment: the
    /// two are read with different filters (`container_query`).
    containers: HashMap<(i32, bool), Arc<Vec<deployment_containers::Model>>>,
    /// Lookups no `read_*` call covered, each answered with its own statement.
    per_row_reads: usize,
    /// Skip every set read, so each lookup reads its own row as rebuilds did
    /// before this module: the reference the set reads are compared against.
    #[cfg(test)]
    per_row_only: bool,
}

impl RouteRows {
    #[cfg(test)]
    pub(super) fn per_row_only() -> Self {
        Self {
            per_row_only: true,
            ..Self::default()
        }
    }

    fn set_reads_enabled(&self) -> bool {
        #[cfg(test)]
        if self.per_row_only {
            return false;
        }
        true
    }

    /// How many lookups had to read their own row.
    pub(super) fn per_row_reads(&self) -> usize {
        self.per_row_reads
    }

    /// Read the live (not soft-deleted) environments among `ids` that were
    /// not read yet.
    pub(super) async fn read_environments(
        &mut self,
        db: &DatabaseConnection,
        ids: impl IntoIterator<Item = i32>,
    ) -> Result<(), DbErr> {
        let ids = unread(&self.environments, ids);
        if ids.is_empty() || !self.set_reads_enabled() {
            return Ok(());
        }
        let query = environments::Entity::find()
            .filter(id_in(environments::Column::Id, &ids))
            .filter(environments::Column::DeletedAt.is_null());
        let rows = decodable_rows(db, query, "environments").await?;
        self.environments
            .extend(ids.into_iter().map(|id| (id, None)));
        for row in rows {
            self.environments.insert(row.id, Some(Arc::new(row)));
        }
        Ok(())
    }

    /// Read the deployments among `ids` that were not read yet, whatever
    /// their state.
    pub(super) async fn read_deployments(
        &mut self,
        db: &DatabaseConnection,
        ids: impl IntoIterator<Item = i32>,
    ) -> Result<(), DbErr> {
        let ids = unread(&self.deployments, ids);
        if ids.is_empty() || !self.set_reads_enabled() {
            return Ok(());
        }
        let query = deployments::Entity::find().filter(id_in(deployments::Column::Id, &ids));
        let rows = decodable_rows(db, query, "deployments").await?;
        self.deployments
            .extend(ids.into_iter().map(|id| (id, None)));
        for row in rows {
            self.deployments.insert(row.id, Some(Arc::new(row)));
        }
        Ok(())
    }

    /// Read the projects among `ids` that were not read yet.
    pub(super) async fn read_projects(
        &mut self,
        db: &DatabaseConnection,
        ids: impl IntoIterator<Item = i32>,
    ) -> Result<(), DbErr> {
        let ids = unread(&self.projects, ids);
        if ids.is_empty() || !self.set_reads_enabled() {
            return Ok(());
        }
        let query = projects::Entity::find().filter(id_in(projects::Column::Id, &ids));
        let rows = decodable_rows(db, query, "projects").await?;
        self.projects.extend(ids.into_iter().map(|id| (id, None)));
        for row in rows {
            self.projects.insert(row.id, Some(Arc::new(row)));
        }
        Ok(())
    }

    /// Read the routable containers of the deployments among `ids` that were
    /// read (`read_deployments`) and whose containers were not read yet. A
    /// deployment's containers are read once per rebuild, so every hostname
    /// of an environment is built from the same replicas.
    pub(super) async fn read_containers(
        &mut self,
        db: &DatabaseConnection,
        ids: impl IntoIterator<Item = i32>,
    ) -> Result<(), DbErr> {
        if !self.set_reads_enabled() {
            return Ok(());
        }
        let mut live = Vec::new();
        let mut paused = Vec::new();
        for id in ids {
            let Some(Some(deployment)) = self.deployments.get(&id) else {
                continue;
            };
            let paused_deployment = is_paused(deployment);
            if self.containers.contains_key(&(id, paused_deployment)) {
                continue;
            }
            if paused_deployment {
                paused.push(id);
            } else {
                live.push(id);
            }
        }
        for (paused_deployments, mut ids) in [(false, live), (true, paused)] {
            ids.sort_unstable();
            ids.dedup();
            if ids.is_empty() {
                continue;
            }
            // Ordered so a deployment's replicas keep one order from a
            // rebuild to the next.
            let rows = container_query(paused_deployments)
                .filter(id_in(deployment_containers::Column::DeploymentId, &ids))
                .order_by_asc(deployment_containers::Column::Id)
                .all(db)
                .await?;
            let mut by_deployment: HashMap<i32, Vec<deployment_containers::Model>> =
                HashMap::with_capacity(ids.len());
            for row in rows {
                by_deployment
                    .entry(row.deployment_id)
                    .or_default()
                    .push(row);
            }
            for id in ids {
                let containers = by_deployment.remove(&id).unwrap_or_default();
                self.containers
                    .insert((id, paused_deployments), Arc::new(containers));
            }
        }
        Ok(())
    }

    /// Read what serving current deployments takes: each `(deployment id,
    /// project id)` pair's deployment, its containers and its project.
    pub(super) async fn read_serving(
        &mut self,
        db: &DatabaseConnection,
        serving: impl IntoIterator<Item = (i32, i32)>,
    ) -> Result<(), DbErr> {
        let (deployments, projects): (Vec<i32>, Vec<i32>) = serving.into_iter().unzip();
        self.read_deployments(db, deployments.iter().copied())
            .await?;
        self.read_containers(db, deployments).await?;
        self.read_projects(db, projects).await
    }

    /// An environment already read, without reading it: for choosing which
    /// rows the next `read_*` call needs.
    pub(super) fn known_environment(&self, id: i32) -> Option<&Arc<environments::Model>> {
        self.environments.get(&id)?.as_ref()
    }

    /// The live environment `id`. As the per-row read it replaces, a failed
    /// read of one row answers `None`.
    pub(super) async fn environment(
        &mut self,
        db: &DatabaseConnection,
        id: i32,
    ) -> Option<Arc<environments::Model>> {
        if let Some(read) = self.environments.get(&id) {
            return read.clone();
        }
        self.per_row_reads += 1;
        let row = environments::Entity::find_by_id(id)
            .filter(environments::Column::DeletedAt.is_null())
            .one(db)
            .await
            .ok()
            .flatten()
            .map(Arc::new)?;
        self.environments.insert(id, Some(Arc::clone(&row)));
        Some(row)
    }

    /// The deployment `id`. As the per-row read it replaces, a failed read of
    /// one row answers `None`.
    pub(super) async fn deployment(
        &mut self,
        db: &DatabaseConnection,
        id: i32,
    ) -> Option<Arc<deployments::Model>> {
        if let Some(read) = self.deployments.get(&id) {
            return read.clone();
        }
        self.per_row_reads += 1;
        let row = deployments::Entity::find_by_id(id)
            .one(db)
            .await
            .ok()
            .flatten()
            .map(Arc::new)?;
        self.deployments.insert(id, Some(Arc::clone(&row)));
        Some(row)
    }

    /// The project `id`. As the per-row read it replaces, a failed read of
    /// one row answers `None`.
    pub(super) async fn project(
        &mut self,
        db: &DatabaseConnection,
        id: i32,
    ) -> Option<Arc<projects::Model>> {
        if let Some(read) = self.projects.get(&id) {
            return read.clone();
        }
        self.per_row_reads += 1;
        let row = projects::Entity::find_by_id(id)
            .one(db)
            .await
            .ok()
            .flatten()
            .map(Arc::new)?;
        self.projects.insert(id, Some(Arc::clone(&row)));
        Some(row)
    }

    /// The routable containers of `deployment`. A failed read fails the
    /// rebuild, as it always did.
    pub(super) async fn containers(
        &mut self,
        db: &DatabaseConnection,
        deployment: &deployments::Model,
    ) -> Result<Arc<Vec<deployment_containers::Model>>, DbErr> {
        let paused = is_paused(deployment);
        if let Some(read) = self.containers.get(&(deployment.id, paused)) {
            return Ok(Arc::clone(read));
        }
        self.per_row_reads += 1;
        let rows = container_query(paused)
            .filter(deployment_containers::Column::DeploymentId.eq(deployment.id))
            .all(db)
            .await?;
        Ok(Arc::new(rows))
    }
}

#[cfg(test)]
mod tests {
    //! The set reads against a mock database (what they bind, what they
    //! remember, how they fail), then against a real one: a rebuild that
    //! reads a set at a time builds the table a rebuild that reads a row at a
    //! time builds, with a number of statements that does not depend on how
    //! many environments there are.

    use super::super::{
        BackendType, CachedPeerTable, OnDemandConfigEntry, RouteInfo, RouteLoadError,
        SleepingEnvironmentEntry,
    };
    use super::*;
    use sea_orm::{
        ActiveModelBehavior, ActiveModelTrait, Database, DatabaseBackend, IntoMockRow,
        MockDatabase, Set, Statement, Value,
    };
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use temps_entities::deployment_config::DeploymentConfig;
    use temps_entities::deployments::DeploymentMetadata;
    use temps_entities::preset::{ComposePublicPort, DockerComposeConfig, Preset, PresetConfig};
    use temps_entities::upstream_config::UpstreamList;
    use temps_entities::{environment_domains, project_custom_domains, settings};
    use temps_test_utils::TestDatabase;

    const PREVIEW_DOMAIN: &str = "preview.example.com";

    fn environment_row(id: i32) -> environments::Model {
        let now = chrono::Utc::now();
        serde_json::from_value(serde_json::json!({
            "id": id, "project_id": id, "name": "production", "slug": "production",
            "subdomain": format!("app-{id}"), "host": "", "upstreams": [],
            "current_deployment_id": id, "created_at": now, "updated_at": now,
            "is_preview": false, "protected": false, "sleeping": false,
            "shield_exempt_paths": []
        }))
        .expect("an environment row")
    }

    fn deployment_row(id: i32, state: &str) -> deployments::Model {
        let now = chrono::Utc::now();
        serde_json::from_value(serde_json::json!({
            "id": id, "project_id": id, "environment_id": id, "slug": format!("dep-{id}"),
            "state": state, "created_at": now, "updated_at": now,
            "docker_socket_mounted": false
        }))
        .expect("a deployment row")
    }

    fn container_row(id: i32, deployment_id: i32) -> deployment_containers::Model {
        let now = chrono::Utc::now();
        deployment_containers::Model {
            id,
            deployment_id,
            container_id: format!("container-{id}"),
            container_name: format!("container-{id}"),
            container_port: Some(3000),
            health_state: "unknown".to_string(),
            health_checked_at: None,
            health_detail: None,
            host_port: Some(10_000 + id),
            image_name: None,
            status: Some("running".to_string()),
            service_name: None,
            created_at: now,
            deployed_at: now,
            ready_at: Some(now),
            deleted_at: None,
            node_id: None,
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: Some(now),
            cpu_limit_cores: None,
            port_bindings: None,
        }
    }

    /// The statements a mock connection ran, in order.
    fn statements(db: DatabaseConnection) -> Vec<sea_orm::Statement> {
        db.into_transaction_log()
            .into_iter()
            .flat_map(|transaction| transaction.statements().to_vec())
            .collect()
    }

    #[tokio::test]
    async fn a_set_read_binds_its_ids_as_one_parameter_and_remembers_the_missing_ones() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![environment_row(2)]])
            .into_connection();
        let mut rows = RouteRows::default();

        rows.read_environments(&db, [3, 2, 2, 5])
            .await
            .expect("the set read");

        assert_eq!(rows.environment(&db, 2).await.map(|row| row.id), Some(2));
        // No live row: remembered, so the lookup does not read it again.
        assert!(rows.environment(&db, 3).await.is_none());
        assert!(rows.known_environment(5).is_none());
        assert_eq!(rows.per_row_reads(), 0);

        let statements = statements(db);
        assert_eq!(statements.len(), 1, "{statements:?}");
        let statement = &statements[0];
        assert!(
            statement
                .sql
                .contains(r#""environments"."id" = ANY(string_to_array($1, ',')::int4[])"#),
            "{}",
            statement.sql
        );
        assert!(
            statement.sql.contains(r#""deleted_at" IS NULL"#),
            "a soft-deleted environment is not routed: {}",
            statement.sql
        );
        assert_eq!(
            statement.values.as_ref().map(|values| values.0.clone()),
            Some(vec![Value::from("2,3,5")])
        );
    }

    #[tokio::test]
    async fn a_row_that_cannot_be_decoded_is_left_out_and_the_others_are_read() {
        // The second row has no column but its id, as a row holding a value
        // this build does not know would fail to decode.
        let undecodable = BTreeMap::from([("id", Value::from(2))]);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                deployment_row(1, "completed").into_mock_row(),
                undecodable.into_mock_row(),
                deployment_row(3, "completed").into_mock_row(),
            ]])
            .into_connection();
        let mut rows = RouteRows::default();

        rows.read_deployments(&db, [1, 2, 3])
            .await
            .expect("one bad row must not fail the set read");

        assert_eq!(rows.deployment(&db, 1).await.map(|row| row.id), Some(1));
        assert_eq!(rows.deployment(&db, 3).await.map(|row| row.id), Some(3));
        // Dropped, as its own read dropped it, and not read again.
        assert!(rows.deployment(&db, 2).await.is_none());
        assert_eq!(rows.per_row_reads(), 0);
        assert_eq!(statements(db).len(), 1);
    }

    #[tokio::test]
    async fn rows_already_read_are_not_read_again() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![deployment_row(1, "completed")]])
            .append_query_results([vec![container_row(10, 1)]])
            .append_query_results([Vec::<projects::Model>::new()])
            .into_connection();
        let mut rows = RouteRows::default();

        rows.read_serving(&db, [(1, 7)]).await.expect("first read");
        // A later phase names the same deployment and project, and nothing.
        rows.read_serving(&db, [(1, 7), (1, 7)])
            .await
            .expect("second read");
        rows.read_serving(&db, []).await.expect("empty read");
        rows.read_environments(&db, []).await.expect("empty read");

        let deployment = rows.deployment(&db, 1).await.expect("deployment 1");
        assert_eq!(
            rows.containers(&db, &deployment)
                .await
                .expect("containers")
                .len(),
            1
        );
        assert!(rows.project(&db, 7).await.is_none());
        assert_eq!(rows.per_row_reads(), 0);
        assert_eq!(statements(db).len(), 3);
    }

    #[tokio::test]
    async fn paused_and_live_deployments_read_their_containers_with_their_own_filter() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                deployment_row(1, "completed"),
                deployment_row(2, "paused"),
                deployment_row(4, "completed"),
            ]])
            .append_query_results([vec![container_row(10, 1), container_row(11, 1)]])
            .append_query_results([vec![container_row(20, 2)]])
            .append_query_results([Vec::<projects::Model>::new()])
            .into_connection();
        let mut rows = RouteRows::default();

        // Deployment 3 does not exist; deployment 4 has no container.
        rows.read_serving(&db, [(1, 1), (2, 1), (3, 1), (4, 1)])
            .await
            .expect("the set reads");

        let live = rows.deployment(&db, 1).await.expect("deployment 1");
        let paused = rows.deployment(&db, 2).await.expect("deployment 2");
        let empty = rows.deployment(&db, 4).await.expect("deployment 4");
        assert!(rows.deployment(&db, 3).await.is_none());
        let ids = |containers: Arc<Vec<deployment_containers::Model>>| -> Vec<i32> {
            containers.iter().map(|container| container.id).collect()
        };
        assert_eq!(
            ids(rows.containers(&db, &live).await.expect("live")),
            [10, 11]
        );
        assert_eq!(
            ids(rows.containers(&db, &paused).await.expect("paused")),
            [20]
        );
        assert!(rows
            .containers(&db, &empty)
            .await
            .expect("empty")
            .is_empty());
        assert_eq!(rows.per_row_reads(), 0);

        let statements = statements(db);
        assert_eq!(statements.len(), 4, "{statements:?}");
        let (live_sql, paused_sql) = (&statements[1].sql, &statements[2].sql);
        // Only running (or portless, or unreported) containers serve a live
        // deployment; a paused one keeps every container's port metadata.
        assert!(
            live_sql.contains(r#""container_port" IS NULL"#),
            "{live_sql}"
        );
        assert!(
            !paused_sql.contains(r#""container_port" IS NULL"#),
            "{paused_sql}"
        );
        for sql in [live_sql, paused_sql] {
            assert!(sql.contains(r#""deleted_at" IS NULL"#), "{sql}");
            assert!(
                sql.contains(r#""deployment_containers"."deployment_id" = ANY("#),
                "{sql}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_set_read_is_an_error_not_a_missing_row() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .into_connection();
        let mut rows = RouteRows::default();

        let error = rows
            .read_environments(&db, [1, 2])
            .await
            .expect_err("the set read must fail");

        assert!(error.to_string().contains("connection reset"), "{error}");
        // Nothing was recorded as read, least of all as missing.
        assert!(rows.environments.is_empty());
    }

    #[tokio::test]
    async fn a_lookup_no_set_read_covered_reads_its_own_row_and_is_counted() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![deployment_row(7, "completed")]])
            .append_query_results([vec![container_row(70, 7)]])
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .into_connection();
        let mut rows = RouteRows::default();

        let deployment = rows.deployment(&db, 7).await.expect("deployment 7");
        assert_eq!(rows.per_row_reads(), 1);
        // Found rows are kept, as the loops' own caches keep them.
        assert!(rows.deployment(&db, 7).await.is_some());
        assert_eq!(rows.per_row_reads(), 1);

        assert_eq!(
            rows.containers(&db, &deployment)
                .await
                .expect("containers")
                .len(),
            1
        );
        assert_eq!(rows.per_row_reads(), 2);

        // A failed read of one row answers "no row", as it always did, and
        // is not remembered: the next lookup reads again.
        assert!(rows.project(&db, 9).await.is_none());
        assert_eq!(rows.per_row_reads(), 3);
        assert!(!rows.projects.contains_key(&9));

        let statements = statements(db);
        assert_eq!(statements.len(), 3, "{statements:?}");
        assert!(
            !statements[0].sql.contains("string_to_array"),
            "{}",
            statements[0].sql
        );
    }

    #[tokio::test]
    async fn the_per_row_reference_reads_nothing_as_a_set() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let mut rows = RouteRows::per_row_only();

        rows.read_environments(&db, [1]).await.expect("no read");
        rows.read_serving(&db, [(1, 1)]).await.expect("no read");

        assert!(rows.known_environment(1).is_none());
        assert!(statements(db).is_empty());
    }

    fn served_route() -> RouteInfo {
        RouteInfo {
            backend: BackendType::StaticDir {
                path: "/srv/site".into(),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        }
    }

    #[tokio::test]
    async fn a_rebuild_whose_set_read_fails_keeps_the_routes_being_served() {
        let now = chrono::Utc::now();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings::Model {
                id: 1,
                data: serde_json::json!({ "preview_domain": PREVIEW_DOMAIN }),
                created_at: now,
                updated_at: now,
            }]])
            .append_query_results([Vec::<temps_entities::dns_managed_domains::Model>::new()])
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .append_query_results([vec![environment_domains::Model {
                id: 1,
                environment_id: 1,
                domain: "shop.example.com".into(),
                created_at: now,
                audience: "public".to_string(),
                private_range: None,
                private_node_id: None,
                private_listener: None,
                gate: None,
                gate_allow: None,
                gate_not_before: None,
                gate_access_provider_id: None,
                gate_access_app_id: None,
                gate_access_aud: None,
                private_via: None,
                private_service: None,
                generated_by_connector_id: None,
            }]])
            // The environments of those addresses cannot be read.
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .into_connection();
        let table = CachedPeerTable::new(Arc::new(db));
        table.insert_route_for_test("shop.example.com", served_route());

        let error = table
            .load_routes()
            .await
            .expect_err("the rebuild must fail");

        assert!(
            matches!(error, RouteLoadError::Database(_)),
            "unexpected error: {error}"
        );
        // Not an empty table, and not a table without this address: the one
        // that was being served.
        assert!(table.get_route("shop.example.com").is_some());
        assert!(!table.has_loaded());
    }

    async fn database_or_skip() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping route row test: Docker runtime unavailable: {error}");
                None
            }
            Err(error) => panic!("Could not create isolated test database: {error}"),
        }
    }

    /// A connection to the test schema that counts the statements it runs.
    async fn counting_connection(
        database: &TestDatabase,
    ) -> Result<(Arc<DatabaseConnection>, Arc<AtomicUsize>), DbErr> {
        let mut db = Database::connect(database.database_url.as_str()).await?;
        let statements = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&statements);
        db.set_metric_callback(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        Ok((Arc::new(db), statements))
    }

    struct App {
        project: projects::Model,
        environment: environments::Model,
        deployment: deployments::Model,
    }

    /// A project with one environment serving one deployment, and no
    /// container or address yet.
    async fn seed_app(db: &DatabaseConnection, name: &str) -> Result<App, DbErr> {
        let project = projects::ActiveModel {
            name: Set(name.to_string()),
            slug: Set(name.to_string()),
            preset: Set(Preset::Nixpacks),
            directory: Set(".".to_string()),
            main_branch: Set("main".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await?;
        let environment = environments::ActiveModel {
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set(format!("{name}-production")),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::default()),
            project_id: Set(project.id),
            ..Default::default()
        }
        .insert(db)
        .await?;
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("{name}-abc123")),
            state: Set("completed".to_string()),
            metadata: Set(Some(DeploymentMetadata::default())),
            ..Default::default()
        }
        .insert(db)
        .await?;
        let environment = environments::ActiveModel {
            id: Set(environment.id),
            current_deployment_id: Set(Some(deployment.id)),
            ..Default::default()
        }
        .update(db)
        .await?;
        Ok(App {
            project,
            environment,
            deployment,
        })
    }

    async fn seed_container(
        db: &DatabaseConnection,
        deployment_id: i32,
        name: &str,
        service: Option<&str>,
        container_port: Option<i32>,
        status: &str,
    ) -> Result<(), DbErr> {
        deployment_containers::ActiveModel {
            deployment_id: Set(deployment_id),
            container_id: Set(name.to_string()),
            container_name: Set(name.to_string()),
            container_port: Set(container_port),
            host_port: Set(container_port.map(|port| port + 20_000)),
            status: Set(Some(status.to_string())),
            service_name: Set(service.map(str::to_string)),
            deployed_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok(())
    }

    async fn seed_address(
        db: &DatabaseConnection,
        environment_id: i32,
        domain: &str,
        audience: &str,
    ) -> Result<(), DbErr> {
        environment_domains::ActiveModel {
            domain: Set(domain.to_string()),
            environment_id: Set(environment_id),
            audience: Set(audience.to_string()),
            // A private address says how it is served.
            private_via: Set((audience == "private").then(|| "listener".to_string())),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok(())
    }

    fn custom_domain(
        project_id: i32,
        environment_id: i32,
        domain: &str,
    ) -> project_custom_domains::ActiveModel {
        project_custom_domains::ActiveModel {
            domain: Set(domain.to_string()),
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            status: Set("active".to_string()),
            ..Default::default()
        }
    }

    async fn set_preview_domain(db: &DatabaseConnection) -> Result<(), DbErr> {
        let app_settings = temps_config::AppSettings {
            external_url: Some("https://console.example.com".to_string()),
            preview_domain: PREVIEW_DOMAIN.to_string(),
            ..Default::default()
        };
        settings::Entity::insert(settings::ActiveModel {
            id: Set(1),
            data: Set(app_settings.to_json()),
            ..settings::ActiveModel::new()
        })
        .on_conflict(
            sea_orm::sea_query::OnConflict::column(settings::Column::Id)
                .update_column(settings::Column::Data)
                .to_owned(),
        )
        .exec(db)
        .await?;
        Ok(())
    }

    /// An app with one running container, a stored address and a custom
    /// domain: the rows every loading phase looks up.
    async fn seed_plain_app(db: &DatabaseConnection, name: &str) -> Result<App, DbErr> {
        let app = seed_app(db, name).await?;
        seed_container(
            db,
            app.deployment.id,
            &format!("{name}-1"),
            None,
            Some(3000),
            "running",
        )
        .await?;
        seed_address(
            db,
            app.environment.id,
            &format!("{name}.apps.example.com"),
            "public",
        )
        .await?;
        custom_domain(
            app.project.id,
            app.environment.id,
            &format!("www.{name}.example.com"),
        )
        .insert(db)
        .await?;
        Ok(app)
    }

    fn route_line(route: &RouteInfo) -> String {
        let backend = match &route.backend {
            BackendType::Upstream { backends, .. } => {
                let mut replicas: Vec<String> = backends
                    .iter()
                    .map(|backend| {
                        format!(
                            "{} id={:?} name={:?} service={:?} node={:?} tier={} capacity={:?} \
                             probe={}",
                            backend.address,
                            backend.container_id,
                            backend.container_name,
                            backend.compose_service,
                            backend.node_id,
                            backend.tier,
                            backend.capacity,
                            backend.check_health
                        )
                    })
                    .collect();
                replicas.sort();
                format!("upstream {replicas:?}")
            }
            BackendType::StaticDir { path } => format!("static {path}"),
        };
        format!(
            "{backend} redirect={:?} status={:?} cert={} project={:?} environment={:?} \
             deployment={:?}",
            route.redirect_to,
            route.status_code,
            route.cert_eligible,
            route.project,
            route.environment,
            route.deployment
        )
    }

    fn sorted(lines: impl IntoIterator<Item = String>) -> String {
        let mut lines: Vec<String> = lines.into_iter().collect();
        lines.sort();
        format!("{lines:?}")
    }

    /// Everything a rebuild published, in an order that does not depend on
    /// hash maps: each route with its replicas and the rows it carries, the
    /// hosts with no live backend, private and gated addresses, owned hosts,
    /// and what the wake path and the idle sweep were handed.
    fn fingerprint(
        table: &CachedPeerTable,
        sleeping: &[SleepingEnvironmentEntry],
        on_demand: &[OnDemandConfigEntry],
    ) -> BTreeMap<String, String> {
        let snapshot = table.route_snapshot.load_full();
        let mut out = BTreeMap::new();
        for (kind, routes) in [
            ("route", &snapshot.legacy.exact),
            ("http", &snapshot.http_routes),
            ("tls", &snapshot.tls_routes),
        ] {
            for (host, route) in routes {
                out.insert(format!("{kind} {host}"), route_line(route));
            }
        }
        for (kind, hosts) in [
            ("unavailable", &snapshot.unavailable.exact),
            ("unavailable-wildcard", &snapshot.unavailable.wildcard_bases),
        ] {
            for (host, route) in hosts {
                out.insert(
                    format!("{kind} {host}"),
                    format!(
                        "{:?} project={:?} environment={:?} deployment={:?}",
                        route.reason, route.project, route.environment, route.deployment
                    ),
                );
            }
        }
        for (host, private) in &snapshot.private {
            out.insert(
                format!("private {host}"),
                format!("{} {:?}", route_line(&private.route), private.address),
            );
        }
        out.insert("gated".into(), sorted(snapshot.gated.keys().cloned()));
        out.insert("owned".into(), sorted(snapshot.owned_hosts.iter().cloned()));
        out.insert(
            "private-hosts".into(),
            sorted(snapshot.legacy.private_hosts.iter().cloned()),
        );
        out.insert(
            "sleeping-public".into(),
            sorted(snapshot.sleeping_public_hosts.iter().cloned()),
        );
        out.insert(
            "path-routes".into(),
            sorted(
                snapshot
                    .path_routes
                    .iter()
                    .map(|(environment, rules)| format!("{environment}:{}", rules.len())),
            ),
        );
        out.insert("certificates".into(), sorted(table.cert_eligible_hosts()));
        out.insert("probes".into(), snapshot.active_probes.len().to_string());
        out.insert(
            "sleeping".into(),
            sorted(sleeping.iter().map(|entry| format!("{entry:?}"))),
        );
        out.insert(
            "on-demand".into(),
            sorted(on_demand.iter().map(|entry| format!("{entry:?}"))),
        );
        out
    }

    struct Rebuild {
        table: BTreeMap<String, String>,
        per_row_reads: usize,
    }

    /// One rebuild on a fresh route table, reading a row at a time (as
    /// rebuilds did) or a set at a time.
    async fn rebuild(
        db: &Arc<DatabaseConnection>,
        per_row_only: bool,
    ) -> Result<Rebuild, RouteLoadError> {
        let table = CachedPeerTable::new(Arc::clone(db));
        table
            .route_rows_probe
            .per_row_only
            .store(per_row_only, Ordering::Release);
        let on_demand = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen = Arc::clone(&on_demand);
        table.set_on_sleeping_callback(Arc::new(move |_, configs| *seen.lock() = configs));
        let sleeping = table.load_routes().await?;
        let on_demand = on_demand.lock().clone();
        Ok(Rebuild {
            table: fingerprint(&table, &sleeping, &on_demand),
            per_row_reads: table.route_rows_probe.per_row_reads.load(Ordering::Acquire),
        })
    }

    fn compose_project(public_ports: &[(&str, u16)]) -> Option<PresetConfig> {
        Some(PresetConfig::DockerCompose(DockerComposeConfig {
            public_ports: public_ports
                .iter()
                .map(|(service, port)| ComposePublicPort {
                    service: (*service).to_string(),
                    port: *port,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }))
    }

    #[tokio::test]
    async fn set_reads_build_the_table_per_row_reads_build(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let db = database.db.as_ref();
        set_preview_domain(db).await?;

        // Served by two replicas, with a stored address, a custom domain and
        // a redirecting custom domain.
        let web = seed_plain_app(db, "web").await?;
        seed_container(db, web.deployment.id, "web-2", None, Some(3000), "running").await?;
        let mut redirect = custom_domain(web.project.id, web.environment.id, "old.example.com");
        redirect.redirect_to = Set(Some("https://www.web.example.com".to_string()));
        redirect.status_code = Set(Some(308));
        redirect.insert(db).await?;

        // Asleep, on demand: recorded for the wake path, never routed. A
        // Compose project, so its service hostnames wake it too.
        let sleepy = seed_plain_app(db, "sleepy").await?;
        projects::ActiveModel {
            id: Set(sleepy.project.id),
            preset_config: Set(compose_project(&[("web", 80)])),
            ..Default::default()
        }
        .update(db)
        .await?;
        environments::ActiveModel {
            id: Set(sleepy.environment.id),
            sleeping: Set(true),
            deployment_config: Set(Some(DeploymentConfig {
                on_demand: true,
                ..Default::default()
            })),
            ..Default::default()
        }
        .update(db)
        .await?;

        // Awake, on demand: handed to the idle sweep.
        let napper = seed_plain_app(db, "napper").await?;
        environments::ActiveModel {
            id: Set(napper.environment.id),
            deployment_config: Set(Some(DeploymentConfig {
                on_demand: true,
                ..Default::default()
            })),
            ..Default::default()
        }
        .update(db)
        .await?;

        // Paused, with a container still reported running.
        let paused = seed_plain_app(db, "paused").await?;
        deployments::ActiveModel {
            id: Set(paused.deployment.id),
            state: Set("paused".to_string()),
            ..Default::default()
        }
        .update(db)
        .await?;

        // Its only container stopped: answered 503, not routed.
        let down = seed_app(db, "down").await?;
        seed_container(
            db,
            down.deployment.id,
            "down-1",
            None,
            Some(3000),
            "stopped",
        )
        .await?;
        seed_address(db, down.environment.id, "down.apps.example.com", "public").await?;
        custom_domain(down.project.id, down.environment.id, "www.down.example.com")
            .insert(db)
            .await?;

        // A worker: containers, none with a port.
        let worker = seed_app(db, "worker").await?;
        seed_container(db, worker.deployment.id, "worker-1", None, None, "running").await?;
        seed_address(
            db,
            worker.environment.id,
            "worker.apps.example.com",
            "public",
        )
        .await?;

        // A static site: no container at all.
        let site = seed_app(db, "site").await?;
        deployments::ActiveModel {
            id: Set(site.deployment.id),
            static_dir_location: Set(Some("/srv/site".to_string())),
            ..Default::default()
        }
        .update(db)
        .await?;
        seed_address(db, site.environment.id, "site.apps.example.com", "public").await?;

        // A Compose stack with two public services, a private one, a public
        // service with no container, and a custom domain pinned to a service.
        let stack = seed_app(db, "stack").await?;
        projects::ActiveModel {
            id: Set(stack.project.id),
            preset_config: Set(compose_project(&[
                ("web", 80),
                ("api", 3000),
                ("gone", 9000),
            ])),
            ..Default::default()
        }
        .update(db)
        .await?;
        for (name, service, port) in [
            ("stack-web", "web", 80),
            ("stack-api-1", "api", 3000),
            ("stack-api-2", "api", 3000),
            ("stack-db", "db", 5432),
        ] {
            seed_container(
                db,
                stack.deployment.id,
                name,
                Some(service),
                Some(port),
                "running",
            )
            .await?;
        }
        seed_address(db, stack.environment.id, "stack.apps.example.com", "public").await?;
        let mut pinned = custom_domain(stack.project.id, stack.environment.id, "api.example.com");
        pinned.service_name = Set(Some("api".to_string()));
        pinned.insert(db).await?;

        // A Compose stack with no public port: private.
        let internal = seed_app(db, "internal").await?;
        projects::ActiveModel {
            id: Set(internal.project.id),
            preset_config: Set(compose_project(&[])),
            ..Default::default()
        }
        .update(db)
        .await?;
        seed_container(
            db,
            internal.deployment.id,
            "internal-db",
            Some("db"),
            Some(5432),
            "running",
        )
        .await?;
        seed_address(
            db,
            internal.environment.id,
            "internal.apps.example.com",
            "public",
        )
        .await?;

        // Soft-deleted, with its address, custom domain and deployment left.
        let deleted = seed_plain_app(db, "deleted").await?;
        environments::ActiveModel {
            id: Set(deleted.environment.id),
            deleted_at: Set(Some(chrono::Utc::now())),
            ..Default::default()
        }
        .update(db)
        .await?;

        // Never deployed: its names are the platform's, nothing is routed.
        let undeployed = seed_app(db, "undeployed").await?;
        environments::ActiveModel {
            id: Set(undeployed.environment.id),
            current_deployment_id: Set(None),
            ..Default::default()
        }
        .update(db)
        .await?;
        seed_address(
            db,
            undeployed.environment.id,
            "undeployed.apps.example.com",
            "public",
        )
        .await?;
        custom_domain(
            undeployed.project.id,
            undeployed.environment.id,
            "www.undeployed.example.com",
        )
        .insert(db)
        .await?;

        // No stored address and no custom domain: phases 4 and 5 only.
        let bare = seed_app(db, "bare").await?;
        seed_container(
            db,
            bare.deployment.id,
            "bare-1",
            None,
            Some(3000),
            "running",
        )
        .await?;

        // A custom domain filed under another project than its environment's.
        custom_domain(web.project.id, bare.environment.id, "cross.example.com")
            .insert(db)
            .await?;

        // Private and signed-in addresses of a served environment.
        seed_address(db, web.environment.id, "private.example.com", "private").await?;
        seed_address(db, web.environment.id, "members.example.com", "signed_in").await?;

        let per_row = rebuild(&database.db, true).await?;
        let set = rebuild(&database.db, false).await?;

        for (key, line) in &per_row.table {
            assert_eq!(
                set.table.get(key),
                Some(line),
                "{key} differs from the per-row rebuild"
            );
        }
        for key in set.table.keys() {
            assert!(
                per_row.table.contains_key(key),
                "{key} is only in the set rebuild"
            );
        }
        assert!(
            per_row.per_row_reads > 0,
            "the reference must read row by row"
        );
        assert_eq!(
            set.per_row_reads, 0,
            "a loop looked up an id no set read named"
        );

        // The comparison is of a table with every case in it, not two empty
        // ones.
        let table = &set.table;
        for key in [
            "route web.apps.example.com",
            "route www.web.example.com",
            "route old.example.com",
            "route cross.example.com",
            "route api.example.com",
            "route stack.apps.example.com",
            "route site.apps.example.com",
            "unavailable down.apps.example.com",
            "unavailable www.down.example.com",
            "unavailable paused.apps.example.com",
            "private private.example.com",
        ] {
            assert!(table.contains_key(key), "{key} is missing: {table:#?}");
        }
        for key in [
            "route deleted.apps.example.com",
            "route www.deleted.example.com",
            "route sleepy.apps.example.com",
            "route worker.apps.example.com",
            "route internal.apps.example.com",
            "route undeployed.apps.example.com",
            "route private.example.com",
        ] {
            assert!(!table.contains_key(key), "{key} must not be routed");
        }
        assert!(
            table["route web.apps.example.com"].contains("web-2"),
            "both replicas serve: {}",
            table["route web.apps.example.com"]
        );
        assert!(
            table["route old.example.com"].contains("https://www.web.example.com"),
            "{}",
            table["route old.example.com"]
        );
        assert!(
            table["sleeping"].contains("sleepy.apps.example.com"),
            "{}",
            table["sleeping"]
        );
        assert!(
            table["on-demand"].contains(&format!("environment_id: {}", napper.environment.id)),
            "{}",
            table["on-demand"]
        );
        assert!(
            table["gated"].contains("members.example.com"),
            "{}",
            table["gated"]
        );
        assert!(
            table["owned"].contains("undeployed.apps.example.com"),
            "{}",
            table["owned"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_project_that_cannot_be_decoded_costs_what_it_cost_before_and_no_other_route(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let db = database.db.as_ref();
        set_preview_domain(db).await?;
        let newer = seed_plain_app(db, "newer").await?;
        seed_plain_app(db, "steady").await?;
        // A framework this build does not know, as a newer release could
        // have written it before a rollback.
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE projects SET preset = $1 WHERE id = $2",
            [
                Value::from("from-a-newer-release"),
                Value::from(newer.project.id),
            ],
        ))
        .await?;

        let per_row = rebuild(&database.db, true).await?;
        let set = rebuild(&database.db, false).await?;

        assert_eq!(set.table, per_row.table);
        assert_eq!(set.per_row_reads, 0);
        assert!(
            set.table.contains_key("route steady.apps.example.com"),
            "{:#?}",
            set.table
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_rebuild_runs_the_same_statements_for_two_environments_as_for_twelve(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        set_preview_domain(database.db.as_ref()).await?;
        let (db, statements) = counting_connection(&database).await?;
        let count = async |per_row_only: bool| -> Result<usize, RouteLoadError> {
            statements.store(0, Ordering::SeqCst);
            let rebuilt = rebuild(&db, per_row_only).await?;
            assert!(rebuilt.table.contains_key("route app-1.apps.example.com"));
            Ok(statements.load(Ordering::SeqCst))
        };

        for app in 1..=2 {
            seed_plain_app(database.db.as_ref(), &format!("app-{app}")).await?;
        }
        let set_small = count(false).await?;
        let per_row_small = count(true).await?;

        for app in 3..=12 {
            seed_plain_app(database.db.as_ref(), &format!("app-{app}")).await?;
        }
        let set_large = count(false).await?;
        let per_row_large = count(true).await?;

        assert_eq!(
            set_large, set_small,
            "a rebuild's statements must not depend on the number of environments"
        );
        // The reference shows what this guards against: a row at a time is
        // at least an environment, a deployment, a project and a container
        // read more for each of the ten environments added.
        assert!(
            per_row_large >= per_row_small + 40,
            "per-row rebuild: {per_row_small} statements for 2 environments, {per_row_large} for 12"
        );
        assert!(
            set_large < per_row_small,
            "set rebuild: {set_large} statements; per-row rebuild of 2 environments: {per_row_small}"
        );
        Ok(())
    }
}
