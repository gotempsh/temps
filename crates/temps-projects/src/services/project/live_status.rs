// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether each project of a list serves a deployment now.
//!
//! A project list answers "which of these are online?" from one query for the
//! whole page (its environments joined to their current deployments), rather
//! than a call per project.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, FromQueryResult, JoinType, QueryFilter, QueryOrder,
    QuerySelect, RelationTrait,
};
use serde::{Deserialize, Serialize};
use temps_entities::{deployments, environments};
use utoipa::ToSchema;

use super::ProjectService;
use crate::services::types::ProjectError;

/// Deployment states in which an environment's current deployment serves
/// traffic. A paused, stopped or failed deployment does not.
const LIVE_DEPLOYMENT_STATES: &[&str] = &["deployed", "completed"];

/// One environment and its current deployment, read together so the pointer
/// and the deployment's state come from the same snapshot. Only the columns
/// a live status uses: no JSON column of either row is loaded.
#[derive(Debug, Clone, FromQueryResult)]
struct LiveRow {
    environment_id: i32,
    project_id: i32,
    name: String,
    slug: String,
    sleeping: bool,
    deployment_id: Option<i32>,
    deployment_project_id: Option<i32>,
    deployment_environment_id: Option<i32>,
    deployment_state: Option<String>,
    ready_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
}

/// Whether one long-lived (non-preview) environment of a project serves a
/// deployment now, and which one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EnvironmentLiveStatus {
    pub environment_id: i32,
    pub environment_slug: String,
    pub environment_name: String,
    /// The environment Temps treats as the project's production: the one
    /// named `production`, else the oldest. Exactly one per project.
    pub production: bool,
    /// The environment's current deployment is live (`deployed` or
    /// `completed`). An environment asleep on demand is still online: the
    /// next request wakes it.
    pub online: bool,
    /// The environment's stored on-demand sleep flag: when set, its
    /// containers were stopped for inactivity and start on the next request.
    /// It can be set with nothing to wake (no current deployment), so read it
    /// together with `online`.
    pub sleeping: bool,
    /// The environment's current deployment, live or not. `null` when it has
    /// never had one, or it was removed.
    pub deployment_id: Option<i32>,
    /// State of `deployment_id` (`completed`, `deployed`, `paused`,
    /// `stopped`, ...).
    pub deployment_state: Option<String>,
    /// When the current deployment became ready to serve (its `ready_at`,
    /// else when its deploy finished). A redeploy, rollback or promotion
    /// makes a new current deployment, so this is usually when what is
    /// online last changed. When a failed readiness check puts the previous
    /// deployment back, that deployment keeps its original time, which can
    /// predate its return.
    pub live_since: Option<DateTime<Utc>>,
}

impl ProjectService {
    /// The long-lived environments of each of `project_ids` with whether each
    /// serves a deployment now, keyed by project ID. A project with no such
    /// environment has no entry.
    pub async fn environment_live_status(
        &self,
        project_ids: &[i32],
    ) -> Result<HashMap<i32, Vec<EnvironmentLiveStatus>>, ProjectError> {
        environment_live_status(self.db.as_ref(), project_ids).await
    }
}

pub(super) async fn environment_live_status<C: ConnectionTrait>(
    db: &C,
    project_ids: &[i32],
) -> Result<HashMap<i32, Vec<EnvironmentLiveStatus>>, ProjectError> {
    if project_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = environments::Entity::find()
        .select_only()
        .column_as(environments::Column::Id, "environment_id")
        .column(environments::Column::ProjectId)
        .column(environments::Column::Name)
        .column(environments::Column::Slug)
        .column(environments::Column::Sleeping)
        .column_as(deployments::Column::Id, "deployment_id")
        .column_as(deployments::Column::ProjectId, "deployment_project_id")
        .column_as(deployments::Column::EnvironmentId, "deployment_environment_id")
        .column_as(deployments::Column::State, "deployment_state")
        .column_as(deployments::Column::ReadyAt, "ready_at")
        .column_as(deployments::Column::FinishedAt, "finished_at")
        .join(
            JoinType::LeftJoin,
            environments::Relation::CurrentDeployment.def(),
        )
        .filter(environments::Column::ProjectId.is_in(project_ids.iter().copied()))
        .filter(environments::Column::DeletedAt.is_null())
        .filter(environments::Column::IsPreview.eq(false))
        .order_by_asc(environments::Column::Id)
        .into_model::<LiveRow>()
        .all(db)
        .await
        .map_err(|error| ProjectError::DatabaseError {
            reason: format!(
                "reading the environments and current deployments of projects {project_ids:?} for their live status: {error}"
            ),
        })?;
    Ok(summarise(rows))
}

