// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Instance-wide network policy settings: the `network_policy_settings` row.
//!
//! `default_environment_egress` is the egress profile an environment starts
//! with. The database applies it (a trigger on `environments`), so this
//! module only reads and writes the value; it never touches an existing
//! environment's profile.

use chrono::Utc;
use sea_orm::sea_query::OnConflict;
use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait, QuerySelect, Set, TransactionTrait};
use temps_core::UtcDateTime;
use temps_entities::network_policy_settings;
use temps_workload_netpol::Profile;

use crate::error::NetworkPolicyError;
use crate::model::{parse_profile, profile_str};
use crate::service::NetworkPolicyService;

/// The settings row's id.
const SETTINGS_ROW_ID: i16 = 0;

/// The instance's network policy settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceSettings {
    /// `Open` or `Restricted`; never `None` (see
    /// [`NetworkPolicyService::set_default_environment_egress`]).
    pub default_environment_egress: Profile,
    pub updated_by: Option<i32>,
    pub updated_at: UtcDateTime,
}

impl InstanceSettings {
    fn from_row(row: network_policy_settings::Model) -> Result<Self, NetworkPolicyError> {
        let default_environment_egress =
            parse_profile(&row.default_environment_egress).map_err(|reason| {
                NetworkPolicyError::InvalidStoredSettings {
                    column: "default_environment_egress",
                    reason,
                }
            })?;
        Ok(Self {
            default_environment_egress,
            updated_by: row.updated_by,
            updated_at: row.updated_at,
        })
    }
}

impl NetworkPolicyService {
    /// The settings row, recreated with the defaults if someone removed it
    /// (the migration inserts it). Two concurrent first reads both insert
    /// with `ON CONFLICT DO NOTHING` and then read the one row that won.
    async fn settings_row<C: ConnectionTrait>(
        db: &C,
        lock: bool,
    ) -> Result<network_policy_settings::Model, NetworkPolicyError> {
        let find = || {
            let query = network_policy_settings::Entity::find_by_id(SETTINGS_ROW_ID);
            if lock {
                query.lock_exclusive()
            } else {
                query
            }
        };
        if let Some(row) = find()
            .one(db)
            .await
            .map_err(NetworkPolicyError::db("read the network policy settings"))?
        {
            return Ok(row);
        }
        let defaults = network_policy_settings::ActiveModel {
            id: Set(SETTINGS_ROW_ID),
            default_environment_egress: Set(profile_str(Profile::Open).to_string()),
            updated_by: Set(None),
            updated_at: Set(Utc::now()),
        };
        network_policy_settings::Entity::insert(defaults)
            .on_conflict(
                OnConflict::column(network_policy_settings::Column::Id)
                    .do_nothing()
                    .to_owned(),
            )
            .do_nothing()
            .exec(db)
            .await
            .map_err(NetworkPolicyError::db(
                "create the network policy settings row",
            ))?;
        find()
            .one(db)
            .await
            .map_err(NetworkPolicyError::db("read the network policy settings"))?
            .ok_or_else(|| NetworkPolicyError::Database {
                operation: "read the network policy settings row after recreating it",
                source: sea_orm::DbErr::RecordNotFound(format!(
                    "network_policy_settings id {SETTINGS_ROW_ID}"
                )),
            })
    }

    pub async fn instance_settings(&self) -> Result<InstanceSettings, NetworkPolicyError> {
        InstanceSettings::from_row(Self::settings_row(self.db.as_ref(), false).await?)
    }

