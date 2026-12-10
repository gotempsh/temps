// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! In-place restore of a PostgreSQL HA cluster from a WAL-G backup.
//!
//! The restore reports success only once the restored data is served, and it
//! destroys nothing until the backup is proven to start. In order:
//!
//! | Step | What it does | What exists if it fails |
//! |---|---|---|
//! | `validate` | single-host cluster, members on record, local Docker | the cluster, untouched |
//! | `stage` | fetch the backup into a scratch volume, recover and promote it there (`postgres_cluster_walg_restore`) | the cluster, untouched; the scratch volume is removed |
//! | `begin writes` | the restore run's last chance to cancel | the cluster, untouched |
//! | `teardown` | remove every member's container, data volume, DNS records and row | (destructive) |
//! | `seed` | copy the staged data into the volume of the first data member | the service, marked `failed` |
//! | `rebuild` / `elect restored primary` | monitor first, then the seeded member, which must be reported primary with the staged system identifier before any other data member is created | the service, marked `failed` |
//! | `verify` | after every member joined: the primary is still the seeded member, with the staged system identifier | the service, marked `failed` |
//!
//! The scratch volume is removed once the restore ends, on every path. The
//! members' previous volumes are destroyed at `teardown`, after `stage`
//! proved the replacement can be started on this host: the rebuilt members
//! take the same container and volume names, so the old volumes cannot be
//! kept beside them.

use std::time::Duration;

use super::cluster_backup::{cluster_fetch_target, walg_env_entries};
use super::cluster_superuser::SuperuserGate;
use crate::externalsvc::postgres_cluster_walg_restore::{
    self as node, ClusterRestoreStage, StageFetch, StagedClusterBackup,
};
use crate::services::*;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};
use temps_entities::{external_services, service_members};
use tracing::{debug, error, info, warn};

/// How long fetching and recovering the backup in the scratch volume may take.
const CLUSTER_STAGE_DEADLINE: Duration = Duration::from_secs(4 * 3600);

/// How long copying the staged data into the seeded member's volume may take.
const SEED_COPY_DEADLINE: Duration = Duration::from_secs(4 * 3600);

/// How long the seeded member has to be reported primary by the monitor.
pub(super) const RESTORED_PRIMARY_DEADLINE: Duration = Duration::from_secs(300);

/// How long the final check waits for the monitor to settle on a primary
/// once every member joined.
const RESTORED_VERIFY_DEADLINE: Duration = Duration::from_secs(120);

/// Pause between two reads of the monitor while waiting.
const RESTORED_PRIMARY_POLL: Duration = Duration::from_secs(3);

/// The names of the restore's steps, as its errors report them.
pub(crate) mod step {
    pub const VALIDATE: &str = "validate";
    pub const STAGE: &str = "stage";
    pub const BEGIN_WRITES: &str = "begin writes";
    pub const TEARDOWN: &str = "teardown";
    pub const SEED: &str = "seed";
    pub const REBUILD: &str = "rebuild";
    pub const ELECT: &str = "elect restored primary";
    pub const VERIFY: &str = "verify";
}

/// What the error says was left when the restore failed before `teardown`.
pub(crate) const OUTCOME_UNTOUCHED: &str =
    "Nothing was changed: the cluster keeps its members and its current data.";

/// What the error says was left when the restore failed after `teardown`.
pub(crate) const OUTCOME_REPLACED: &str =
    "The cluster's previous members and their volumes had already been replaced, so the \
     service is marked failed and does not serve the restored data. Run the restore again \
     once the cause is fixed (Retry on the service would create an empty cluster).";

/// The member the rebuild registers first, holding the staged backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RestoreSeed {
    /// Its ordinal in the rebuilt cluster.
    pub ordinal: i32,
    /// Its container (and pg_auto_failover node) name.
    pub container_name: String,
    pub staged: StagedClusterBackup,
}

/// Which of the rebuilt members holds the restored data: the first data
/// member, so it is the first one the rebuild creates after the monitor.
pub(super) fn restore_seed_index(members: &[ClusterMemberRequest]) -> Option<usize> {
    members.iter().position(|m| is_role_data_member(&m.role))
}

