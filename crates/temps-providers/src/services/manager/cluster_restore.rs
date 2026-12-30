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
//! | `teardown` | under the service's row lock, refuse if the members changed since `validate` or one is being removed, mark the service `creating`; then remove every member's container, data volume and DNS records | before any removal: the cluster, untouched; after: the service, marked `failed` |
//! | `seed` | copy the staged data into the volume of the first data member | the service, marked `failed` |
//! | `rebuild` / `elect restored primary` | monitor first, then the seeded member, which must be reported primary with the staged system identifier before any other data member is created | the service, marked `failed` |
//! | `verify` | every other data member cloned the seeded primary and is reported a healthy `secondary`, and the primary is still the seeded member, with the staged system identifier | the service, marked `failed` |
//!
//! The scratch volume is removed once the restore ends, on every path, and
//! by startup reconciliation when a restart cut the restore off. The
//! members' previous volumes are destroyed at `teardown`, after `stage`
//! proved the replacement can be started on this host: the rebuilt members
//! take the same container and volume names, so the old volumes cannot be
//! kept beside them. The members' rows are kept until `rebuild` replaces
//! them in one transaction, so a restore that fails after `teardown` can be
//! run again in place from the same layout.

use std::collections::HashSet;
use std::time::Duration;

use super::cluster_backup::{cluster_fetch_target, walg_env_entries};
use super::cluster_members::{
    cluster_ordinals, removal_may_still_run, MEMBER_REMOVAL_SETTLED_AFTER,
};
use super::cluster_superuser::SuperuserGate;
use super::free_names::WorkerClients;
use super::member_ownership::{
    planned_containers, volume_to_keep, MemberRemains, PlannedContainer,
};
use crate::externalsvc::postgres_cluster_walg_restore::{
    self as node, ClusterRestoreStage, StageFetch, StagedClusterBackup,
};
use crate::services::running_replay::{none_without_the_schema, RunId};
use crate::services::*;
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};
use temps_entities::{external_services, service_members};
use temps_service_protocol::removal::{remove_service_container_only, ContainerRemoval};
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

/// How long the other data members have to clone the restored primary and
/// be reported healthy standbys. Each copies the whole restored database,
/// as the seed copy did, so it gets the same bound.
const RESTORED_STANDBYS_DEADLINE: Duration = SEED_COPY_DEADLINE;

/// Pause between two reads of the monitor while the standbys clone.
const RESTORED_STANDBYS_POLL: Duration = Duration::from_secs(10);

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

/// What the error says was left when a standby did not join the restored
/// primary.
pub(crate) const OUTCOME_STANDBY_MISSING: &str =
    "The cluster had been rebuilt on the restored backup and its primary serves it, but the \
     standby did not join it, so the cluster could not fail over, and the restore is not \
     reported complete. Read the standby's logs and, once the cause is fixed, run the restore \
     again.";

/// What the error says was left when the restore failed after `teardown`
/// completed. [`ExternalServiceManager::failed_after_teardown`] adds what
/// became of the service's status.
pub(crate) const OUTCOME_REPLACED: &str =
    "The cluster's previous members and their volumes had already been removed, and the \
     restored data is not served. Its member layout is kept: once the cause is fixed, run the \
     in-place restore again, or restore the backup to a new service (Retry on the service \
     would create an empty cluster).";

/// What the error says was left when `teardown` stopped partway.
pub(crate) const OUTCOME_TEARDOWN_PARTIAL: &str =
    "The teardown stopped partway: some of the cluster's members, volumes or DNS records may \
     already be removed while others remain, so no verified data is served. Its member layout \
     is kept: once the cause is fixed, run the in-place restore again, or restore the backup to \
     a new service (Retry on the service would create an empty cluster).";

/// The member the rebuild registers first, holding the staged backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RestoreSeed {
    /// Its ordinal in the rebuilt cluster.
    pub ordinal: i32,
    /// The ordinals of all rebuilt members, in their order.
    pub ordinals: Vec<i32>,
    /// Its container (and pg_auto_failover node) name.
    pub container_name: String,
    pub staged: StagedClusterBackup,
}

/// Which of the rebuilt members holds the restored data: the first data
/// member, so it is the first one the rebuild creates after the monitor.
pub(super) fn restore_seed_index(members: &[ClusterMemberRequest]) -> Option<usize> {
    members.iter().position(|m| is_role_data_member(&m.role))
}

/// The ordinals `members` have in the rebuilt cluster, in their order. They keep
/// theirs, and with them their names and ports: other numbers can be another
/// service's, which is why a member may have skipped one. Rows that do not make
/// a cluster, with a data member on the monitor's port or two members under one
/// number, are numbered as a new cluster is.
pub(super) fn rebuilt_ordinals(members: &[service_members::Model]) -> Vec<i32> {
    let ordinals: Vec<i32> = members.iter().map(|member| member.ordinal).collect();
    let distinct: HashSet<i32> = ordinals.iter().copied().collect();
    let data_fits = members
        .iter()
        .filter(|member| !is_role_monitor(&member.role))
        .all(|member| (1..i32::from(CLUSTER_PORT_BLOCK_SIZE)).contains(&member.ordinal));
    if data_fits && distinct.len() == ordinals.len() {
        ordinals
    } else {
        cluster_ordinals(&member_requests(members), |_, _| false)
    }
}

/// `members` as they are asked for in a creation.
fn member_requests(members: &[service_members::Model]) -> Vec<ClusterMemberRequest> {
    members
        .iter()
        .map(|m| ClusterMemberRequest {
            role: m.role.clone(),
            node_id: m.node_id,
        })
        .collect()
}

/// The order the rebuild creates `members` in: the monitor first, then the
/// seed, then every other member, each in the order they are listed. Without a
/// seed (a new cluster, where any data member may become primary) the data
/// members only follow the monitor, which each of them registers with.
pub(super) fn member_creation_order(roles: &[&str], seed: Option<usize>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..roles.len()).collect();
    order.sort_by_key(|&i| (!is_role_monitor(roles[i]), Some(i) != seed));
    order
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

/// What the monitor says about the data members that must clone the
/// restored primary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RestoredStandbys {
    /// Every one is a healthy, fresh `secondary`.
    Joined,
    /// This one is recorded down: waiting longer cannot bring it back.
    Down(String),
    /// Some are still cloning or registering; what the monitor reports.
    Waiting(String),
}

/// Read `health` for `standbys`, the container (and node) names of every
/// data member other than the seed.
pub(super) fn restored_standbys_verdict(
    health: &ClusterHealthReport,
    standbys: &[String],
) -> RestoredStandbys {
    if let Some(down) = health
        .down_members
        .iter()
        .find(|down| standbys.contains(&down.container_name))
    {
        return RestoredStandbys::Down(down.container_name.clone());
    }
    if let Some(error) = &health.monitor_error {
        return RestoredStandbys::Waiting(format!("monitor unreadable: {error}"));
    }
    let pending: Vec<String> = standbys
        .iter()
        .filter_map(
            |name| match health.members.iter().find(|m| &m.nodename == name) {
                None => Some(format!("{name}: not registered with the monitor")),
                Some(member)
                    if member.reported_state == "secondary" && monitor_row_is_fresh(member) =>
                {
                    None
                }
                Some(member) => Some(format!(
                    "{name}: {} (goal {}, health {}, {}s since report)",
                    member.reported_state,
                    member.goal_state,
                    member.health,
                    member.seconds_since_report
                )),
            },
        )
        .collect();
    if pending.is_empty() {
        RestoredStandbys::Joined
    } else {
        RestoredStandbys::Waiting(pending.join("; "))
    }
}