/// Turn the joined rows into each project's statuses. `rows` must be ordered
/// by environment ID, so the oldest environment of a project comes first.
fn summarise(rows: Vec<LiveRow>) -> HashMap<i32, Vec<EnvironmentLiveStatus>> {
    let mut by_project: HashMap<i32, Vec<EnvironmentLiveStatus>> = HashMap::new();
    for row in rows {
        // A deployment of another environment or project is never this
        // environment's, whatever the column says.
        let owned = row.deployment_environment_id == Some(row.environment_id)
            && row.deployment_project_id == Some(row.project_id);
        let deployment_state = row.deployment_state.filter(|_| owned);
        by_project
            .entry(row.project_id)
            .or_default()
            .push(EnvironmentLiveStatus {
                environment_id: row.environment_id,
                environment_slug: row.slug,
                environment_name: row.name,
                production: false,
                online: deployment_state
                    .as_deref()
                    .is_some_and(|state| LIVE_DEPLOYMENT_STATES.contains(&state)),
                sleeping: row.sleeping,
                deployment_id: row.deployment_id.filter(|_| owned),
                deployment_state,
                live_since: if owned {
                    row.ready_at.or(row.finished_at)
                } else {
                    None
                },
            });
    }
    for statuses in by_project.values_mut() {
        let production = statuses
            .iter()
            .position(|status| status.environment_name.eq_ignore_ascii_case("production"))
            .unwrap_or(0);
        if let Some(status) = statuses.get_mut(production) {
            status.production = true;
        }
        // Production first, the rest oldest first.
        statuses.sort_by_key(|status| !status.production);
    }
    by_project
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    fn environment(id: i32, project_id: i32, name: &str) -> environments::Model {
        environments::Model {
            id,
            name: name.to_string(),
            slug: name.to_lowercase(),
            subdomain: format!("{name}.example.com"),
            last_deployment: None,
            host: format!("{name}.example.com"),
            upstreams: Default::default(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            project_id,
            current_deployment_id: None,
            branch: Some("main".to_string()),
            deleted_at: None,
            deployment_config: None,
            is_preview: false,
            protected: false,
            sleeping: false,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: Default::default(),
            force_https: None,
            last_activity_at: None,
            ingress_mode: Default::default(),
            egress_recording: false,
            credential_delivery: Default::default(),
            workload_mode: Default::default(),
        }
    }

    fn deployment(id: i32, environment: &environments::Model, state: &str) -> deployments::Model {
        deployments::Model {
            id,
            project_id: environment.project_id,
            environment_id: environment.id,
            slug: format!("deploy-{id}"),
            state: state.to_string(),
            metadata: None,
            deploying_at: None,
            ready_at: None,
            started_at: None,
            finished_at: None,
            context_vars: None,
            branch_ref: Some("main".to_string()),
            tag_ref: None,
            commit_sha: None,
            commit_message: None,
            commit_author: None,
            commit_json: None,
            cancelled_reason: None,
            static_dir_location: None,
            screenshot_location: None,
            image_name: None,
            deployment_config: None,
            promoted_from_deployment_id: None,
            upload_request_id: None,
            docker_socket_mounted: false,
            runs_as_root: false,
            image_user: None,
            resolved_image: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// The joined row the query returns for `environment`, given the
    /// deployments its `current_deployment_id` can point at.
    fn live_row(environment: &environments::Model, deployments: &[deployments::Model]) -> LiveRow {
        let deployment = environment
            .current_deployment_id
            .and_then(|id| deployments.iter().find(|deployment| deployment.id == id));
        LiveRow {
            environment_id: environment.id,
            project_id: environment.project_id,
            name: environment.name.clone(),
            slug: environment.slug.clone(),
            sleeping: environment.sleeping,
            deployment_id: deployment.map(|deployment| deployment.id),
            deployment_project_id: deployment.map(|deployment| deployment.project_id),
            deployment_environment_id: deployment.map(|deployment| deployment.environment_id),
            deployment_state: deployment.map(|deployment| deployment.state.clone()),
            ready_at: deployment.and_then(|deployment| deployment.ready_at),
            finished_at: deployment.and_then(|deployment| deployment.finished_at),
        }
    }

    /// The row as the database would answer it, for `MockDatabase`.
    fn mock_row(row: &LiveRow) -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        std::collections::BTreeMap::from([
            ("environment_id", row.environment_id.into()),
            ("project_id", row.project_id.into()),
            ("name", row.name.clone().into()),
            ("slug", row.slug.clone().into()),
            ("sleeping", row.sleeping.into()),
            ("deployment_id", row.deployment_id.into()),
            ("deployment_project_id", row.deployment_project_id.into()),
            (
                "deployment_environment_id",
                row.deployment_environment_id.into(),
            ),
            ("deployment_state", row.deployment_state.clone().into()),
            ("ready_at", row.ready_at.into()),
            ("finished_at", row.finished_at.into()),
        ])
    }

    /// `summarise` over entity fixtures, joined as the query joins them.
    fn summarise_models(
        environments: Vec<environments::Model>,
        deployments: Vec<deployments::Model>,
    ) -> HashMap<i32, Vec<EnvironmentLiveStatus>> {
        summarise(
            environments
                .iter()
                .map(|environment| live_row(environment, &deployments))
                .collect(),
        )
    }

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .expect("a valid timestamp")
            .with_timezone(&Utc)
    }

    #[test]
    fn a_live_current_deployment_is_online_since_it_was_ready() {
        let mut production = environment(1, 10, "production");
        production.current_deployment_id = Some(100);
        let mut live = deployment(100, &production, "completed");
        live.ready_at = Some(at("2026-12-08T09:00:00Z"));
        live.finished_at = Some(at("2026-12-08T09:01:00Z"));

        let status = summarise_models(vec![production], vec![live]);

        assert_eq!(
            status[&10],
            vec![EnvironmentLiveStatus {
                environment_id: 1,
                environment_slug: "production".to_string(),
                environment_name: "production".to_string(),
                production: true,
                online: true,
                sleeping: false,
                deployment_id: Some(100),
                deployment_state: Some("completed".to_string()),
                live_since: Some(at("2026-12-08T09:00:00Z")),
            }]
        );
    }

    #[test]
    fn a_deployment_without_ready_at_is_live_since_it_finished() {
        let mut production = environment(1, 10, "production");
        production.current_deployment_id = Some(100);
        let mut live = deployment(100, &production, "deployed");
        live.finished_at = Some(at("2026-12-08T09:01:00Z"));

        let status = summarise_models(vec![production], vec![live]);

        assert!(status[&10][0].online);
        assert_eq!(status[&10][0].live_since, Some(at("2026-12-08T09:01:00Z")));
    }

    #[test]
    fn paused_stopped_and_failed_deployments_are_not_online() {
        for state in ["paused", "stopped", "failed", "cancelled", "superseded"] {
            let mut production = environment(1, 10, "production");
            production.current_deployment_id = Some(100);
            let current = deployment(100, &production, state);

            let status = summarise_models(vec![production], vec![current]);

            assert!(!status[&10][0].online, "{state} is not online");
            assert_eq!(status[&10][0].deployment_state.as_deref(), Some(state));
        }
    }

    #[test]
    fn an_environment_that_never_deployed_is_listed_offline() {
        let status = summarise_models(vec![environment(1, 10, "production")], Vec::new());

        let production = &status[&10][0];
        assert!(!production.online);
        assert_eq!(production.deployment_id, None);
        assert_eq!(production.deployment_state, None);
        assert_eq!(production.live_since, None);
    }

    #[test]
    fn a_sleeping_environment_is_still_online() {
        let mut production = environment(1, 10, "production");
        production.current_deployment_id = Some(100);
        production.sleeping = true;
        let live = deployment(100, &production, "completed");

        let status = summarise_models(vec![production], vec![live]);

        assert!(status[&10][0].online);
        assert!(status[&10][0].sleeping);
    }

    #[test]
    fn production_is_the_environment_named_so_and_comes_first() {
        let staging = environment(1, 10, "staging");
        let production = environment(2, 10, "Production");

        let status = summarise_models(vec![staging, production], Vec::new());

        let names: Vec<_> = status[&10]
            .iter()
            .map(|status| (status.environment_name.as_str(), status.production))
            .collect();
        assert_eq!(names, vec![("Production", true), ("staging", false)]);
    }

    #[test]
    fn without_one_named_production_the_oldest_is_production() {
        let main = environment(3, 10, "main");
        let qa = environment(7, 10, "qa");

        let status = summarise_models(vec![main, qa], Vec::new());

        assert_eq!(status[&10][0].environment_id, 3);
        assert!(status[&10][0].production);
        assert!(!status[&10][1].production);
    }

    #[test]
    fn each_project_gets_only_its_own_environments() {
        let mut first = environment(1, 10, "production");
        first.current_deployment_id = Some(100);
        let second = environment(2, 20, "production");
        let live = deployment(100, &first, "completed");

        let status = summarise_models(vec![first, second], vec![live]);

        assert_eq!(status.len(), 2);
        assert!(status[&10][0].online);
        assert!(!status[&20][0].online);
        assert_eq!(status[&20][0].environment_id, 2);
    }

    #[test]
    fn a_current_deployment_of_another_environment_is_ignored() {
        let mut production = environment(1, 10, "production");
        production.current_deployment_id = Some(100);
        let staging = environment(2, 10, "staging");
        let foreign = deployment(100, &staging, "completed");

        let status = summarise_models(vec![production, staging], vec![foreign]);

        assert!(!status[&10][0].online);
        assert_eq!(status[&10][0].deployment_id, None);
    }

    #[tokio::test]
    async fn no_projects_asks_nothing_of_the_database() {
        // A mock with no results errors on any query.
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();

        let status = environment_live_status(&db, &[]).await.expect("no query");

        assert!(status.is_empty());
    }

    #[tokio::test]
    async fn one_query_reads_environments_with_their_current_deployments() {
        let mut production = environment(1, 10, "production");
        production.current_deployment_id = Some(100);
        let live = deployment(100, &production, "completed");
        let staging = environment(2, 20, "staging");
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                mock_row(&live_row(&production, std::slice::from_ref(&live))),
                mock_row(&live_row(&staging, &[])),
            ]])
            .into_connection();

        let status = environment_live_status(&db, &[10, 20])
            .await
            .expect("one query");

        assert!(status[&10][0].online);
        assert_eq!(status[&10][0].deployment_id, Some(100));
        assert!(!status[&20][0].online);
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 1, "one query per page, not per project: {log:?}");
        // The pointer and the deployment's state come from one statement, and
        // only the columns a status needs: no JSON columns, no full rows.
        let sql = format!("{log:?}");
        assert!(sql.contains("LEFT JOIN"), "{sql}");
        for unread in [
            "context_vars",
            "commit_json",
            "deployment_config",
            "upstreams",
        ] {
            assert!(!sql.contains(unread), "{unread} is not read: {sql}");
        }
    }

    #[tokio::test]
    async fn a_database_error_names_the_projects() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
            .into_connection();

        let error = environment_live_status(&db, &[10, 20])
            .await
            .expect_err("the query failed");

        let message = error.to_string();
        assert!(message.contains("[10, 20]"), "{message}");
        assert!(message.contains("connection reset"), "{message}");
    }
}