    /// Sets the egress profile newly created environments start with, and
    /// returns the previous value with the settings as they are now.
    ///
    /// Existing environments keep their profile. `none` is refused: a new
    /// environment that reaches nothing, not even the services linked to it,
    /// cannot be deployed onto, so it is a per-environment choice only.
    ///
    /// The read and the write are one transaction holding the row lock, so
    /// two concurrent changes each report the value the other replaced, and
    /// the audit trail's "previous" values chain without a gap.
    pub async fn set_default_environment_egress(
        &self,
        egress: Profile,
        updated_by: Option<i32>,
    ) -> Result<(Profile, InstanceSettings), NetworkPolicyError> {
        if egress == Profile::None {
            return Err(NetworkPolicyError::validation(
                "default_environment_egress must be 'open' or 'restricted': 'none' is set per \
                 environment, since a new environment that reaches nothing cannot use the \
                 services linked to it",
            ));
        }
        let txn = self.db.begin().await.map_err(NetworkPolicyError::db(
            "begin the default environment egress change",
        ))?;
        let row = Self::settings_row(&txn, true).await?;
        let previous = InstanceSettings::from_row(row.clone())?.default_environment_egress;
        let mut active: network_policy_settings::ActiveModel = row.into();
        active.default_environment_egress = Set(profile_str(egress).to_string());
        active.updated_by = Set(updated_by);
        active.updated_at = Set(Utc::now());
        let row = active.update(&txn).await.map_err(NetworkPolicyError::db(
            "set the default environment egress profile",
        ))?;
        txn.commit().await.map_err(NetworkPolicyError::db(
            "commit the default environment egress change",
        ))?;
        Ok((previous, InstanceSettings::from_row(row)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
    use temps_test_utils::TestDatabase;
    use temps_workload::{WorkloadKind, WorkloadRef};
    use temps_workload_netpol::{NodeMode, PassOutcome, Peer, PolicySource};

    use crate::service::{RuleFilter, CONTROL_PLANE_NODE_ID};
    use crate::source::DbPolicySource;

    async fn exec(db: &DatabaseConnection, sql: &str) -> i64 {
        let row = db
            .query_one(Statement::from_string(DatabaseBackend::Postgres, sql))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .unwrap_or_else(|| panic!("{sql}: no row"));
        row.try_get_by_index::<i32>(0)
            .map(i64::from)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    async fn project(db: &DatabaseConnection, slug: &str) -> i64 {
        exec(
            db,
            &format!(
                "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, \
                     preset, created_at, updated_at, slug, is_deleted, is_public_repo, \
                     attack_mode, enable_preview_environments, source_type) \
                 VALUES ('{slug}', 'r', 'o', '.', 'main', 'nextjs', NOW(), NOW(), '{slug}', \
                     FALSE, TRUE, FALSE, FALSE, 'git') RETURNING id"
            ),
        )
        .await
    }

    async fn environment(db: &DatabaseConnection, project: i64, slug: &str) -> WorkloadRef {
        let id = exec(
            db,
            &format!(
                "INSERT INTO environments (name, slug, subdomain, host, upstreams, project_id, \
                     is_preview, created_at, updated_at) \
                 VALUES ('{slug}', '{slug}', 'p{project}-{slug}', 'p{project}-{slug}', \
                     '[]'::json, {project}, FALSE, NOW(), NOW()) RETURNING id"
            ),
        )
        .await;
        WorkloadRef::new(WorkloadKind::Deployment, id)
    }

    async fn service_row(db: &DatabaseConnection, name: &str) -> i64 {
        exec(
            db,
            &format!(
                "INSERT INTO external_services (name, service_type, status, created_at, \
                     updated_at) \
                 VALUES ('{name}', 'postgres', 'running', NOW(), NOW()) RETURNING id"
            ),
        )
        .await
    }

    async fn test_service() -> Option<(TestDatabase, Arc<NetworkPolicyService>)> {
        match TestDatabase::with_migrations().await {
            Ok(db) => {
                let service = Arc::new(NetworkPolicyService::new(db.connection_arc()));
                Some((db, service))
            }
            Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
                eprintln!("Docker unavailable, skipping: {e}");
                None
            }
            // A migration or image failure is a test failure, not a skip.
            Err(e) => panic!("could not set up the migrated test database: {e:#}"),
        }
    }

    #[tokio::test]
    async fn the_default_is_open_and_a_new_environment_stays_open() {
        let Some((db, service)) = test_service().await else {
            return;
        };
        let conn = db.connection_arc();
        let settings = service.instance_settings().await.unwrap();
        assert_eq!(settings.default_environment_egress, Profile::Open);
        assert_eq!(settings.updated_by, None);

        let shop = project(conn.as_ref(), "shop").await;
        let production = environment(conn.as_ref(), shop, "production").await;
        let effective = service.effective(production).await.unwrap();
        assert_eq!(effective.profiles.egress, Profile::Open);
        assert!(
            !effective.profiles.egress_overridden,
            "under the default no profile row is written"
        );
        let snapshot = DbPolicySource::new(service.clone(), CONTROL_PLANE_NODE_ID)
            .snapshot()
            .await
            .unwrap();
        assert!(
            !snapshot.policies.iter().any(|p| p.subject == production),
            "an open environment has nothing to enforce, as before"
        );
    }

    #[tokio::test]
    async fn a_restricted_default_applies_to_new_environments_only() {
        let Some((db, service)) = test_service().await else {
            return;
        };
        let conn = db.connection_arc();
        let c = conn.as_ref();
        let shop = project(c, "shop").await;
        let before = environment(c, shop, "before").await;

        let (previous, now) = service
            .set_default_environment_egress(Profile::Restricted, None)
            .await
            .unwrap();
        assert_eq!(previous, Profile::Open);
        assert_eq!(now.default_environment_egress, Profile::Restricted);
        assert_eq!(
            service
                .instance_settings()
                .await
                .unwrap()
                .default_environment_egress,
            Profile::Restricted
        );

        let after = environment(c, shop, "after").await;
        let created = service.effective(after).await.unwrap();
        assert_eq!(created.profiles.egress, Profile::Restricted);
        assert!(created.profiles.egress_overridden);
        assert_eq!(
            created.profiles.ingress,
            Profile::Open,
            "only egress is defaulted"
        );
        assert_eq!(
            service.effective(before).await.unwrap().profiles.egress,
            Profile::Open,
            "an existing environment keeps its profile"
        );

        // Back to open: the next environment is open, the restricted one
        // stays restricted.
        let (previous, _) = service
            .set_default_environment_egress(Profile::Open, None)
            .await
            .unwrap();
        assert_eq!(previous, Profile::Restricted);
        let later = environment(c, shop, "later").await;
        assert_eq!(
            service.effective(later).await.unwrap().profiles.egress,
            Profile::Open
        );
        assert_eq!(
            service.effective(after).await.unwrap().profiles.egress,
            Profile::Restricted
        );
    }

    /// ADR-052 §4 for deployments, not only sandboxes: a restricted
    /// environment reaches a service exactly while the service is linked to
    /// its project.
    #[tokio::test]
    async fn linking_a_service_allows_a_restricted_environment_to_reach_it() {
        let Some((db, service)) = test_service().await else {
            return;
        };
        let conn = db.connection_arc();
        let c = conn.as_ref();
        service
            .set_default_environment_egress(Profile::Restricted, None)
            .await
            .unwrap();
        let shop = project(c, "shop").await;
        let production = environment(c, shop, "production").await;
        let orders = service_row(c, "orders").await;
        let unlinked = service_row(c, "billing").await;
        let source = DbPolicySource::new(service.clone(), CONTROL_PLANE_NODE_ID);
        let policy_of = |snapshot: &temps_workload_netpol::PolicySnapshot| {
            snapshot
                .policies
                .iter()
                .find(|p| p.subject == production)
                .cloned()
                .expect("a restricted environment has a policy")
        };

        // Restricted with no link: a policy with no allow at all.
        let policy = policy_of(&source.snapshot().await.unwrap());
        assert_eq!(policy.egress, Profile::Restricted);
        assert!(policy.rules.is_empty(), "{:?}", policy.rules);

        let link = exec(
            c,
            &format!(
                "INSERT INTO project_services (project_id, service_id, created_at, updated_at) \
                 VALUES ({shop}, {orders}, NOW(), NOW()) RETURNING id"
            ),
        )
        .await;
        let policy = policy_of(&source.snapshot().await.unwrap());
        let allowed: Vec<Peer> = policy.rules.iter().map(|r| r.peer).collect();
        assert_eq!(
            allowed,
            vec![Peer::Workload(WorkloadRef::new(
                WorkloadKind::Service,
                orders
            ))],
            "the linked service, and only it, is allowed"
        );
        assert!(!allowed.contains(&Peer::Workload(WorkloadRef::new(
            WorkloadKind::Service,
            unlinked
        ))));
        let (stored, _) = service
            .list_rules(
                RuleFilter {
                    subject: Some(production),
                    origin: Some("link".to_string()),
                },
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].link_table.as_deref(), Some("project_services"));
        assert_eq!(stored[0].link_id, Some(link));

        // An environment created after the link starts restricted and
        // already allowed to reach it.
        let staging = environment(c, shop, "staging").await;
        let snapshot = source.snapshot().await.unwrap();
        let staging_policy = snapshot
            .policies
            .iter()
            .find(|p| p.subject == staging)
            .expect("the new environment is restricted too");
        assert_eq!(staging_policy.egress, Profile::Restricted);
        assert_eq!(staging_policy.rules.len(), 1);

        // Unlinking removes the allow with the link.
        c.execute_unprepared(&format!("DELETE FROM project_services WHERE id = {link}"))
            .await
            .unwrap();
        let policy = policy_of(&source.snapshot().await.unwrap());
        assert!(policy.rules.is_empty(), "{:?}", policy.rules);
        assert_eq!(policy.egress, Profile::Restricted);
        // The node mode decides whether any of this is applied.
        assert_eq!(source.mode().await.unwrap(), NodeMode::Off);
    }

    /// What a workload runs in decides it, not only its node: with the node
    /// enforcing, a microVM replica and a sandbox outside Docker still read
    /// as not enforced, and their neighbours as enforced.
    #[tokio::test]
    async fn a_workload_outside_containers_is_not_enforced_by_its_node() {
        let Some((db, service)) = test_service().await else {
            return;
        };
        let conn = db.connection_arc();
        let c = conn.as_ref();
        let run = |sql: String| async move {
            c.execute_unprepared(&sql)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        };
        service
            .set_node_mode(CONTROL_PLANE_NODE_ID, NodeMode::Enforce)
            .await
            .unwrap();
        let source = DbPolicySource::new(service.clone(), CONTROL_PLANE_NODE_ID);
        source.mode().await.unwrap();
        source.snapshot().await.unwrap();
        source
            .applied(&PassOutcome::Unchanged {
                mode: NodeMode::Enforce,
                digest: 1,
            })
            .await;
        let enforced = |subject: WorkloadRef| {
            let service = service.clone();
            async move { service.enforcement(subject).await.unwrap().configured }
        };

        let shop = project(c, "shop").await;
        let production = environment(c, shop, "production").await;
        let neighbour = environment(c, shop, "staging").await;
        assert!(
            enforced(production).await,
            "nothing runs yet, in containers"
        );

        // Set to run in a microVM: true of its next deployment, in the one
        // workload mode that follows the setting.
        run(format!(
            "UPDATE environments SET workload_isolation = 'micro_vm' WHERE id = {}",
            production.id
        ))
        .await;
        assert!(enforced(production).await, "legacy mode ignores it");
        run(format!(
            "UPDATE environments SET workload_mode = 'enforce' WHERE id = {}",
            production.id
        ))
        .await;
        assert!(!enforced(production).await);

        // Compose services always run as containers.
        let preset = |preset: &'static str| {
            run(format!(
                "UPDATE projects SET preset = '{preset}' WHERE id = {shop}"
            ))
        };
        preset("docker-compose").await;
        assert!(enforced(production).await);
        preset("nextjs").await;
        assert!(!enforced(production).await);

        // Its containers still run: they are what counts until it deploys.
        let deployment = exec(
            c,
            &format!(
                "INSERT INTO deployments (project_id, environment_id, slug, state, metadata, \
                     created_at, updated_at) \
                 VALUES ({shop}, {}, 'shop-1', 'completed', '{{}}'::json, NOW(), NOW()) \
                 RETURNING id",
                production.id
            ),
        )
        .await;
        run(format!(
            "INSERT INTO deployment_containers (deployment_id, container_id, container_name, \
                 container_port, created_at, deployed_at) \
             VALUES ({deployment}, 'replica-1', 'shop-production-1', 3000, NOW(), NOW())"
        ))
        .await;
        assert!(enforced(production).await);
        run(format!(
            "UPDATE deployments SET state = 'deploying' WHERE id = {deployment}"
        ))
        .await;
        assert!(!enforced(production).await, "the new one starts in a VM");

        // It deployed into a microVM, and the setting was changed back since.
        run(format!(
            "UPDATE deployments SET state = 'completed' WHERE id = {deployment}; \
             UPDATE environments SET workload_isolation = 'process' WHERE id = {}; \
             INSERT INTO workloads (owner_kind, owner_id, name, phase, spec) \
             VALUES ('deployment', {deployment}, 'replica-1', 'running', \
                 '{{\"isolation\": \"micro_vm\"}}'::jsonb)",
            production.id
        ))
        .await;
        let answer = service.enforcement(production).await.unwrap();
        assert!(!answer.configured);
        assert!(answer.placed);
        assert!(answer.reason.is_some_and(|r| r.contains("microVM")));
        assert!(enforced(neighbour).await);
        // Another kind's workload with the same owner id is not this one.
        run("UPDATE workloads SET owner_kind = 'job'".to_string()).await;
        assert!(enforced(production).await);
        run("UPDATE workloads SET owner_kind = 'deployment', phase = 'failed'".to_string()).await;
        assert!(enforced(production).await, "a VM that is gone");

        for (n, (backend, expected)) in [
            // Still being created: it may turn out to be a VM.
            ("NULL", false),
            ("'docker'", true),
            ("'firecracker'", false),
            ("'microsandbox'", false),
        ]
        .into_iter()
        .enumerate()
        {
            let sandbox = exec(
                c,
                &format!(
                    "INSERT INTO sandboxes (public_id, name, status, work_dir, timeout_secs, \
                         backend, created_at, last_activity_at, expires_at) \
                     VALUES ('sbx_vm{n}', 'app', 'running', '/workspace', 3600, {backend}, \
                         NOW(), NOW(), NOW() + INTERVAL '1 hour') RETURNING id"
                ),
            )
            .await;
            let sandbox = WorkloadRef::new(WorkloadKind::Sandbox, sandbox);
            assert_eq!(enforced(sandbox).await, expected, "backend {backend}");
        }
    }

    #[tokio::test]
    async fn none_is_refused_as_an_instance_default() {
        let Some((_db, service)) = test_service().await else {
            return;
        };
        let refused = service
            .set_default_environment_egress(Profile::None, Some(1))
            .await;
        assert!(
            matches!(
                &refused,
                Err(NetworkPolicyError::Validation { message })
                    if message.contains("'open' or 'restricted'")
            ),
            "{refused:?}"
        );
        assert_eq!(
            service
                .instance_settings()
                .await
                .unwrap()
                .default_environment_egress,
            Profile::Open,
            "a refused change writes nothing"
        );
    }

    /// A change that waited for another one reports the value that one wrote,
    /// not the value from before both: that is what the audit log records as
    /// replaced.
    #[tokio::test]
    async fn a_change_reports_the_value_a_concurrent_one_left() {
        let Some((db, service)) = test_service().await else {
            return;
        };
        let conn = db.connection_arc();
        let other = conn.begin().await.unwrap();
        other
            .execute_unprepared(
                "UPDATE network_policy_settings SET default_environment_egress = 'restricted'",
            )
            .await
            .unwrap();
        let change = tokio::spawn(async move {
            service
                .set_default_environment_egress(Profile::Open, None)
                .await
        });
        let waiting = async {
            loop {
                let count = exec(
                    conn.as_ref(),
                    "SELECT COUNT(*)::int FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock' \
                       AND query ILIKE '%network_policy_settings%FOR UPDATE%'",
                )
                .await;
                if count > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), waiting)
            .await
            .expect("the change waits for the settings row");
        other.commit().await.unwrap();
        let (previous, settings) = change.await.unwrap().unwrap();
        assert_eq!(previous, Profile::Restricted);
        assert_eq!(settings.default_environment_egress, Profile::Open);
    }

    #[tokio::test]
    async fn a_missing_settings_row_is_recreated_with_the_defaults() {
        let Some((db, service)) = test_service().await else {
            return;
        };
        db.connection_arc()
            .execute_unprepared("DELETE FROM network_policy_settings")
            .await
            .unwrap();
        assert_eq!(
            service
                .instance_settings()
                .await
                .unwrap()
                .default_environment_egress,
            Profile::Open
        );
    }

    #[tokio::test]
    async fn a_stored_value_the_server_does_not_know_is_a_typed_error() {
        let Some((db, service)) = test_service().await else {
            return;
        };
        let conn = db.connection_arc();
        conn.execute_unprepared(
            "ALTER TABLE network_policy_settings \
             DROP CONSTRAINT network_policy_settings_default_environment_egress_valid",
        )
        .await
        .unwrap();
        conn.execute_unprepared(
            "UPDATE network_policy_settings SET default_environment_egress = 'closed'",
        )
        .await
        .unwrap();
        let error = service.instance_settings().await.unwrap_err();
        assert!(
            matches!(
                &error,
                NetworkPolicyError::InvalidStoredSettings { column, .. }
                    if *column == "default_environment_egress"
            ),
            "{error:?}"
        );
    }
}