/// Why the last report before the restore is marked `running` does not
/// confirm it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FinalRestoreCheck {
    /// Another member is the writer.
    Usurped(String),
    /// No sole healthy writer, or the monitor could not be read: what it
    /// reports.
    WriterUnconfirmed(String),
    /// This standby is recorded down.
    StandbyDown(String),
    /// Some standby is no longer a healthy secondary: what the monitor
    /// reports.
    StandbyWaiting(String),
}

/// The final check, on one report: the seed is the sole healthy writer
/// (`wait_primary` included) and every one of `standbys` a healthy
/// secondary. The writer comes first, so an unreadable monitor is reported
/// as an unconfirmed writer, and a cluster with no standby is not checked
/// for one.
pub(super) fn final_restore_verdict(
    health: &ClusterHealthReport,
    seed: &str,
    standbys: &[String],
) -> Result<(), FinalRestoreCheck> {
    match restored_primary_verdict(health, seed) {
        RestoredPrimary::Seed => {}
        RestoredPrimary::Other(primary) => return Err(FinalRestoreCheck::Usurped(primary)),
        RestoredPrimary::Undecided(states) => {
            return Err(FinalRestoreCheck::WriterUnconfirmed(states))
        }
    }
    if standbys.is_empty() {
        return Ok(());
    }
    match restored_standbys_verdict(health, standbys) {
        RestoredStandbys::Joined => Ok(()),
        RestoredStandbys::Down(member) => Err(FinalRestoreCheck::StandbyDown(member)),
        RestoredStandbys::Waiting(states) => Err(FinalRestoreCheck::StandbyWaiting(states)),
    }
}

/// The error for another member that became primary instead of the seed.
fn usurped_primary(
    service: &external_services::Model,
    seed: &RestoreSeed,
    step_name: &'static str,
    primary: &str,
) -> ExternalServiceError {
    restore_failed(
        service,
        step_name,
        format!(
            "member '{primary}' became primary instead of '{}', which holds the restored \
             backup; it does not serve the restored data",
            seed.container_name
        ),
        OUTCOME_REPLACED,
    )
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
        helper_not_stopped: false,
    }
}

