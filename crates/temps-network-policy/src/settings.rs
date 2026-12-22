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
use temps_workload_netpol::{Profile, SegmentationMode, UnknownSegmentationMode};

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
    /// See [`crate::isolation`].
    pub project_isolation: SegmentationMode,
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
        let project_isolation =
            row.project_isolation
                .parse()
                .map_err(|e: UnknownSegmentationMode| {
                    NetworkPolicyError::InvalidStoredSettings {
                        column: "project_isolation",
                        reason: e.to_string(),
                    }
                })?;
        Ok(Self {
            default_environment_egress,
            project_isolation,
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
            project_isolation: Set(SegmentationMode::Off.as_str().to_string()),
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

    /// Sets what the nodes do about traffic between projects, and returns
    /// the previous value with the settings as they are now. Read and
    /// written under the row lock, like the setting above.
    pub async fn set_project_isolation(
        &self,
        mode: SegmentationMode,
        updated_by: Option<i32>,
    ) -> Result<(SegmentationMode, InstanceSettings), NetworkPolicyError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(NetworkPolicyError::db("begin the project isolation change"))?;
        let row = Self::settings_row(&txn, true).await?;
        let previous = InstanceSettings::from_row(row.clone())?.project_isolation;
        let mut active: network_policy_settings::ActiveModel = row.into();
        active.project_isolation = Set(mode.as_str().to_string());
        active.updated_by = Set(updated_by);
        active.updated_at = Set(Utc::now());
        let row = active
            .update(&txn)
            .await
            .map_err(NetworkPolicyError::db("set project isolation"))?;
        txn.commit().await.map_err(NetworkPolicyError::db(
            "commit the project isolation change",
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
    use temps_workload_netpol::{NodeMode, Peer, PolicySource};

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