/// The order the rebuild creates `members` in: the monitor first, then the
/// seed, then every other member, each in ordinal order. Without a seed,
/// ordinal order (a new cluster, where any data member may become primary).
pub(super) fn member_creation_order(roles: &[&str], seed: Option<usize>) -> Vec<usize> {
    let Some(seed) = seed.filter(|&seed| seed < roles.len()) else {
        return (0..roles.len()).collect();
    };
    let monitors = (0..roles.len()).filter(|&i| is_role_monitor(roles[i]));
    let others = (0..roles.len()).filter(|&i| i != seed && !is_role_monitor(roles[i]));
    monitors
        .chain(std::iter::once(seed).filter(|&i| !is_role_monitor(roles[i])))
        .chain(others)
        .collect()
}

/// What the monitor says about the primary of a cluster being restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RestoredPrimary {
    /// The seeded member is the sole healthy writer.
    Seed,
    /// Another member is the sole healthy writer: it did not start from the
    /// restored data (an empty member that initialised a new database).
    Other(String),
    /// No sole healthy writer yet; what the monitor reports.
    Undecided(String),
}

/// Read `health` for the primary of a cluster restored onto `seed`.
pub(super) fn restored_primary_verdict(
    health: &ClusterHealthReport,
    seed: &str,
) -> RestoredPrimary {
    if let Some(error) = &health.monitor_error {
        return RestoredPrimary::Undecided(format!("monitor unreadable: {error}"));
    }
    match healthy_writable_primary_nodename(health) {
        Some(primary) if primary == seed => RestoredPrimary::Seed,
        Some(primary) => RestoredPrimary::Other(primary.to_string()),
        None => RestoredPrimary::Undecided(describe_monitor_states(health)),
    }
}

/// Whether the primary's data directory is the staged backup's.
pub(super) fn check_restored_identity(
    seed: &RestoreSeed,
    observed_system_identifier: &str,
) -> Result<(), String> {
    if observed_system_identifier == seed.staged.system_identifier {
        Ok(())
    } else {
        Err(format!(
            "primary '{}' serves PostgreSQL system {}, but the restored backup is system {}: \
             it is not running on the restored data",
            seed.container_name, observed_system_identifier, seed.staged.system_identifier
        ))
    }
}

/// How the base backup is picked, for the staging helper.
fn stage_fetch(selector: &crate::externalsvc::postgres::WalgFetchSelector<'_>) -> StageFetch {
    match (selector.user_data(), selector.fetch_argument()) {
        (Some(user_data), _) => StageFetch::UserData(user_data.to_string()),
        (None, argument) if argument == "LATEST" => StageFetch::Latest,
        (None, snapshot) => StageFetch::Snapshot(snapshot),
    }
}

fn restore_failed(
    service: &external_services::Model,
    step: &'static str,
    reason: impl std::fmt::Display,
    outcome: &str,
) -> ExternalServiceError {
    ExternalServiceError::ClusterRestoreFailed {
        service_id: service.id,
        service: service.name.clone(),
        step,
        reason: reason.to_string(),
        outcome: outcome.to_string(),
    }
}