/// Mark `error` as left by a restore helper that could not be confirmed
/// stopped (see [`node::ClusterRestoreNodeError::NotFenced`]), so the run
/// keeps holding the service until its helpers are fenced.
fn with_unfenced_helper(
    mut error: ExternalServiceError,
    node_error: &node::ClusterRestoreNodeError,
) -> ExternalServiceError {
    if let ExternalServiceError::ClusterRestoreFailed {
        helper_not_stopped, ..
    } = &mut error
    {
        *helper_not_stopped = matches!(node_error, node::ClusterRestoreNodeError::NotFenced { .. });
    }
    error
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
            .await
            .map_err(|error| {
                untouched(
                    step::VALIDATE,
                    format!("could not read the cluster's members: {error}"),
                )
            })?;
        let member_specs = member_requests(&members);
        if let Some(reason) = self.cluster_in_place_restore_refusal(&member_specs) {
            return Err(untouched(step::VALIDATE, reason));
        }
        // The rebuild gives members these ordinals (see
        // `initialize_cluster_with_gate`), so the seed's container, and so its
        // volume, are known before anything is created.
        let ordinals = rebuilt_ordinals(&members);
        let seed_ordinal = restore_seed_index(&member_specs)
            .and_then(|index| ordinals.get(index).copied())
            .ok_or_else(|| {
                untouched(
                    step::VALIDATE,
                    "the cluster has no data member on record".to_string(),
                )
            })?;
        let seed_container = crate::externalsvc::naming::postgres_cluster_member_container_name(
            &service.name,
            seed_ordinal,
        );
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
        // Both carry the target container, so the startup fence removes the
        // helpers and then the scratch volume of a restore a restart cut off.
        let fence_target = format!("postgres-{}", service.name);
        let labels = crate::externalsvc::restore_helper::restore_helper_labels(&fence_target);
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
            volume_labels: crate::externalsvc::restore_helper::restore_scratch_volume_labels(
                &fence_target,
            ),
            network_mode: None,
            deadline: CLUSTER_STAGE_DEADLINE,
        };
        // Helpers and scratch volumes an earlier, interrupted restore of this
        // cluster left behind: the helpers first, since a stopped helper
        // Docker could not remove still holds its volume. No other
        // destructive restore of it is running (one per service at a time;
        // the CLI checks the same runs), so none of these is in use. A
        // helper that cannot be stopped may still write: refuse, touching
        // nothing.
        let leftovers =
            crate::externalsvc::restore_helper::fence_restore_helpers(&docker, &fence_target)
                .await
                .map_err(|error| {
                    untouched(
                        step::STAGE,
                        format!(
                            "a helper an earlier restore of this cluster left behind could not be \
                     stopped: {error}"
                        ),
                    )
                })?;
        if !leftovers.is_empty() {
            info!(
                service_id = service.id,
                stopped = ?leftovers.stopped,
                helpers = ?leftovers.removed,
                volumes = ?leftovers.removed_volumes,
                "Restore: removed what an earlier restore of this cluster left behind"
            );
        }
        let staged = node::stage_cluster_backup(&docker, &stage, &|| gate.is_cancelled())
            .await
            .map_err(|error| {
                with_unfenced_helper(untouched(step::STAGE, error.to_string()), &error)
            })?;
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
                    ordinals,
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
    pub(super) async fn replace_cluster_with_staged(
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

        // Before the claim: while it cannot be told whose a container is, the
        // cluster stays as it is.
        let remains = self
            .remains_by_member(service.id, members)
            .await
            .map_err(|error| restore_failed(service, step::TEARDOWN, error, OUTCOME_UNTOUCHED))?;
        let planned = planned_containers(&service.name, member_specs, &seed.ordinals);
        if let Some(reason) = name_not_cleared(members, &planned, &remains) {
            return Err(restore_failed(
                service,
                step::TEARDOWN,
                reason,
                OUTCOME_UNTOUCHED,
            ));
        }
        self.refuse_names_on_shared_machines(service, &planned)
            .await
            .map_err(|error| restore_failed(service, step::TEARDOWN, error, OUTCOME_UNTOUCHED))?;
        // A name none of the members has is not cleared by the teardown.
        let mut workers = WorkerClients::new();
        for (name, node_id) in &planned {
            if members.iter().any(|m| m.container_name == *name) {
                continue;
            }
            let what = self
                .in_the_way(*node_id, name, &mut workers)
                .await
                .map_err(|error| {
                    restore_failed(service, step::TEARDOWN, error, OUTCOME_UNTOUCHED)
                })?;
            if let Some(what) = what {
                return Err(restore_failed(
                    service,
                    step::TEARDOWN,
                    what.describe(name, *node_id),
                    OUTCOME_UNTOUCHED,
                ));
            }
        }

        // ---- teardown: the only destructive step ----
        // Staging may have taken hours with the service `running`: claim it
        // under its row lock first, so a member added meanwhile is noticed
        // (and none can be added from here on), and the service shows
        // `creating` before anything is removed.
        let members = self
            .claim_cluster_for_teardown(service, members, &planned)
            .await
            .map_err(|reason| restore_failed(service, step::TEARDOWN, reason, OUTCOME_UNTOUCHED))?;
        info!(
            service_id = service.id,
            "Restore: removing the cluster's members to rebuild it on the staged backup"
        );
        if let Err(error) = self
            .tear_down_cluster_for_restore(service, docker, &members, &remains)
            .await
        {
            return Err(self
                .failed_after_teardown(service, step::TEARDOWN, error, OUTCOME_TEARDOWN_PARTIAL)
                .await);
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
            let failed = self
                .failed_after_teardown(service, step::SEED, &error, OUTCOME_REPLACED)
                .await;
            return Err(with_unfenced_helper(failed, &error));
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
            return Err(match error {
                ExternalServiceError::ClusterRestoreFailed {
                    step,
                    reason,
                    outcome,
                    ..
                } => {
                    self.failed_after_teardown(service, step, reason, &outcome)
                        .await
                }
                other => {
                    self.failed_after_teardown(service, step::REBUILD, other, OUTCOME_REPLACED)
                        .await
                }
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

    /// Claim `service` for the teardown: under its row lock, reload its
    /// members, refuse when they differ from `staged` (the list `validate`
    /// read before staging) or when another service has the container name of
    /// one of the containers `planned`, and mark it `creating`, all in one
    /// transaction. Add Member checks `running` under the same lock, so no
    /// member can join from here on. Returns the reloaded members. `Err`
    /// means nothing was changed.
    async fn claim_cluster_for_teardown(
        &self,
        service: &external_services::Model,
        staged: &[service_members::Model],
        planned: &[PlannedContainer],
    ) -> Result<Vec<service_members::Model>, String> {
        use sea_orm::TransactionTrait;

        let read_error = |error: sea_orm::DbErr| {
            format!("could not claim the cluster for the teardown: {error}; nothing was removed")
        };
        let txn = self.db.begin().await.map_err(read_error)?;
        let locked = external_services::Entity::find_by_id(service.id)
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(read_error)?
            .ok_or_else(|| format!("service {} no longer exists", service.id))?;
        // A Retry records itself before it releases this lock, and keeps the
        // record until its rebuild ends: a restore admitted while it runs
        // must not replace the members it is recreating. Dropping `txn`
        // rolls it back.
        if self.cluster_work.is_retrying(service.id) {
            return Err(format!(
                "a Retry is rebuilding cluster '{}'; nothing was removed. Run the restore again \
                 once the Retry has finished",
                service.name
            ));
        }
        let current = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service.id))
            .order_by_asc(service_members::Column::Ordinal)
            .all(&txn)
            .await
            .map_err(read_error)?;
        if let Some(reason) = members_changed_since_staging(staged, &current) {
            // Dropping `txn` rolls it back.
            return Err(reason);
        }
        // A removal marks its member under this same lock and then deletes by
        // container name, which the rebuilt cluster takes again. It runs in the
        // server, this restore perhaps in the CLI, so the mark's age says
        // whether it can still act. One admitted later finds `creating`.
        let now = Utc::now();
        if let Some(removing) = current.iter().find(|m| removal_may_still_run(m, now)) {
            return Err(format!(
                "member '{}' is being removed; nothing was removed by this restore. Run it again \
                 once the removal has ended, or, if the removal failed, {} minutes after it was \
                 last tried",
                removing.container_name,
                MEMBER_REMOVAL_SETTLED_AFTER.num_minutes()
            ));
        }
        self.refuse_taken_member_names(&txn, &locked, planned)
            .await
            .map_err(|error| error.to_string())?;
        let mut update: external_services::ActiveModel = locked.into();
        update.status = Set("creating".to_string());
        update.updated_at = Set(Utc::now());
        update.update(&txn).await.map_err(read_error)?;
        txn.commit().await.map_err(read_error)?;
        Ok(current)
    }

    /// The error of a restore that failed once the teardown began: marks
    /// the service `failed`, and says in the outcome whether that worked.
    pub(super) async fn failed_after_teardown(
        &self,
        service: &external_services::Model,
        step_name: &'static str,
        reason: impl std::fmt::Display,
        outcome: &str,
    ) -> ExternalServiceError {
        let reason = reason.to_string();
        let status = match self.mark_cluster_restore_failed(service.id, &reason).await {
            Ok(()) => "The service is marked failed.".to_string(),
            Err(error) => format!(
                "Marking the service failed did not succeed either ({error}), so it may still \
                 show 'creating'; it does not serve verified restored data."
            ),
        };
        restore_failed(service, step_name, reason, &format!("{outcome} {status}"))
    }

    /// Remove every member of `service` (DNS records, container, data
    /// volume), keeping their rows: the rebuild replaces them in one
    /// transaction, and until then they are the layout a rerun restores.
    /// `remains` says for each member what of it is there to remove.
    pub(super) async fn tear_down_cluster_for_restore(
        &self,
        service: &external_services::Model,
        docker: &bollard::Docker,
        members: &[service_members::Model],
        remains: &HashMap<i32, MemberRemains>,
    ) -> Result<(), ExternalServiceError> {
        self.stop_role_reconciler(service.id).await;
        for m in members {
            let Some(remains) = remains.get(&m.id) else {
                return Err(ExternalServiceError::InternalError {
                    reason: format!(
                        "member '{}' (id {}) joined the cluster after the restore looked at it",
                        m.container_name, m.id
                    ),
                });
            };
            // DNS first, so consumers see NXDOMAIN rather than a stale address.
            if let Err(error) = self
                .dns_registry
                .delete_by_owner(temps_dns::InternalOwnerKind::ServiceMember, m.id as i64)
                .await
            {
                warn!(member_id = m.id, error = %error, "Restore: could not drop a member's DNS records");
            }
            // A volume to keep has already refused the restore.
            if !matches!(remains, MemberRemains::ContainerAndVolume { .. }) {
                continue;
            }
            remove_container_for_restore(docker, m, remains)
                .await
                .map_err(|reason| ExternalServiceError::DockerError {
                    id: service.id,
                    reason: format!(
                        "could not remove the container of member '{}': {reason}",
                        m.container_name
                    ),
                })?;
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
        // The rows stay, marked as having no container any more.
        service_members::Entity::update_many()
            .col_expr(
                service_members::Column::Status,
                sea_orm::sea_query::Expr::value("failed"),
            )
            .col_expr(
                service_members::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(service_members::Column::ServiceId.eq(service.id))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Mark cluster `service_id` `failed` after a restore that replaced its
    /// members did not end with the restored data served: it must not keep
    /// claiming `creating` or `running`.
    pub(super) async fn mark_cluster_restore_failed(
        &self,
        service_id: i32,
        reason: &str,
    ) -> Result<(), sea_orm::DbErr> {
        let result = external_services::Entity::update_many()
            .col_expr(
                external_services::Column::Status,
                sea_orm::sea_query::Expr::value("failed"),
            )
            // What the service page shows: this restore's failure, not an
            // older initialization error.
            .col_expr(
                external_services::Column::ErrorMessage,
                sea_orm::sea_query::Expr::value(format!("In-place restore failed: {reason}")),
            )
            .col_expr(
                external_services::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(self.db.as_ref())
            .await;
        match result {
            Ok(_) => Ok(()),
            Err(error) => {
                error!(
                    service_id,
                    error = %error,
                    "A failed cluster restore could not mark the service failed"
                );
                Err(error)
            }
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
                    return Err(usurped_primary(service, seed, step_name, &primary))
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
            .map_err(|reason| restore_failed(service, step_name, reason, OUTCOME_REPLACED))?;
        // The identifier was read from the seed's disk, not from the
        // writer: the seed must still be the sole healthy writer after it.
        // This narrows, not closes, the window between the two reads.
        let health = self.cluster_health(service).await;
        match restored_primary_verdict(&health, &seed.container_name) {
            RestoredPrimary::Seed => Ok(()),
            RestoredPrimary::Other(primary) => {
                Err(usurped_primary(service, seed, step_name, &primary))
            }
            RestoredPrimary::Undecided(states) => Err(restore_failed(
                service,
                step_name,
                format!(
                    "member '{}', which holds the restored backup, stopped being the sole \
                     healthy primary right after its data was checked (monitor: {states})",
                    seed.container_name
                ),
                OUTCOME_REPLACED,
            )),
        }
    }

    /// The final check, once every member was created: every one of
    /// `standbys` (the other data members) cloned the seed and is a healthy
    /// standby, and the seed is still the primary and serves the staged
    /// backup.
    pub(super) async fn verify_restored_cluster(
        &self,
        service: &external_services::Model,
        seed: &RestoreSeed,
        standbys: &[String],
    ) -> Result<(), ExternalServiceError> {
        self.await_restored_standbys(service, seed, standbys, RESTORED_STANDBYS_DEADLINE)
            .await?;
        self.await_restored_primary(service, seed, step::VERIFY, RESTORED_VERIFY_DEADLINE)
            .await?;
        // The primary check can take a while: one last report must still
        // show the seed as the sole healthy writer and every standby as a
        // healthy secondary. A short window remains between this read and
        // the `running` write, as for the identifier check.
        let health = self.cluster_health(service).await;
        match final_restore_verdict(&health, &seed.container_name, standbys) {
            Ok(()) => Ok(()),
            Err(FinalRestoreCheck::Usurped(primary)) => {
                Err(usurped_primary(service, seed, step::VERIFY, &primary))
            }
            Err(FinalRestoreCheck::WriterUnconfirmed(states)) => Err(restore_failed(
                service,
                step::VERIFY,
                format!(
                    "member '{}', which holds the restored backup, was not confirmed as the \
                     sole healthy primary in the final check (monitor: {states})",
                    seed.container_name
                ),
                OUTCOME_REPLACED,
            )),
            Err(FinalRestoreCheck::StandbyDown(member)) => Err(restore_failed(
                service,
                step::VERIFY,
                format!(
                    "standby '{member}' stopped after it had joined the restored primary '{}'",
                    seed.container_name
                ),
                OUTCOME_STANDBY_MISSING,
            )),
            Err(FinalRestoreCheck::StandbyWaiting(states)) => Err(restore_failed(
                service,
                step::VERIFY,
                format!(
                    "a standby of the restored primary '{}' stopped being a healthy secondary \
                     during the final check ({states})",
                    seed.container_name
                ),
                OUTCOME_STANDBY_MISSING,
            )),
        }
    }

    /// Wait until every one of `standbys` is a healthy `secondary` of the
    /// seed. Fails at once when another member becomes the writer or a
    /// standby is recorded down, and at `deadline` otherwise.
    async fn await_restored_standbys(
        &self,
        service: &external_services::Model,
        seed: &RestoreSeed,
        standbys: &[String],
        deadline: Duration,
    ) -> Result<(), ExternalServiceError> {
        // A monitor and one data member: no standby to wait for, and an
        // unreadable monitor must not hold the restore for the clone deadline.
        if standbys.is_empty() {
            return Ok(());
        }
        let started = std::time::Instant::now();
        loop {
            let health = self.cluster_health(service).await;
            if let RestoredPrimary::Other(primary) =
                restored_primary_verdict(&health, &seed.container_name)
            {
                return Err(usurped_primary(service, seed, step::VERIFY, &primary));
            }
            match restored_standbys_verdict(&health, standbys) {
                RestoredStandbys::Joined => return Ok(()),
                RestoredStandbys::Down(member) => {
                    return Err(restore_failed(
                        service,
                        step::VERIFY,
                        format!(
                            "standby '{member}' stopped before it finished cloning the restored \
                             primary '{}'",
                            seed.container_name
                        ),
                        OUTCOME_STANDBY_MISSING,
                    ))
                }
                RestoredStandbys::Waiting(states) if started.elapsed() >= deadline => {
                    return Err(restore_failed(
                        service,
                        step::VERIFY,
                        format!(
                            "the standbys did not finish cloning the restored primary '{}' \
                             within {}s ({states})",
                            seed.container_name,
                            deadline.as_secs()
                        ),
                        OUTCOME_STANDBY_MISSING,
                    ))
                }
                RestoredStandbys::Waiting(states) => {
                    debug!(
                        service_id = service.id,
                        seed = %seed.container_name,
                        states = %states,
                        "Restore: waiting for the standbys to clone the restored primary"
                    );
                    tokio::time::sleep(RESTORED_STANDBYS_POLL).await;
                }
            }
        }
    }
}

/// The id of the in-place restore run (`in_place`, or `pitr` without a new
/// service name, both still `pending` or `running`) that owns `service_id`,
/// if any. The same selection the restore service uses to serialize
/// destructive restores per service.
pub(super) async fn active_in_place_restore_run<C: sea_orm::ConnectionTrait>(
    conn: &C,
    service_id: i32,
) -> Result<Option<i32>, sea_orm::DbErr> {
    use sea_orm::Condition;
    use temps_entities::restore_runs::{Column, Entity};
    Ok(Entity::find()
        .filter(Column::SourceServiceId.eq(service_id))
        .filter(Column::Status.is_in(["pending", "running"]))
        .filter(
            Condition::any().add(Column::Mode.eq("in_place")).add(
                Condition::all()
                    .add(Column::Mode.eq("pitr"))
                    .add(Column::TargetServiceName.is_null()),
            ),
        )
        .order_by_desc(Column::Id)
        .select_only()
        .column(Column::Id)
        .into_model::<RunId>()
        .one(conn)
        .await?
        .map(|run| run.id))
}

/// Which control plane the restore runs a command reads belong to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreRecords {
    /// The one that manages the services now.
    Live,
    /// One the same command has just restored: it tells what ran when it was
    /// backed up, not what runs on this server.
    FromBackup,
}

impl ExternalServiceManager {
    /// Whether the command line may restore `service` in place (see
    /// [`Self::refuse_restore_during_in_place_run`]).
    ///
    /// A run that a restored control plane remembers does not keep a standalone
    /// service from being restored: the command would find it again each time.
    /// A replay that does run on this server still refuses another one, by the
    /// lock it holds in the container.
    pub async fn refuse_command_line_restore(
        &self,
        service: &external_services::Model,
        records: RestoreRecords,
    ) -> Result<(), ExternalServiceError> {
        if records == RestoreRecords::FromBackup && service.topology != "cluster" {
            return Ok(());
        }
        self.refuse_restore_during_in_place_run(service.id).await
    }

    /// Refuse an in-place restore of `service_id` started outside a restore run
    /// (the CLI) while a restore run restores it in place, or the replay of one
    /// may still be writing into it. On a cluster, its teardown would remove the
    /// members that run is replacing, and its cleanup the scratch copy that run
    /// is about to seed from. Call before [`Self::restore_postgres_cluster`] and
    /// before a standalone restore.
    pub async fn refuse_restore_during_in_place_run(
        &self,
        service_id: i32,
    ) -> Result<(), ExternalServiceError> {
        let active = active_in_place_restore_run(self.db.as_ref(), service_id).await;
        if let Some(run_id) = none_without_the_schema(active)? {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "restore run {run_id} is restoring this service in place; nothing was \
                     changed. Run this restore again once that run has finished, or cancel it"
                ),
            });
        }
        let replay = replay_that_may_run(self.db.as_ref(), service_id).await;
        match none_without_the_schema(replay)? {
            Some(restore_run_id) => Err(ExternalServiceError::RestoreMayBeWriting {
                service_id,
                restore_run_id,
            }),
            None => Ok(()),
        }
    }

    /// Why an in-place restore of a cluster with `members` is refused on
    /// this Temps: the layout ([`in_place_cluster_restore_refusal`]), then
    /// whether this process can run the restore's helper containers. The
    /// restore's admission and the restore capabilities both ask this, so
    /// the console never offers a restore the run then refuses.
    pub fn cluster_in_place_restore_refusal(
        &self,
        members: &[ClusterMemberRequest],
    ) -> Option<String> {
        in_place_cluster_restore_refusal(members).or_else(|| {
            local_restore_refusal(self.local_workloads_enabled, self.docker.get().is_some())
        })
    }
}

/// Why this process cannot run an in-place cluster restore's helper
/// containers, or `None` when it can.
pub(super) fn local_restore_refusal(
    local_workloads_enabled: bool,
    has_docker: bool,
) -> Option<String> {
    if !local_workloads_enabled {
        return Some(
            "this Temps runs with local workloads disabled, so it cannot run the restore's \
             helper containers. Restore the backup to a new service instead"
                .to_string(),
        );
    }
    if !has_docker {
        return Some(
            "this Temps has no Docker daemon, so it cannot run the restore's helper containers. \
             Restore the backup to a new service instead"
                .to_string(),
        );
    }
    None
}

/// Why the teardown must not run when the members read before staging
/// (`staged`) differ from the ones on record now (`current`), or `None`.
pub(super) fn members_changed_since_staging(
    staged: &[service_members::Model],
    current: &[service_members::Model],
) -> Option<String> {
    let ids = |members: &[service_members::Model]| -> Vec<i32> {
        let mut ids: Vec<i32> = members.iter().map(|m| m.id).collect();
        ids.sort_unstable();
        ids
    };
    let (before, now) = (ids(staged), ids(current));
    if before == now {
        return None;
    }
    let names = |members: &[service_members::Model]| -> String {
        members
            .iter()
            .map(|m| m.container_name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Some(format!(
        "the cluster's members changed while the backup was being staged (before: [{}]; now: \
         [{}]); nothing was removed. Run the restore again to restore onto the current members",
        names(staged),
        names(current)
    ))
}

/// Remove the container of `member`, by what `remains` of it. Only the container:
/// of the volumes it has mounted, the restore replaces the member's own. `Err`,
/// with nothing touched, if the name is another container's by now.
async fn remove_container_for_restore(
    docker: &bollard::Docker,
    member: &service_members::Model,
    remains: &MemberRemains,
) -> Result<(), String> {
    let name = &member.container_name;
    let expected = remains
        .container_id(member)
        .ok_or_else(|| format!("nobody looked at what is under the name '{name}'"))?;
    match remove_service_container_only(docker, name, expected).await {
        Ok(ContainerRemoval::Removed { .. } | ContainerRemoval::Absent { .. }) => Ok(()),
        Ok(ContainerRemoval::Replaced { container_id }) => Err(format!(
            "the name '{name}' belongs to another container now ({container_id}), so that one was \
             not removed"
        )),
        Err(error) => Err(error.to_string()),
    }
}

/// Why the teardown of `members` would not clear the names of the containers
/// `needed` by the rebuilt cluster, by what `remains` of each member: the seed
/// needs an empty volume, and a container that is not a member's stays where it
/// is, also one that took the place of a member's.
fn name_not_cleared(
    members: &[service_members::Model],
    needed: &[PlannedContainer],
    remains: &HashMap<i32, MemberRemains>,
) -> Option<String> {
    let kept = volume_to_keep(members, remains).or_else(|| {
        members.iter().find_map(|member| {
            let name = &member.container_name;
            match remains.get(&member.id) {
                Some(MemberRemains::NotTheMembers(reason))
                    if needed.iter().any(|(needed, _)| needed == name) =>
                {
                    Some(reason.clone())
                }
                Some(remains) => remains.replaced(member),
                None => None,
            }
        })
    });
    kept.map(|reason| {
        format!(
            "{reason}, so the cluster cannot be rebuilt in place. Restore the backup to a new \
             service instead"
        )
    })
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

    /// The containers the default cluster `orders` is rebuilt with.
    fn planned() -> Vec<PlannedContainer> {
        planned_containers("orders", &default_cluster_members(), &[0, 1, 2])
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
        let error = manager
            .failed_after_teardown(
                &cluster_service(),
                step::SEED,
                "copy failed",
                OUTCOME_REPLACED,
            )
            .await;
        drop(manager);
        let ExternalServiceError::ClusterRestoreFailed { step, outcome, .. } = error else {
            panic!("expected ClusterRestoreFailed, got {error:?}");
        };
        assert_eq!(step, step::SEED);
        assert!(
            outcome.ends_with("The service is marked failed."),
            "{outcome}"
        );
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
        // The service page shows this restore's failure.
        assert!(
            statement.sql.contains("\"error_message\""),
            "{}",
            statement.sql
        );
        assert!(
            values.contains("In-place restore failed: copy failed"),
            "{values}"
        );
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
        let error = mock_service_manager_with_db(db)
            .failed_after_teardown(
                &cluster_service(),
                step::SEED,
                "copy failed",
                OUTCOME_REPLACED,
            )
            .await;
        let ExternalServiceError::ClusterRestoreFailed {
            reason, outcome, ..
        } = error
        else {
            panic!("expected ClusterRestoreFailed, got {error:?}");
        };
        // The restore's own error is kept; the outcome no longer claims the
        // service is marked failed.
        assert_eq!(reason, "copy failed");
        assert!(
            !outcome.contains("The service is marked failed."),
            "{outcome}"
        );
        assert!(
            outcome.contains("did not succeed either") && outcome.contains("down"),
            "{outcome}"
        );
    }

    fn staged_members() -> Vec<service_members::Model> {
        vec![
            cluster_member(0, "monitor", "running"),
            cluster_member(1, "replica", "running"),
            cluster_member(2, "replica", "running"),
        ]
    }

    #[test]
    fn a_member_added_during_staging_stops_the_teardown() {
        let staged = staged_members();
        assert_eq!(members_changed_since_staging(&staged, &staged), None);
        // The same members read back in another order are the same members.
        let mut reordered = staged.clone();
        reordered.reverse();
        assert_eq!(members_changed_since_staging(&staged, &reordered), None);

        let mut grown = staged.clone();
        grown.push(cluster_member(3, "replica", "running"));
        let reason = members_changed_since_staging(&staged, &grown).expect("refused");
        assert!(reason.contains("postgres-ha-3"), "{reason}");
        assert!(reason.contains("nothing was removed"), "{reason}");

        let shrunk = staged[..2].to_vec();
        assert!(members_changed_since_staging(&staged, &shrunk).is_some());
    }

    /// The claim locks the service row before reading the members, and a
    /// member list that changed since staging writes nothing.
    #[tokio::test]
    async fn the_teardown_claim_refuses_changed_members_without_writing() {
        let mut grown = staged_members();
        grown.push(cluster_member(3, "replica", "running"));
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![cluster_service()]])
                .append_query_results([grown])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let refused = manager
            .claim_cluster_for_teardown(&cluster_service(), &staged_members(), &planned())
            .await;
        drop(manager);
        let reason = refused.expect_err("a changed member list is refused");
        assert!(reason.contains("postgres-ha-3"), "{reason}");
        let sql = statements(&transaction_log(db));
        let lock = sql
            .iter()
            .position(|s| s.contains("FOR UPDATE"))
            .unwrap_or_else(|| panic!("the service row is locked: {sql:?}"));
        let read = sql
            .iter()
            .position(|s| s.contains("FROM \"service_members\""))
            .unwrap_or_else(|| panic!("the members are reloaded: {sql:?}"));
        assert!(
            lock < read,
            "the lock is taken before the members are read: {sql:?}"
        );
        assert!(
            !sql.iter().any(|s| s.starts_with("UPDATE")),
            "nothing is written: {sql:?}"
        );
    }

    /// The reverse of `retry_is_refused_while_an_in_place_restore_owns_the_cluster`:
    /// a Retry already rebuilding the cluster refuses the restore's
    /// teardown, under the row lock and before anything is written. Once
    /// the Retry's record is dropped, the cluster can be claimed again.
    #[tokio::test]
    async fn the_teardown_claim_refuses_a_cluster_a_retry_is_rebuilding() {
        let mut creating = cluster_service();
        creating.status = "creating".to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![cluster_service()]])
                .append_query_results([vec![cluster_service()]])
                .append_query_results([staged_members()])
                // No other service has a member's container name.
                .append_query_results([Vec::<service_members::Model>::new()])
                .append_query_results([vec![creating]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let retry = super::super::cluster_lifecycle::ClusterRetryClaim::try_new(
            &manager.cluster_work,
            cluster_service().id,
        )
        .expect("no Retry is recorded yet");
        let refused = manager
            .claim_cluster_for_teardown(&cluster_service(), &staged_members(), &planned())
            .await;
        let reason = refused.expect_err("a cluster a Retry is rebuilding is refused");
        assert!(reason.contains("a Retry is rebuilding"), "{reason}");
        assert!(reason.contains("nothing was removed"), "{reason}");

        drop(retry);
        assert!(!manager.cluster_work.is_retrying(cluster_service().id));
        manager
            .claim_cluster_for_teardown(&cluster_service(), &staged_members(), &planned())
            .await
            .expect("claimed once the Retry has finished");
        drop(manager);

        let log = transaction_log(db);
        let refused_sql: Vec<String> = log[0].statements().iter().map(|s| s.sql.clone()).collect();
        assert!(
            refused_sql.iter().any(|s| s.contains("FOR UPDATE")),
            "the refusal is decided under the row lock: {refused_sql:?}"
        );
        assert!(
            !refused_sql.iter().any(|s| s.starts_with("UPDATE")),
            "nothing is written: {refused_sql:?}"
        );
    }

    /// A removal deletes its member by container name, which the rebuilt
    /// cluster takes again. While one may still run, in the server or not, the
    /// teardown is refused under the row lock with nothing written. A mark
    /// older than any removal lasts is one that stopped part way: that member
    /// is replaced with the others.
    #[tokio::test]
    async fn the_teardown_claim_waits_for_a_member_removal_to_end() {
        let claim_with_mark_of_age = |age: chrono::Duration| async move {
            let mut members = staged_members();
            members[2].status = crate::services::MEMBER_REMOVING_STATUS.to_string();
            members[2].updated_at = Utc::now() - age;
            let mut creating = cluster_service();
            creating.status = "creating".to_string();
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![cluster_service()]])
                    .append_query_results([members])
                    .append_query_results([Vec::<service_members::Model>::new()])
                    .append_query_results([vec![creating]])
                    .into_connection(),
            );
            let manager = mock_service_manager_with_db(db.clone());
            let claimed = manager
                .claim_cluster_for_teardown(&cluster_service(), &staged_members(), &planned())
                .await;
            drop(manager);
            (claimed, statements(&transaction_log(db)))
        };

        let (refused, sql) = claim_with_mark_of_age(chrono::Duration::seconds(90)).await;
        let reason = refused.expect_err("a removal may still run");
        assert!(
            reason.contains("'postgres-ha-2' is being removed"),
            "{reason}"
        );
        assert!(sql.iter().any(|s| s.contains("FOR UPDATE")), "{sql:?}");
        assert!(
            !sql.iter().any(|s| s.starts_with("UPDATE")),
            "nothing is written: {sql:?}"
        );

        let (claimed, _) = claim_with_mark_of_age(MEMBER_REMOVAL_SETTLED_AFTER).await;
        claimed.expect("a removal that stopped part way does not block the restore");
    }

    /// A rebuilt member could not have the container name another service has:
    /// refused while the cluster is still whole.
    #[tokio::test]
    async fn the_teardown_claim_refuses_a_name_another_service_has() {
        let holder = std::collections::BTreeMap::from([
            ("container", sea_orm::Value::from("postgres-orders-1")),
            ("held_as", "name".into()),
            ("id", 31.into()),
            ("name", "orders-1".into()),
            ("service_type", "postgres".into()),
            ("status", "running".into()),
            ("node_id", Option::<i32>::None.into()),
            ("container_id", Option::<String>::None.into()),
        ]);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![cluster_service()]])
                .append_query_results([staged_members()])
                .append_query_results([vec![holder]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let reason = manager
            .claim_cluster_for_teardown(&cluster_service(), &staged_members(), &planned())
            .await
            .expect_err("the name is taken");
        drop(manager);
        assert!(reason.contains("another service"), "{reason}");
        assert!(!reason.contains("id 31"), "{reason}");
        assert!(reason.contains("Nothing was changed"), "{reason}");
        let sql = statements(&transaction_log(db));
        assert!(
            !sql.iter().any(|s| s.starts_with("UPDATE")),
            "nothing is written: {sql:?}"
        );
    }

    /// An unchanged member list: the service is marked `creating` in the
    /// transaction that holds the lock, before any member is removed.
    #[tokio::test]
    async fn the_teardown_claim_marks_the_service_creating_under_the_lock() {
        let mut creating = cluster_service();
        creating.status = "creating".to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![cluster_service()]])
                .append_query_results([staged_members()])
                // No other service has a member's container name.
                .append_query_results([Vec::<service_members::Model>::new()])
                .append_query_results([vec![creating]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let claimed = manager
            .claim_cluster_for_teardown(&cluster_service(), &staged_members(), &planned())
            .await
            .expect("an unchanged cluster is claimed");
        drop(manager);
        assert_eq!(claimed.len(), 3);
        let log = transaction_log(db);
        assert_eq!(log.len(), 1, "lock, read and update are one transaction");
        let sql: Vec<String> = log[0].statements().iter().map(|s| s.sql.clone()).collect();
        let lock = sql
            .iter()
            .position(|s| s.contains("FOR UPDATE"))
            .expect("locked");
        let update = sql
            .iter()
            .position(|s| s.starts_with("UPDATE \"external_services\""))
            .expect("status written");
        assert!(lock < update, "{sql:?}");
        assert!(
            format!("{:?}", log[0].statements()[update].values).contains("\"creating\""),
            "{sql:?}"
        );
    }

    #[test]
    fn a_helper_that_was_not_fenced_marks_the_restore_error() {
        let unfenced = node::ClusterRestoreNodeError::NotFenced {
            service_id: 42,
            service: "orders".to_string(),
            helper: "temps-restore-seed-x".to_string(),
            reason: "stopping it failed".to_string(),
        };
        let error = with_unfenced_helper(
            restore_failed(&cluster_service(), step::SEED, &unfenced, OUTCOME_REPLACED),
            &unfenced,
        );
        assert!(matches!(
            error,
            ExternalServiceError::ClusterRestoreFailed {
                helper_not_stopped: true,
                ..
            }
        ));
        let stopped = node::ClusterRestoreNodeError::TimedOut {
            service_id: 42,
            service: "orders".to_string(),
            step: "fetch".to_string(),
            deadline_secs: 5,
        };
        let error = with_unfenced_helper(
            restore_failed(&cluster_service(), step::STAGE, &stopped, OUTCOME_UNTOUCHED),
            &stopped,
        );
        assert!(matches!(
            error,
            ExternalServiceError::ClusterRestoreFailed {
                helper_not_stopped: false,
                ..
            }
        ));
    }

    fn restore_run(id: i32, mode: &str) -> temps_entities::restore_runs::Model {
        temps_entities::restore_runs::Model {
            id,
            source_backup_id: Some(3),
            source_service_id: 42,
            target_service_id: Some(42),
            target_service_name: None,
            mode: mode.to_string(),
            status: "running".to_string(),
            phase: "restore".to_string(),
            recovery_target: None,
            parameter_overrides: serde_json::json!({}),
            resume_token: None,
            log_id: "restore-x".to_string(),
            error_message: None,
            attempt: 1,
            started_at: None,
            finished_at: None,
            created_by: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            cancel_requested_at: None,
            cancel_requested_by: None,
            restored_login_encrypted: None,
            restored_inventory: None,
            login_rules: None,
        }
    }

    /// The restore marks the cluster `creating` before it tears it down; a
    /// Retry while it runs would rebuild it without the restored member.
    #[tokio::test]
    async fn retry_is_refused_while_an_in_place_restore_owns_the_cluster() {
        use sea_orm::TransactionTrait;
        let mut creating = cluster_service();
        creating.status = "creating".to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![creating]])
                .append_query_results([vec![restore_run(77, "in_place")]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let lock = db.begin().await.expect("begin");
        let refused = manager.claim_cluster_retry(&lock, 42, &[]).await;
        drop(lock);
        drop(manager);
        let error = refused.expect_err("an active in-place restore refuses Retry");
        assert!(
            matches!(
                &error,
                ExternalServiceError::ParameterValidationFailed { service_id: 42, reason }
                    if reason.contains("restore run 77")
            ),
            "{error:?}"
        );
        let sql = statements(&transaction_log(db));
        let run_query = sql
            .iter()
            .find(|s| s.contains("\"restore_runs\""))
            .unwrap_or_else(|| panic!("restore runs are checked: {sql:?}"));
        assert!(run_query.contains("\"source_service_id\""), "{run_query}");
        assert!(run_query.contains("\"status\" IN"), "{run_query}");
        assert!(
            !sql.iter().any(|s| s.contains("FROM \"service_members\"")),
            "nothing past the check is read: {sql:?}"
        );
    }

    /// The CLI's cluster restore runs outside a restore run: it is refused
    /// while one restores the cluster in place, and allowed otherwise.
    #[tokio::test]
    async fn a_restore_outside_a_run_is_refused_while_a_run_restores_in_place() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![restore_run(77, "in_place")]])
                // No active run, and none whose replay may still be writing.
                .append_query_results([
                    Vec::<temps_entities::restore_runs::Model>::new(),
                    Vec::new(),
                ])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let refused = manager.refuse_restore_during_in_place_run(42).await;
        let allowed = manager.refuse_restore_during_in_place_run(42).await;
        drop(manager);
        assert!(
            matches!(
                &refused,
                Err(ExternalServiceError::ParameterValidationFailed { service_id: 42, reason })
                    if reason.contains("restore run 77") && reason.contains("nothing was changed")
            ),
            "{refused:?}"
        );
        assert!(allowed.is_ok(), "{allowed:?}");
        let sql = statements(&transaction_log(db));
        assert!(
            sql.iter()
                .all(|s| s.contains("\"restore_runs\"") && s.contains("\"source_service_id\"")),
            "only the service's restore runs are read: {sql:?}"
        );
    }

    #[test]
    fn an_in_place_restore_needs_local_workloads_and_docker() {
        assert_eq!(local_restore_refusal(true, true), None);
        assert!(local_restore_refusal(false, true)
            .is_some_and(|reason| reason.contains("local workloads disabled")));
        assert!(local_restore_refusal(true, false)
            .is_some_and(|reason| reason.contains("no Docker daemon")));
    }

    fn seed() -> RestoreSeed {
        RestoreSeed {
            ordinal: 1,
            ordinals: vec![0, 1, 2],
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

    /// Restored members keep their numbers, also those that others were skipped
    /// for. Rows no cluster can be built from are numbered afresh.
    #[test]
    fn a_rebuilt_member_keeps_its_number() {
        let rebuilt = |rows: &[(i32, &str)]| {
            let members: Vec<_> = rows
                .iter()
                .map(|(ordinal, role)| cluster_member(*ordinal, role, "running"))
                .collect();
            rebuilt_ordinals(&members)
        };
        for (rows, ordinals) in [
            ([(0, "monitor"), (1, "replica"), (3, "replica")], [0, 1, 3]),
            ([(1, "replica"), (2, "monitor"), (3, "replica")], [1, 2, 3]),
            ([(0, "replica"), (1, "monitor"), (2, "replica")], [1, 0, 2]),
            ([(0, "monitor"), (2, "replica"), (2, "replica")], [0, 1, 2]),
            ([(0, "monitor"), (1, "replica"), (10, "replica")], [0, 1, 2]),
        ] {
            assert_eq!(rebuilt(&rows), ordinals, "{rows:?}");
        }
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
        assert_eq!(member_creation_order(&roles, None), vec![1, 0, 2, 3]);
        // A seed out of range or naming the monitor never drops a member.
        assert_eq!(member_creation_order(&roles, Some(9)), vec![1, 0, 2, 3]);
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

    /// The moment a standby finishes catching up: it reports `secondary`
    /// first, and only then does the monitor assign the seed `primary`,
    /// which the seed reports on its next keeper pass. Meanwhile the seed
    /// reports `wait_primary`, which takes writes, so the restore sees its
    /// writer and its standby, not a gap.
    #[test]
    fn a_seed_reporting_wait_primary_on_its_way_to_primary_is_the_writer() {
        let seed = "postgres-orders-1";
        let mut promoting = cluster_member_health(seed, "wait_primary");
        promoting.goal_state = "primary".to_string();
        let health = health_report(vec![
            promoting,
            cluster_member_health("postgres-orders-2", "secondary"),
        ]);
        assert_eq!(
            restored_primary_verdict(&health, seed),
            RestoredPrimary::Seed
        );
        assert_eq!(
            restored_standbys_verdict(&health, &["postgres-orders-2".to_string()]),
            RestoredStandbys::Joined
        );
    }

    /// The last report before `running` is written must confirm the writer
    /// as well as the standbys, and a cluster without standbys is judged on
    /// its writer alone.
    #[test]
    fn the_final_check_confirms_the_writer_and_the_standbys_on_one_report() {
        let seed = "postgres-orders-1";
        let standbys = vec!["postgres-orders-2".to_string()];
        let mut promoting = cluster_member_health(seed, "wait_primary");
        promoting.goal_state = "primary".to_string();
        let healthy = health_report(vec![
            promoting,
            cluster_member_health("postgres-orders-2", "secondary"),
        ]);
        assert_eq!(final_restore_verdict(&healthy, seed, &standbys), Ok(()));

        // The seed failed its health check after the identity check: the
        // standby is still a fresh secondary, but nothing confirms a writer.
        let mut failing = cluster_member_health(seed, "primary");
        failing.health = 0;
        let unhealthy_seed = health_report(vec![
            failing,
            cluster_member_health("postgres-orders-2", "secondary"),
        ]);
        assert!(matches!(
            final_restore_verdict(&unhealthy_seed, seed, &standbys),
            Err(FinalRestoreCheck::WriterUnconfirmed(_))
        ));

        let usurped = health_report(vec![
            cluster_member_health(seed, "secondary"),
            cluster_member_health("postgres-orders-2", "primary"),
        ]);
        assert_eq!(
            final_restore_verdict(&usurped, seed, &standbys),
            Err(FinalRestoreCheck::Usurped("postgres-orders-2".to_string()))
        );

        let lagging = health_report(vec![
            cluster_member_health(seed, "primary"),
            cluster_member_health("postgres-orders-2", "catchingup"),
        ]);
        assert!(matches!(
            final_restore_verdict(&lagging, seed, &standbys),
            Err(FinalRestoreCheck::StandbyWaiting(states)) if states.contains("catchingup")
        ));

        // No standby configured: a monitor that cannot be read leaves the
        // writer unconfirmed; it is not reported as a missing standby.
        let mut unreadable = health_report(vec![]);
        unreadable.monitor_error = Some("connection refused".to_string());
        assert!(matches!(
            final_restore_verdict(&unreadable, seed, &[]),
            Err(FinalRestoreCheck::WriterUnconfirmed(states))
                if states.contains("connection refused")
        ));
        let alone = health_report(vec![cluster_member_health(seed, "single")]);
        assert_eq!(final_restore_verdict(&alone, seed, &[]), Ok(()));
    }

    #[test]
    fn the_restore_waits_for_every_standby_to_be_a_healthy_secondary() {
        let seed = "postgres-orders-1";
        let standbys = vec![
            "postgres-orders-2".to_string(),
            "postgres-orders-3".to_string(),
        ];
        let joined = health_report(vec![
            cluster_member_health(seed, "primary"),
            cluster_member_health("postgres-orders-2", "secondary"),
            cluster_member_health("postgres-orders-3", "secondary"),
        ]);
        assert_eq!(
            restored_standbys_verdict(&joined, &standbys),
            RestoredStandbys::Joined
        );
        // No standby configured: nothing to wait for.
        assert_eq!(
            restored_standbys_verdict(&joined, &[]),
            RestoredStandbys::Joined
        );

        // One still cloning, one not registered yet.
        let cloning = health_report(vec![
            cluster_member_health(seed, "wait_primary"),
            cluster_member_health("postgres-orders-2", "catchingup"),
        ]);
        assert!(matches!(
            restored_standbys_verdict(&cloning, &standbys),
            RestoredStandbys::Waiting(states)
                if states.contains("postgres-orders-2: catchingup")
                    && states.contains("postgres-orders-3: not registered")
        ));

        // `secondary` on a row the monitor no longer vouches for is not a
        // working standby.
        let mut stale = cluster_member_health("postgres-orders-2", "secondary");
        stale.seconds_since_report = 600;
        let mut unhealthy = cluster_member_health("postgres-orders-3", "secondary");
        unhealthy.health = 0;
        let silent = health_report(vec![
            cluster_member_health(seed, "primary"),
            stale,
            unhealthy,
        ]);
        assert!(matches!(
            restored_standbys_verdict(&silent, &standbys),
            RestoredStandbys::Waiting(states)
                if states.contains("postgres-orders-2") && states.contains("postgres-orders-3")
        ));

        let mut unreadable = health_report(vec![]);
        unreadable.monitor_error = Some("connection refused".to_string());
        assert!(matches!(
            restored_standbys_verdict(&unreadable, &standbys),
            RestoredStandbys::Waiting(states) if states.contains("connection refused")
        ));

        // A standby recorded down cannot join by waiting.
        let mut down = health_report(vec![cluster_member_health(seed, "wait_primary")]);
        down.down_members.push(DownDataMember {
            container_name: "postgres-orders-3".to_string(),
            provisioning_failed: false,
            lost: false,
            unregistered: false,
            ordinal: 2,
        });
        assert_eq!(
            restored_standbys_verdict(&down, &standbys),
            RestoredStandbys::Down("postgres-orders-3".to_string())
        );
        // Another service member being down is not this restore's standby.
        down.down_members[0].container_name = "postgres-other-2".to_string();
        assert!(matches!(
            restored_standbys_verdict(&down, &standbys),
            RestoredStandbys::Waiting(_)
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