impl ExternalServiceManager {
    /// Restore PostgreSQL HA cluster `service` in place from the WAL-G
    /// backup at `walg_s3_prefix` (see the module documentation for the
    /// steps and what each failure leaves). Returns once the rebuilt
    /// cluster's primary is verified to serve the restored data and the
    /// service is `running`; any failure is a
    /// [`ExternalServiceError::ClusterRestoreFailed`] naming the step.
    ///
    /// `gate` is the restore run's: staging stays cancellable, and the
    /// destructive step starts only once it allows writes.
    pub async fn restore_postgres_cluster(
        &self,
        service: &external_services::Model,
        walg_s3_prefix: &str,
        s3_credentials: &crate::S3Credentials,
        target_user_data: Option<&str>,
        gate: &dyn crate::externalsvc::RestoreGate,
    ) -> Result<(), ExternalServiceError> {
        info!(
            service_id = service.id,
            service_name = %service.name,
            walg_s3_prefix,
            "Starting in-place restore of Postgres HA cluster"
        );
        let untouched =
            |step, reason: String| restore_failed(service, step, reason, OUTCOME_UNTOUCHED);

        if service.topology != "cluster" || service.service_type != "postgres" {
            return Err(untouched(
                step::VALIDATE,
                format!(
                    "the service is a {}/{} service, not a PostgreSQL cluster",
                    service.service_type, service.topology
                ),
            ));
        }
        let members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service.id))
            .order_by_asc(service_members::Column::Ordinal)
            .all(self.db.as_ref())
            .await?;
        let member_specs: Vec<ClusterMemberRequest> = members
            .iter()
            .map(|m| ClusterMemberRequest {
                role: m.role.clone(),
                node_id: m.node_id,
            })
            .collect();
        if let Some(reason) = in_place_cluster_restore_refusal(&member_specs) {
            return Err(untouched(step::VALIDATE, reason));
        }
        // The rebuild gives members ordinals in this order (see
        // `initialize_cluster_with_gate`), so the seed's container, and so its
        // volume, are known before anything is created.
        let seed_index = restore_seed_index(&member_specs).ok_or_else(|| {
            untouched(
                step::VALIDATE,
                "the cluster has no data member on record".to_string(),
            )
        })?;
        let seed_ordinal = i32::try_from(seed_index).map_err(|_| {
            untouched(
                step::VALIDATE,
                format!("member index {seed_index} is out of range"),
            )
        })?;
        let seed_container = crate::externalsvc::naming::postgres_cluster_member_container_name(
            &service.name,
            seed_ordinal,
        );
        if !self.local_workloads_enabled {
            return Err(untouched(
                step::VALIDATE,
                "this Temps runs with local workloads disabled, so it cannot run the restore's \
                 helper containers"
                    .to_string(),
            ));
        }
        let docker = self
            .docker
            .require()
            .map_err(|error| untouched(step::VALIDATE, error.to_string()))?;

        // ---- stage: prove the backup starts, touching nothing ----
        let (repository, selector) = cluster_fetch_target(walg_s3_prefix, target_user_data);
        let walg_env = walg_env_entries(
            s3_credentials,
            repository,
            s3_credentials.endpoint.as_deref(),
        )
        .map_err(|reason| {
            untouched(
                step::STAGE,
                format!("invalid WAL-G S3 configuration: {reason}"),
            )
        })?;
        let labels = crate::externalsvc::restore_helper::restore_helper_labels(&format!(
            "postgres-{}",
            service.name
        ));
        let stage = ClusterRestoreStage {
            service_id: service.id,
            service: service.name.clone(),
            volume: format!(
                "temps-restore-{}-{}",
                service.name,
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            ),
            image: crate::externalsvc::postgres_cluster::DEFAULT_CLUSTER_IMAGE.to_string(),
            walg_env,
            fetch: stage_fetch(&selector),
            labels: labels.clone(),
            network_mode: None,
            deadline: CLUSTER_STAGE_DEADLINE,
        };
        let staged = node::stage_cluster_backup(&docker, &stage, &|| gate.is_cancelled())
            .await
            .map_err(|error| untouched(step::STAGE, error.to_string()))?;
        info!(
            service_id = service.id,
            system_identifier = %staged.system_identifier,
            databases = ?staged.databases,
            "The cluster backup starts and promotes in a scratch volume; replacing the cluster"
        );

        let result = self
            .replace_cluster_with_staged(
                service,
                &docker,
                &members,
                &member_specs,
                RestoreSeed {
                    ordinal: seed_ordinal,
                    container_name: seed_container,
                    staged: staged.clone(),
                },
                &labels,
                gate,
            )
            .await;
        node::remove_restore_volume(&docker, service.id, &staged.volume).await;
        result
    }

    /// Everything after `stage`: the gate, the teardown, the seed and the
    /// verified rebuild. A failure after the teardown marks the service
    /// `failed`.
    #[allow(
        clippy::too_many_arguments,
        reason = "one caller, each argument a distinct step input"
    )]
    async fn replace_cluster_with_staged(
        &self,
        service: &external_services::Model,
        docker: &bollard::Docker,
        members: &[service_members::Model],
        member_specs: &[ClusterMemberRequest],
        seed: RestoreSeed,
        labels: &std::collections::HashMap<String, String>,
        gate: &dyn crate::externalsvc::RestoreGate,
    ) -> Result<(), ExternalServiceError> {
        // ---- begin writes: the run's last chance to cancel ----
        gate.begin_target_writes().await.map_err(|cancelled| {
            restore_failed(service, step::BEGIN_WRITES, cancelled, OUTCOME_UNTOUCHED)
        })?;

        // ---- teardown: the only destructive step ----
        info!(
            service_id = service.id,
            "Restore: removing the cluster's members to rebuild it on the staged backup"
        );
        if let Err(error) = self
            .tear_down_cluster_for_restore(service, docker, members)
            .await
        {
            self.mark_cluster_restore_failed(service.id).await;
            return Err(restore_failed(
                service,
                step::TEARDOWN,
                error,
                OUTCOME_REPLACED,
            ));
        }

        // ---- seed ----
        let seed_volume = format!("{}_data", seed.container_name);
        if let Err(error) = node::seed_member_volume(
            docker,
            service.id,
            &service.name,
            &seed.staged,
            &seed_volume,
            crate::externalsvc::postgres_cluster::DEFAULT_CLUSTER_IMAGE,
            labels,
            SEED_COPY_DEADLINE,
        )
        .await
        {
            self.mark_cluster_restore_failed(service.id).await;
            return Err(restore_failed(service, step::SEED, error, OUTCOME_REPLACED));
        }

        // ---- rebuild, elect and verify ----
        info!(
            service_id = service.id,
            seed = %seed.container_name,
            "Restore: rebuilding the cluster with the seeded member registered first"
        );
        if let Err(error) = self
            .initialize_cluster_with_gate(
                service.id,
                member_specs,
                SuperuserGate::BestEffort,
                Some(&seed),
            )
            .await
        {
            self.mark_cluster_restore_failed(service.id).await;
            return Err(match error {
                already @ ExternalServiceError::ClusterRestoreFailed { .. } => already,
                other => restore_failed(service, step::REBUILD, other, OUTCOME_REPLACED),
            });
        }
        info!(
            service_id = service.id,
            seed = %seed.container_name,
            system_identifier = %seed.staged.system_identifier,
            "Cluster restore complete: the primary serves the restored data"
        );
        Ok(())
    }

    /// Remove every member of `service` (DNS records, container, data
    /// volume, row) and mark the service `creating`.
    async fn tear_down_cluster_for_restore(
        &self,
        service: &external_services::Model,
        docker: &bollard::Docker,
        members: &[service_members::Model],
    ) -> Result<(), ExternalServiceError> {
        self.stop_role_reconciler(service.id).await;
        for m in members {
            // DNS first, so consumers see NXDOMAIN rather than a stale address.
            if let Err(error) = self
                .dns_registry
                .delete_by_owner(temps_dns::InternalOwnerKind::ServiceMember, m.id as i64)
                .await
            {
                warn!(member_id = m.id, error = %error, "Restore: could not drop a member's DNS records");
            }
            let _ = docker
                .remove_container(
                    &m.container_name,
                    Some(bollard::query_parameters::RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
            let volume_name = format!("{}_data", m.container_name);
            if let Err(error) = docker
                .remove_volume(
                    &volume_name,
                    None::<bollard::query_parameters::RemoveVolumeOptions>,
                )
                .await
            {
                // A volume left behind would be attached by the rebuilt
                // member of the same name, which would then start on the
                // previous data instead of the restored one.
                let gone = matches!(
                    error,
                    bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }
                );
                if !gone {
                    return Err(ExternalServiceError::DockerError {
                        id: service.id,
                        reason: format!(
                            "could not remove volume '{volume_name}' of member '{}': {error}",
                            m.container_name
                        ),
                    });
                }
            }
            debug!(member_id = m.id, container = %m.container_name, "Restore: member removed");
        }
        if let Err(error) = self
            .dns_registry
            .delete_by_owner(temps_dns::InternalOwnerKind::ServiceRole, service.id as i64)
            .await
        {
            warn!(service_id = service.id, error = %error, "Restore: could not drop the cluster's role DNS records");
        }
        service_members::Entity::delete_many()
            .filter(service_members::Column::ServiceId.eq(service.id))
            .exec(self.db.as_ref())
            .await?;
        let mut update: external_services::ActiveModel = service.clone().into();
        update.status = Set("creating".to_string());
        update.updated_at = Set(Utc::now());
        update.update(self.db.as_ref()).await?;
        Ok(())
    }

    /// Mark cluster `service_id` `failed` after a restore that replaced its
    /// members did not end with the restored data served: it must not keep
    /// claiming `creating` or `running`.
    pub(super) async fn mark_cluster_restore_failed(&self, service_id: i32) {
        let result = external_services::Entity::update_many()
            .col_expr(
                external_services::Column::Status,
                sea_orm::sea_query::Expr::value("failed"),
            )
            .col_expr(
                external_services::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(self.db.as_ref())
            .await;
        if let Err(error) = result {
            error!(
                service_id,
                error = %error,
                "A failed cluster restore could not mark the service failed"
            );
        }
    }

    /// Wait until the monitor reports `seed` as the cluster's sole healthy
    /// writer, then check its data directory is the staged backup's. Fails
    /// at once when another member becomes the writer.
    pub(super) async fn await_restored_primary(
        &self,
        service: &external_services::Model,
        seed: &RestoreSeed,
        step_name: &'static str,
        deadline: Duration,
    ) -> Result<(), ExternalServiceError> {
        let started = std::time::Instant::now();
        loop {
            let health = self.cluster_health(service).await;
            match restored_primary_verdict(&health, &seed.container_name) {
                RestoredPrimary::Seed => break,
                RestoredPrimary::Other(primary) => {
                    return Err(restore_failed(
                        service,
                        step_name,
                        format!(
                            "member '{primary}' became primary instead of '{}', which holds the \
                             restored backup; it does not serve the restored data",
                            seed.container_name
                        ),
                        OUTCOME_REPLACED,
                    ))
                }
                RestoredPrimary::Undecided(states) if started.elapsed() >= deadline => {
                    return Err(restore_failed(
                        service,
                        step_name,
                        format!(
                            "member '{}', which holds the restored backup, was not reported \
                             primary within {}s (monitor: {states})",
                            seed.container_name,
                            deadline.as_secs()
                        ),
                        OUTCOME_REPLACED,
                    ))
                }
                RestoredPrimary::Undecided(_) => {
                    tokio::time::sleep(RESTORED_PRIMARY_POLL).await;
                }
            }
        }
        let docker = self
            .docker
            .require()
            .map_err(|error| restore_failed(service, step_name, error, OUTCOME_REPLACED))?;
        let observed = node::member_system_identifier(
            &docker,
            service.id,
            &service.name,
            &seed.container_name,
        )
        .await
        .map_err(|error| restore_failed(service, step_name, error, OUTCOME_REPLACED))?;
        check_restored_identity(seed, &observed)
            .map_err(|reason| restore_failed(service, step_name, reason, OUTCOME_REPLACED))
    }

    /// The final check, once every member joined: the seed is still the
    /// primary and serves the staged backup.
    pub(super) async fn verify_restored_cluster(
        &self,
        service: &external_services::Model,
        seed: &RestoreSeed,
    ) -> Result<(), ExternalServiceError> {
        self.await_restored_primary(service, seed, step::VERIFY, RESTORED_VERIFY_DEADLINE)
            .await
    }
}

/// Why an in-place restore of a cluster with `members` is refused before
/// anything is touched, or `None` when it can run. Shared by the restore
/// and by the restore capabilities, so the console never offers a restore
/// the run then refuses.
pub fn in_place_cluster_restore_refusal(members: &[ClusterMemberRequest]) -> Option<String> {
    if members.is_empty() {
        return Some("the cluster has no members on record".to_string());
    }
    if members.iter().any(|m| m.node_id.is_some()) {
        return Some(
            "in-place restore of an HA cluster is only supported when every member runs on the \
             control plane; this cluster has members on worker nodes. Restore the backup to a \
             new service instead, or move every member to the control plane first"
                .to_string(),
        );
    }
    if !members.iter().any(|m| is_role_data_member(&m.role)) {
        return Some("the cluster has no data member on record".to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::externalsvc::NoopRestoreGate;
    use crate::services::test_support::{
        cluster_member, cluster_member_health, encrypted_service_model, health_report, member,
        mock_service_manager_with_db,
    };
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Transaction};
    use std::sync::Arc;

    fn cluster_service() -> external_services::Model {
        let mut service = encrypted_service_model(42, serde_json::json!({}));
        service.name = "orders".to_string();
        service.topology = "cluster".to_string();
        service
    }

    fn s3() -> crate::S3Credentials {
        crate::S3Credentials {
            access_key_id: "AKIA".to_string(),
            secret_key: "secret".to_string(),
            session_token: None,
            region: "us-east-1".to_string(),
            endpoint: Some("http://store:9000".to_string()),
            bucket_name: "backups".to_string(),
            bucket_path: "base".to_string(),
            force_path_style: true,
        }
    }

    /// The mock's log, once every other holder of the connection is gone.
    fn transaction_log(db: Arc<sea_orm::DatabaseConnection>) -> Vec<Transaction> {
        match Arc::try_unwrap(db) {
            Ok(db) => db.into_transaction_log(),
            Err(db) => panic!(
                "the mock connection is still shared ({} holders)",
                Arc::strong_count(&db)
            ),
        }
    }

    fn statements(log: &[Transaction]) -> Vec<String> {
        log.iter()
            .flat_map(|t| t.statements().iter().map(|s| s.sql.clone()))
            .collect()
    }

    /// The reported follow-up: a cluster on worker nodes was refused only
    /// once the run had started. It is still refused, with a typed error at
    /// `validate` that says nothing was changed, and nothing was written: the
    /// only statement run is the read of its members.
    #[tokio::test]
    async fn a_cluster_on_worker_nodes_is_refused_before_anything_is_written() {
        let mut monitor = cluster_member(0, "monitor", "running");
        monitor.node_id = Some(3);
        let mut data = cluster_member(1, "replica", "running");
        data.node_id = Some(1);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![monitor, data]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let error = manager
            .restore_postgres_cluster(
                &cluster_service(),
                "s3://backups/base/orders/walg",
                &s3(),
                None,
                &NoopRestoreGate,
            )
            .await
            .expect_err("a cluster on workers cannot be restored in place");
        let ExternalServiceError::ClusterRestoreFailed {
            service_id,
            step,
            outcome,
            reason,
            ..
        } = &error
        else {
            panic!("expected ClusterRestoreFailed, got {error:?}");
        };
        assert_eq!((*service_id, *step), (42, step::VALIDATE));
        assert_eq!(outcome, OUTCOME_UNTOUCHED);
        assert!(reason.contains("worker nodes"), "{reason}");
        let message = error.to_string();
        assert!(
            message.contains("42") && message.contains("'orders'") && message.contains("validate"),
            "{message}"
        );

        drop(manager);
        let sql = statements(&transaction_log(db));
        assert_eq!(sql.len(), 1, "{sql:?}");
        assert!(sql[0].starts_with("SELECT"), "{sql:?}");
    }

    #[tokio::test]
    async fn a_standalone_service_is_refused_without_reading_anything() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let manager = mock_service_manager_with_db(db.clone());
        let mut service = cluster_service();
        service.topology = "standalone".to_string();
        let error = manager
            .restore_postgres_cluster(&service, "s3://b/p/walg", &s3(), None, &NoopRestoreGate)
            .await
            .expect_err("only clusters");
        assert!(matches!(
            error,
            ExternalServiceError::ClusterRestoreFailed {
                step: step::VALIDATE,
                ..
            }
        ));
        drop(manager);
        let sql = statements(&transaction_log(db));
        assert!(sql.is_empty(), "{sql:?}");
    }

    /// A cluster whose members were replaced but that does not serve the
    /// restored data is marked `failed`, so it never keeps claiming
    /// `creating` or `running`.
    #[tokio::test]
    async fn a_restore_that_replaced_the_members_marks_the_service_failed() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        manager.mark_cluster_restore_failed(42).await;
        drop(manager);
        let log = transaction_log(db);
        let statement = log
            .iter()
            .flat_map(|t| t.statements().iter().cloned())
            .next()
            .expect("one UPDATE");
        assert!(
            statement.sql.starts_with("UPDATE \"external_services\""),
            "{}",
            statement.sql
        );
        let values = format!("{:?}", statement.values);
        assert!(values.contains("\"failed\""), "{values}");
        assert!(values.contains("42"), "{values}");
    }

    /// A database error while marking the service failed is logged, never
    /// a panic: the restore's own error is what the run reports.
    #[tokio::test]
    async fn marking_failed_survives_a_database_error() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_errors([sea_orm::DbErr::Custom("down".to_string())])
                .into_connection(),
        );
        mock_service_manager_with_db(db)
            .mark_cluster_restore_failed(42)
            .await;
    }

    fn seed() -> RestoreSeed {
        RestoreSeed {
            ordinal: 1,
            container_name: "postgres-orders-1".to_string(),
            staged: StagedClusterBackup {
                volume: "temps-restore-orders-x".to_string(),
                system_identifier: "7400000000000000001".to_string(),
                databases: vec!["appdb".to_string(), "postgres".to_string()],
            },
        }
    }

    #[test]
    fn the_seed_is_the_first_data_member() {
        let members = [
            member("monitor", None),
            member("replica", None),
            member("replica", None),
        ];
        assert_eq!(restore_seed_index(&members), Some(1));
        assert_eq!(restore_seed_index(&[member("monitor", None)]), None);
    }

    /// The reported failure: data members were created back to back, so an
    /// empty one could register with the monitor before the one holding the
    /// backup. The monitor now comes first, then the seed, then the rest.
    #[test]
    fn the_monitor_then_the_seed_are_created_first() {
        let roles = ["replica", "monitor", "replica", "replica"];
        assert_eq!(member_creation_order(&roles, Some(3)), vec![1, 3, 0, 2]);
        assert_eq!(member_creation_order(&roles, Some(0)), vec![1, 0, 2, 3]);
        // No seed (a new cluster): ordinal order, unchanged.
        assert_eq!(member_creation_order(&roles, None), vec![0, 1, 2, 3]);
        // A seed out of range or naming the monitor never drops a member.
        assert_eq!(member_creation_order(&roles, Some(9)), vec![0, 1, 2, 3]);
        assert_eq!(member_creation_order(&roles, Some(1)), vec![1, 0, 2, 3]);
    }

    #[test]
    fn only_the_seed_as_sole_healthy_writer_counts_as_restored() {
        let seed = "postgres-orders-1";
        let elected = health_report(vec![
            cluster_member_health(seed, "single"),
            cluster_member_health("postgres-orders-2", "wait_standby"),
        ]);
        assert_eq!(
            restored_primary_verdict(&elected, seed),
            RestoredPrimary::Seed
        );

        // Run 1 of the report: the empty member registered first and won.
        let usurped = health_report(vec![
            cluster_member_health("postgres-orders-2", "single"),
            cluster_member_health(seed, "wait_standby"),
        ]);
        assert_eq!(
            restored_primary_verdict(&usurped, seed),
            RestoredPrimary::Other("postgres-orders-2".to_string())
        );

        // Run 2/3 of the report: nobody serves.
        let nobody = health_report(vec![
            cluster_member_health(seed, "wait_standby"),
            cluster_member_health("postgres-orders-2", "init"),
        ]);
        assert!(matches!(
            restored_primary_verdict(&nobody, seed),
            RestoredPrimary::Undecided(states) if states.contains("wait_standby")
        ));

        let mut unreadable = health_report(vec![]);
        unreadable.monitor_error = Some("connection refused".to_string());
        assert!(matches!(
            restored_primary_verdict(&unreadable, seed),
            RestoredPrimary::Undecided(states) if states.contains("connection refused")
        ));
    }

    #[test]
    fn a_primary_on_another_system_identifier_is_not_the_restored_data() {
        let seed = seed();
        assert!(check_restored_identity(&seed, "7400000000000000001").is_ok());
        let error = check_restored_identity(&seed, "7499999999999999999").unwrap_err();
        assert!(error.contains("7499999999999999999") && error.contains("7400000000000000001"));
        assert!(error.contains("postgres-orders-1"));
    }

    #[test]
    fn a_cluster_with_worker_members_is_refused_with_a_reason() {
        let local = [member("monitor", None), member("replica", None)];
        assert_eq!(in_place_cluster_restore_refusal(&local), None);
        let spread = [member("monitor", Some(3)), member("replica", Some(1))];
        let reason = in_place_cluster_restore_refusal(&spread).unwrap_or_default();
        assert!(
            reason.contains("worker nodes") && reason.contains("new service"),
            "{reason}"
        );
        assert!(in_place_cluster_restore_refusal(&[]).is_some());
        assert!(in_place_cluster_restore_refusal(&[member("monitor", None)]).is_some());
    }

    #[test]
    fn the_fetch_selection_follows_the_backup() {
        let (_, latest) = cluster_fetch_target("s3://b/p/walg", None);
        assert!(matches!(stage_fetch(&latest), StageFetch::Latest));
        let (_, by_data) = cluster_fetch_target("s3://b/p/walg", Some("{\"k\":1}"));
        assert!(matches!(stage_fetch(&by_data), StageFetch::UserData(ref d) if d == "{\"k\":1}"));
    }
}
