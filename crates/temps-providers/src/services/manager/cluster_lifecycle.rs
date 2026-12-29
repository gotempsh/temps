// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Cluster start/stop claims, role reconcilers and cluster retry.

use super::member_ownership::{volume_to_keep, MemberRemains};
use crate::services::*;
use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    TransactionTrait,
};
use temps_entities::{external_services, service_members};
use tracing::{debug, error, info, warn};

/// The Retries and member removals running in this process, the clean-up of a
/// container a removed member left on its node included. Both delete members'
/// containers and data by name, and a Retry gives the names to new members, so
/// neither starts on a cluster while the other runs: a removal still waiting on
/// a stop or a drop would otherwise delete the new member of that name, or drop
/// it from the new monitor.
///
/// An in-place restore's teardown claim refuses a cluster a Retry is
/// rebuilding under the same row lock (`claim_cluster_for_teardown`), and a
/// Retry refuses a cluster an active in-place restore run holds. A restore can
/// run in another process (the CLI), so it and a removal exclude each other by
/// what the rows say instead (`removal_may_still_run`).
///
/// Kept in memory: only the server process runs Retry and removals, and a
/// restart, which ends all of them, releases them.
#[derive(Debug, Default)]
pub(crate) struct ClusterWork(std::sync::Mutex<RunningWork>);

#[derive(Debug, Default)]
struct RunningWork {
    /// Clusters a Retry is rebuilding.
    retries: std::collections::HashSet<i32>,
    /// What is being removed, with its cluster's service.
    removals: std::collections::HashSet<(i32, RemovalOf)>,
}

/// What a removal removes from a cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RemovalOf {
    /// The member with this id.
    Member(i32),
    /// The container a removed member left on its node, by the id of its
    /// `orphaned_service_containers` record.
    LeftContainer(i32),
}

impl std::fmt::Display for RemovalOf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Member(id) => write!(f, "member {id}"),
            Self::LeftContainer(id) => write!(f, "leftover container {id}"),
        }
    }
}

/// Why a Retry or a removal cannot start on a cluster now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ClusterWorkConflict {
    #[error("a Retry is rebuilding cluster service {service_id}")]
    RetryRunning { service_id: i32 },
    #[error("{what} of cluster service {service_id} is being removed")]
    RemovalRunning { service_id: i32, what: RemovalOf },
}

impl ClusterWorkConflict {
    /// The answer to a Retry this stops.
    fn refusing_retry(self) -> ExternalServiceError {
        let (Self::RetryRunning { service_id } | Self::RemovalRunning { service_id, .. }) = self;
        ExternalServiceError::ParameterValidationFailed {
            service_id,
            reason: format!("{self}; run Retry again once that has ended"),
        }
    }

    /// The answer to a removal of `member` this stops.
    pub(super) fn refusing_removal(self, member: &service_members::Model) -> ExternalServiceError {
        match self {
            Self::RetryRunning { service_id } => ExternalServiceError::ClusterNotSettled {
                service_id,
                action: "remove a member from",
                status: "creating".to_string(),
                remedy: "A Retry is rebuilding it. Wait until that has ended, then retry",
            },
            Self::RemovalRunning { service_id, .. } => {
                ExternalServiceError::ClusterMemberRemovalIncomplete {
                    service_id,
                    member_id: member.id,
                    container_name: member.container_name.clone(),
                    reason: "another request is already removing it".to_string(),
                }
            }
        }
    }
}

impl ClusterWork {
    fn running(&self) -> std::sync::MutexGuard<'_, RunningWork> {
        // The sets stay consistent whatever panicked while holding them.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether a Retry of `service_id` is running in this process.
    pub(super) fn is_retrying(&self, service_id: i32) -> bool {
        self.running().retries.contains(&service_id)
    }
}

/// One Retry's entry in [`ClusterWork`], removed when it is dropped: when
/// the claim's transaction fails to commit, or the rebuild ends or panics.
#[derive(Debug)]
pub(super) struct ClusterRetryClaim {
    work: std::sync::Arc<ClusterWork>,
    service_id: i32,
}

impl ClusterRetryClaim {
    /// Record a Retry of `service_id`. `Err` says what already runs: another
    /// Retry, which keeps its record, since only its own claim removes it, or
    /// the removal of a member. Taken while the Retry holds the service's row
    /// lock.
    pub(super) fn try_new(
        work: &std::sync::Arc<ClusterWork>,
        service_id: i32,
    ) -> Result<Self, ClusterWorkConflict> {
        let mut running = work.running();
        if let Some((_, what)) = running.removals.iter().find(|(id, _)| *id == service_id) {
            let what = *what;
            return Err(ClusterWorkConflict::RemovalRunning { service_id, what });
        }
        if !running.retries.insert(service_id) {
            return Err(ClusterWorkConflict::RetryRunning { service_id });
        }
        Ok(Self {
            work: work.clone(),
            service_id,
        })
    }
}

impl Drop for ClusterRetryClaim {
    fn drop(&mut self) {
        self.work.running().retries.remove(&self.service_id);
    }
}

/// One removal's entry in [`ClusterWork`], from before it is admitted to its
/// end, and removed when it is dropped.
#[derive(Debug)]
pub(super) struct MemberRemovalClaim {
    work: std::sync::Arc<ClusterWork>,
    service_id: i32,
    what: RemovalOf,
}

impl MemberRemovalClaim {
    /// Record the removal of `what` from `service_id`. `Err` says what already
    /// runs: another removal of the same, or a Retry of the cluster. Other
    /// removals from the cluster may run beside it.
    pub(super) fn try_new(
        work: &std::sync::Arc<ClusterWork>,
        service_id: i32,
        what: RemovalOf,
    ) -> Result<Self, ClusterWorkConflict> {
        let mut running = work.running();
        if running.retries.contains(&service_id) {
            return Err(ClusterWorkConflict::RetryRunning { service_id });
        }
        if !running.removals.insert((service_id, what)) {
            return Err(ClusterWorkConflict::RemovalRunning { service_id, what });
        }
        Ok(Self {
            work: work.clone(),
            service_id,
            what,
        })
    }
}

impl Drop for MemberRemovalClaim {
    fn drop(&mut self) {
        self.work
            .running()
            .removals
            .remove(&(self.service_id, self.what));
    }
}

/// Why a cluster Stop could not stop one member
/// (see `ExternalServiceManager::stop_member_recorded_first`). Its text
/// goes into the Stop's report, after the member's name.
/// A Stop's or Start's claim on a cluster: the token it wrote (see
/// `external_services.claim_token`). Refreshed and released only while the
/// row still carries that token, so a holder that stalled and was taken
/// over cannot write over the new holder's claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ClusterClaim {
    pub(super) service_id: i32,
    pub(super) action: ClusterLifecycleAction,
    token: uuid::Uuid,
}

impl ClusterClaim {
    /// The token this claim wrote. Only the Docker-backed tests read it.
    #[cfg(all(test, feature = "docker-tests"))]
    pub(super) fn token(&self) -> uuid::Uuid {
        self.token
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum MemberStopError {
    /// Nothing changed: the container was not touched.
    #[error(
        "member {member_id}'s row could not be recorded {status} before stopping it: {source}"
    )]
    RecordBeforeStop {
        member_id: i32,
        status: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
    /// The container could not be stopped; its row reads as before.
    #[error("member {member_id} could not be stopped: {reason}")]
    Stop { member_id: i32, reason: String },
    /// Stopping the container failed and what it is doing now could not be
    /// confirmed: its row stays stopped, which nothing starts on its own.
    #[error(
        "member {member_id} could not be confirmed stopped: {reason}; it now reads {observed}, \
         so its row stays stopped"
    )]
    Unconfirmed {
        member_id: i32,
        reason: String,
        observed: String,
    },
    /// The container could not be stopped, and its row could not be put
    /// back, so it reads `status`, which nothing starts on its own.
    #[error(
        "member {member_id} could not be stopped: {reason}; its row still reads '{status}' \
         because restoring '{previous}' failed: {source}"
    )]
    Restore {
        member_id: i32,
        reason: String,
        status: &'static str,
        previous: String,
        #[source]
        source: sea_orm::DbErr,
    },
}

/// What a cluster Stop records for a member, already recorded stopped,
/// whose container stop returned an error, judged by `observed`, what the
/// container is doing now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AfterFailedStop {
    /// It runs (or is missing, as before the Stop): the stop failed, and
    /// the row goes back to what it was.
    Restore,
    /// It is stopped: the stop took effect despite the error.
    Stopped,
    /// Unknown or changing: the row stays stopped, which nothing starts on
    /// its own, rather than reading running for a container that may not
    /// run.
    KeepStopped,
}

pub(super) fn after_failed_stop(observed: &MemberContainerState) -> AfterFailedStop {
    match observed {
        MemberContainerState::Running | MemberContainerState::Missing => AfterFailedStop::Restore,
        MemberContainerState::NotRunning { .. } => AfterFailedStop::Stopped,
        MemberContainerState::Transitioning { .. } | MemberContainerState::Unknown { .. } => {
            AfterFailedStop::KeepStopped
        }
    }
}

impl ExternalServiceManager {
    /// Spawn the per-cluster Postgres role reconciler. Idempotent — if one is
    /// already running for `service_id`, returns immediately.
    /// Discover every running cluster service in the DB and spawn a role
    /// reconciler for each. Idempotent — calling multiple times leaves
    /// existing reconcilers alone (the inner `spawn_role_reconciler`
    /// guards on `reconciler_shutdowns`). Called once during plugin
    /// startup so reconcilers exist after every restart, not just for
    /// clusters created in this process's lifetime.
    pub async fn spawn_reconcilers_for_existing_clusters(&self) {
        let candidates = match external_services::Entity::find()
            .filter(external_services::Column::Topology.eq("cluster"))
            .filter(external_services::Column::Status.eq("running"))
            .filter(external_services::Column::ServiceType.eq("postgres"))
            .all(self.db.as_ref())
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                warn!(
                    error = %e,
                    "Failed to load running clusters at startup; reconcilers won't run \
                     until a member is added or the cluster is recreated"
                );
                return;
            }
        };
        if candidates.is_empty() {
            debug!("No running cluster services found at startup");
            self.primary_endpoints.mark_loaded();
        } else {
            info!(
                count = candidates.len(),
                "Spawning role reconcilers for existing clusters"
            );
            for svc in &candidates {
                self.spawn_role_reconciler(svc.id, svc.name.clone()).await;
            }
            // Every cluster is now in the endpoint table or pending in it,
            // so workers may drop one that is neither. Until then (and if
            // the clusters could not be listed above) they keep the
            // endpoints they had before this process started.
            self.primary_endpoints.mark_loaded();
            // Upgrade clusters created before SCRAM auth (and re-converge
            // upgraded ones). Sequential and after the reconcilers are up:
            // a slow or unreachable member delays only this loop.
            for svc in &candidates {
                if let Err(e) = self.upgrade_cluster_auth(svc.id).await {
                    warn!(
                        service_id = svc.id,
                        service_name = %svc.name,
                        error = %e,
                        "Could not upgrade cluster to SCRAM auth for its infrastructure \
                         roles; it keeps its previous authentication until the next start"
                    );
                }
            }
        }

        // Run the stuck-row watchdog after the reconcilers come up so
        // failed/stuck members appear as `failed` immediately to the
        // UI, instead of hanging in `creating` forever.
        self.fail_abandoned_provisioning_rows().await;

        // Converge every cluster on its TLS setting (and renew a managed
        // certificate nearing expiry) last, on its own task: one apply can
        // take up to two minutes per data node, which must delay neither the
        // watchdog above nor start-up.
        let ids: Vec<i32> = candidates.iter().map(|svc| svc.id).collect();
        self.spawn_cluster_server_tls_reconcile(ids, "control plane start");
    }

    /// One-shot scan at startup: any `service_members` row whose
    /// `provisioning_step` is in flight AND whose `updated_at` is
    /// older than `STUCK_ROW_THRESHOLD` is marked `failed`. This
    /// happens when the control plane was killed mid-`add_cluster_member`
    /// — without this, the row would stay at `INSERTING_ROW` /
    /// `PROVISIONING_CONTAINER` forever and the operator would have
    /// no way to clean it up except hand-editing the DB.
    ///
    /// 15 minutes is generous: a cold-cache image pull on a slow
    /// connection can take 5+ minutes; doubling that as a timeout
    /// avoids killing legitimately slow provisions on flaky networks.
    async fn fail_abandoned_provisioning_rows(&self) {
        const STUCK_ROW_THRESHOLD: chrono::Duration = chrono::Duration::minutes(15);

        let cutoff = Utc::now() - STUCK_ROW_THRESHOLD;
        let in_flight = [
            member_provisioning_step::INSERTING_ROW,
            member_provisioning_step::PROVISIONING_CONTAINER,
            member_provisioning_step::REGISTERING_DNS,
        ];

        let stuck = match service_members::Entity::find()
            .filter(service_members::Column::Status.eq("creating"))
            .filter(service_members::Column::ProvisioningStep.is_in(in_flight))
            .filter(service_members::Column::UpdatedAt.lt(cutoff))
            .all(self.db.as_ref())
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                warn!(
                    error = %e,
                    "Failed to scan for stuck cluster member rows at startup; \
                     any half-provisioned members from a previous run will stay \
                     in 'creating' until manually fixed"
                );
                return;
            }
        };
        if stuck.is_empty() {
            return;
        }

        warn!(
            count = stuck.len(),
            threshold_minutes = STUCK_ROW_THRESHOLD.num_minutes(),
            "Found cluster member rows stuck mid-provisioning across a control \
             plane restart; marking them failed so the operator can retry"
        );
        for m in stuck {
            let member_id = m.id;
            let last_step = m.provisioning_step.clone().unwrap_or_default();
            let mut active: service_members::ActiveModel = m.into();
            active.status = Set("failed".to_string());
            active.provisioning_step = Set(Some(member_provisioning_step::FAILED.to_string()));
            active.provisioning_error = Set(Some(format!(
                "Control plane restart abandoned this provisioning attempt at step '{}'. \
                 No data was lost; click Add Replica again to retry.",
                last_step
            )));
            active.updated_at = Set(Utc::now());
            if let Err(e) = active.update(self.db.as_ref()).await {
                warn!(
                    member_id,
                    error = %e,
                    "Failed to mark abandoned member as failed; will retry next startup"
                );
            }
        }
    }

    pub(super) async fn spawn_role_reconciler(&self, service_id: i32, service_name: String) {
        let registry = self.dns_registry.clone();
        let primary_endpoints = self.primary_endpoints.clone();

        let mut shutdowns = self.reconciler_shutdowns.lock().await;
        if shutdowns.contains_key(&service_id) {
            debug!(service_id, "role reconciler already running");
            return;
        }
        let shutdown = crate::externalsvc::postgres_role_reconciler::ReconcilerShutdown::new();
        shutdowns.insert(service_id, shutdown.clone());
        drop(shutdowns);
        primary_endpoints.expect(service_id);

        let db = self.db.clone();
        let encryption = self.encryption_service.clone();
        let reconcilers = self.reconciler_shutdowns.clone();
        tokio::spawn({
            let endpoints = primary_endpoints.clone();
            let shutdown = shutdown.clone();
            let fence: Arc<dyn crate::externalsvc::postgres_role_reconciler::MemberFence> =
                Arc::new(self.clone());
            let deps = crate::externalsvc::postgres_role_reconciler::ReconcilerDeps {
                db,
                encryption,
                registry,
                endpoints: primary_endpoints,
                fence,
            };
            let supervised =
                supervise_role_reconciler(deps, service_id, service_name, shutdown.clone());
            async move {
                supervised.await;
                release_primary_endpoint(&reconcilers, &endpoints, service_id, &shutdown).await;
            }
        });
    }

    /// Stop the per-cluster role reconciler if one is running. Called from
    /// `delete_service` after the DB tx commits — paired with
    /// `DnsRegistry::delete_by_owner` so role records get dropped after the
    /// reconciler has stopped writing them.
    pub(super) async fn stop_role_reconciler(&self, service_id: i32) {
        let mut shutdowns = self.reconciler_shutdowns.lock().await;
        if let Some(notifier) = shutdowns.remove(&service_id) {
            notifier.signal();
            debug!(service_id, "role reconciler shutdown signalled");
        }
    }

    /// The checks and the switch to `creating` that [`Self::retry_cluster`]
    /// makes under the cluster's row lock, in `lock`. Returns the leftover
    /// member rows and the member list to rebuild. The caller commits on
    /// success and rolls back on error.
    pub(super) async fn claim_cluster_retry(
        &self,
        lock: &sea_orm::DatabaseTransaction,
        service_id: i32,
        member_requests: &[ClusterMemberRequest],
    ) -> Result<(Vec<service_members::Model>, Vec<ClusterMemberRequest>), ExternalServiceError>
    {
        let service = external_services::Entity::find_by_id(service_id)
            .lock_exclusive()
            .one(lock)
            .await?
            .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })?;

        if service.topology != "cluster" {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: "retry_cluster is only valid for cluster topology services".to_string(),
            });
        }

        if service.status != "failed" && service.status != "creating" {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "Service must be in 'failed' or 'creating' status to retry, current status: '{}'",
                    service.status
                ),
            });
        }

        // An in-place restore marks the cluster `creating` before it tears
        // it down, and keeps it so through the rebuild onto the backup. A
        // Retry then would rebuild it without the restored member. Restore
        // runs are created under this same row lock, so the check is
        // race-free.
        if let Some(run_id) =
            super::cluster_restore::active_in_place_restore_run(lock, service_id).await?
        {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "restore run {run_id} is restoring this cluster in place; Retry is refused \
                     until it finishes. If it fails, the service is marked failed and the \
                     restore can be run again"
                ),
            });
        }

        info!(
            "Retrying cluster initialization for service {} (current status: {})",
            service_id, service.status
        );

        // Clean up any leftover service_members and their containers
        let leftover_members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .order_by_asc(service_members::Column::Ordinal)
            .all(lock)
            .await?;

        // Reconstruct member specs from preserved records if none were provided
        let effective_members: Vec<ClusterMemberRequest> = if !member_requests.is_empty() {
            resolve_cluster_members(&service.name, member_requests)?
        } else if leftover_members.is_empty() {
            // Nothing to rebuild from: the cluster failed before any member
            // was recorded, which is what a create without a member list used
            // to do. Give it the default layout rather than asking the caller
            // to guess the format.
            info!(
                "No member records for failed cluster {}; retrying with the default layout",
                service_id
            );
            default_cluster_members()
        } else {
            info!(
                "Reconstructing member config from {} preserved records for service {}",
                leftover_members.len(),
                service_id
            );
            leftover_members
                .iter()
                .map(|m| ClusterMemberRequest {
                    role: m.role.clone(),
                    node_id: m.node_id,
                })
                .collect()
        };
        // Before tearing anything down: a member list that cannot fit would
        // only fail again after the leftover members were removed.
        validate_cluster_member_count(&service.name, effective_members.len())?;
        // So would one with a node that is gone, or whose network is down.
        let effective_members =
            Self::resolve_member_placement(lock, service_id, &effective_members)
                .await
                .map_err(|error| match error {
                    ExternalServiceError::ParameterValidationFailed { service_id, reason } => {
                        ExternalServiceError::ParameterValidationFailed {
                            service_id,
                            reason: format!(
                                "{reason} Nothing was changed: retry with a list of members on \
                                 nodes that can have them, or delete this cluster and create it \
                                 again"
                            ),
                        }
                    }
                    other => other,
                })?;
        self.refuse_taken_member_names(lock, &service, &effective_members)
            .await?;

        // Update status to "creating" and clear previous error
        let mut service_update: external_services::ActiveModel = service.into();
        service_update.status = Set("creating".to_string());
        service_update.error_message = Set(None);
        service_update.updated_at = Set(Utc::now());
        service_update.update(lock).await?;
        Ok((leftover_members, effective_members))
    }

    /// Mark cluster `service_id`, claimed by a Retry that removed nothing,
    /// failed again because of `error`. It keeps its members.
    async fn give_up_retry(&self, service_id: i32, error: &ExternalServiceError) {
        let marked = external_services::Entity::update_many()
            .col_expr(external_services::Column::Status, Expr::value("failed"))
            .col_expr(
                external_services::Column::ErrorMessage,
                Expr::value(error.to_string()),
            )
            .col_expr(
                external_services::Column::UpdatedAt,
                Expr::value(Utc::now()),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .filter(external_services::Column::Status.eq("creating"))
            .exec(self.db.as_ref())
            .await;
        if let Err(unmarked) = marked {
            // `creating` can be retried and deleted as well.
            warn!(service_id, error = %unmarked, "Could not mark a refused Retry as failed");
        }
    }

    /// What a claimed Retry of cluster `service_id` may remove of each of its
    /// `leftover` members. `Err` if it must not remove any: the cluster could
    /// not be rebuilt as `rebuilt`, or something would be lost track of, since
    /// the members' rows go with them.
    async fn remains_before_retry(
        &self,
        service_id: i32,
        leftover: &[service_members::Model],
        rebuilt: &[ClusterMemberRequest],
    ) -> Result<HashMap<i32, MemberRemains>, ExternalServiceError> {
        let not_rebuilt = |error: ExternalServiceError| match error {
            taken @ ExternalServiceError::ServiceContainerNameConflict { .. } => taken,
            error => ExternalServiceError::InternalError {
                reason: format!(
                    "{error}. The cluster was not rebuilt; retry it again, or delete it"
                ),
            },
        };
        let service = self.get_service(service_id).await?;
        self.refuse_member_names_on_shared_machines(&service, rebuilt)
            .await
            .map_err(not_rebuilt)?;
        let remains = self
            .remains_by_member(service_id, leftover)
            .await
            .map_err(not_rebuilt)?;
        match volume_to_keep(leftover, &remains) {
            None => Ok(remains),
            Some(reason) => Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "{reason}, so the cluster was not rebuilt and nothing was removed. Delete \
                     this cluster, which keeps that volume, and create it again with another name"
                ),
            }),
        }
    }

    /// Retry a failed cluster service initialization.
    ///
    /// Cleans up any leftover containers and service_members from the previous
    /// attempt, then re-runs `initialize_cluster`.
    ///
    /// If `member_requests` is empty, the original member configuration is
    /// reconstructed from the preserved `service_members` records (which are
    /// now kept with "failed" status instead of being deleted on rollback).
    pub async fn retry_cluster(
        &self,
        service_id: i32,
        member_requests: &[ClusterMemberRequest],
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        // Checked and switched to `creating` under the row lock, in one short
        // transaction committed before any container is removed: from then
        // on Stop, Start and Add Replica refuse the cluster, so none of them
        // acts on the members this retry tears down. See `claim_cluster`.
        let lock = self.db.begin().await?;
        let claimed = self
            .claim_cluster_retry(&lock, service_id, member_requests)
            .await;
        let (leftover_members, effective_members) = match claimed {
            Ok(claimed) => claimed,
            Err(error) => return Err(rollback_before_error(lock, error).await),
        };
        // Recorded before the row lock is released, so an in-place
        // restore's teardown claim, which takes the same lock, sees it.
        // Held until the rebuild below ends. `creating` passes the status
        // check, so a second Retry of the same cluster gets here too: it is
        // refused, its claim rolled back, and the running one keeps its
        // record.
        let retry_claim = match ClusterRetryClaim::try_new(&self.cluster_work, service_id) {
            Ok(claim) => claim,
            Err(conflict) => {
                return Err(rollback_before_error(lock, conflict.refusing_retry()).await)
            }
        };
        lock.commit().await?;

        let remains = match self
            .remains_before_retry(service_id, &leftover_members, &effective_members)
            .await
        {
            Ok(remains) => remains,
            Err(error) => {
                self.give_up_retry(service_id, &error).await;
                return Err(error);
            }
        };
        for member in &leftover_members {
            if !matches!(
                remains.get(&member.id),
                Some(MemberRemains::ContainerAndVolume)
            ) {
                continue;
            }
            // Try to remove the container (ignore errors — it may not exist)
            if let Some(node_id) = member.node_id {
                if let Ok(client) = self.get_remote_client(node_id).await {
                    if let Err(e) = client.remove_service(&member.container_name).await {
                        warn!(
                            "Retry cleanup: failed to remove remote container '{}' on node {}: {}",
                            member.container_name, node_id, e
                        );
                    }
                }
            } else if let Some(docker) = self.docker.get() {
                let _ = docker
                    .remove_container(
                        &member.container_name,
                        Some(bollard::query_parameters::RemoveContainerOptions {
                            force: true,
                            ..Default::default()
                        }),
                    )
                    .await;

                // Also remove the volume
                let volume_name = format!("{}_data", member.container_name);
                let _ = docker
                    .remove_volume(
                        &volume_name,
                        None::<bollard::query_parameters::RemoveVolumeOptions>,
                    )
                    .await;
            } else {
                debug!(
                    container_name = %member.container_name,
                    "Retry cleanup: no local Docker daemon in this process; nothing to remove locally"
                );
            }
        }

        // Delete leftover member records
        if !leftover_members.is_empty() {
            service_members::Entity::delete_many()
                .filter(service_members::Column::ServiceId.eq(service_id))
                .exec(self.db.as_ref())
                .await?;
            info!(
                "Retry cleanup: removed {} leftover member records for service {}",
                leftover_members.len(),
                service_id
            );
        }

        // Spawn background task to re-initialize (same pattern as create).
        // `self.clone()`, not `ExternalServiceManager::new(...)` -- see the
        // struct's doc comment: a fresh instance would allocate its own empty
        // `reconciler_shutdowns` map, orphaning any reconciler this retry
        // spawns from `stop_role_reconciler` on the real, shared manager.
        let manager = self.clone();
        let db = self.db.clone();
        let members = effective_members;

        tokio::spawn(async move {
            let _retry_claim = retry_claim;
            let result = manager.initialize_cluster(service_id, &members).await;

            match result {
                Ok(()) => {
                    info!(
                        "Cluster service {} retry succeeded (background)",
                        service_id
                    );
                }
                Err(e) => {
                    error!(
                        "Cluster service {} retry failed (background): {}",
                        service_id, e
                    );

                    let update_result: Result<_, sea_orm::DbErr> = async {
                        let mut svc: external_services::ActiveModel =
                            external_services::Entity::find_by_id(service_id)
                                .one(db.as_ref())
                                .await?
                                .ok_or(sea_orm::DbErr::RecordNotFound(
                                    "Service not found during retry rollback".to_string(),
                                ))?
                                .into();
                        svc.status = Set("failed".to_string());
                        svc.error_message = Set(Some(e.to_string()));
                        svc.updated_at = Set(Utc::now());
                        svc.update(db.as_ref()).await?;
                        Ok(())
                    }
                    .await;

                    if let Err(db_err) = update_result {
                        error!(
                            "Failed to update service {} status to 'failed' after retry: {}",
                            service_id, db_err
                        );
                    }
                }
            }
        });

        self.get_service_info(service_id).await
    }

    /// Stop or start every member of cluster `service_id`, in
    /// [`cluster_lifecycle_order`], and record the cluster's new status.
    /// Volumes are never touched.
    ///
    /// The cluster is first claimed (`stopping`/`starting`, see
    /// [`Self::claim_cluster`]); no transaction or connection is held while
    /// containers change. Each member's row is written on its own as soon as
    /// that member changed, so a failed write cannot undo the others; it
    /// counts as that member's failure, which halts a Stop like any other.
    ///
    /// Stopping halts at the first member that cannot be stopped: carrying on
    /// would stop the primary while a standby still runs, which is exactly
    /// the failover the order exists to avoid. Starting attempts every
    /// member. Either way the error names each failed member and what was
    /// and was not done. A member whose provisioning failed keeps its
    /// `failed` status, so the next Start still skips it.
    pub(super) async fn run_cluster_lifecycle(
        &self,
        service_id: i32,
        action: ClusterLifecycleAction,
    ) -> Result<(), ExternalServiceError> {
        let (service, claim) = self.claim_cluster(service_id, action, false).await?;
        self.drive_claimed_cluster(service, claim).await
    }

    /// Finish a Start of cluster `service_id` whose process died: run it
    /// like [`Self::run_cluster_lifecycle`], but only if the cluster still
    /// holds that abandoned `starting` claim when it is taken over. An
    /// operator who stopped (or started) the cluster since the abandoned
    /// claim was seen decided what it should be, and nothing is resumed.
    pub(super) async fn resume_abandoned_cluster_start(
        &self,
        service_id: i32,
    ) -> Result<(), ExternalServiceError> {
        let action = ClusterLifecycleAction::Start;
        let (service, claim) = self.claim_cluster(service_id, action, true).await?;
        self.drive_claimed_cluster(service, claim).await
    }

    /// Act on the members of cluster `service`, held by `claim`, and
    /// release the claim with the result.
    pub(super) async fn drive_claimed_cluster(
        &self,
        service: external_services::Model,
        claim: ClusterClaim,
    ) -> Result<(), ExternalServiceError> {
        let service_id = service.id;
        let action = claim.action;
        let outcome = self.drive_cluster_members(&service, &claim).await;
        // Taken over, or ownership unknown, possibly after some members
        // changed: neither is "nothing changed", so the claim is not
        // released to the previous status. A new holder decides the
        // cluster; an unconfirmed claim is left to go stale, and stale
        // recovery finishes a Start (or the operator a Stop).
        if let Err(
            lost @ (ExternalServiceError::ClusterClaimTakenOver { .. }
            | ExternalServiceError::ClusterClaimUnconfirmed { .. }),
        ) = outcome
        {
            return Err(lost);
        }

        let previous = cluster_status_before_claim(&service.status);
        let (status, error_message) = match &outcome {
            // A cluster whose provisioning failed stays `failed` after a
            // Stop, so Retry remains available.
            Ok(report) if report.failures.is_empty() && service.status == "failed" => {
                ("failed", service.error_message.clone())
            }
            Ok(report) if report.failures.is_empty() => (action.member_status(), None),
            Ok(report) => (
                previous,
                Some(cluster_lifecycle_failure(&service, action, report).to_string()),
            ),
            // Refused, or the members could not be read: nothing changed.
            Err(_) => (previous, service.error_message.clone()),
        };

        // A Start that leaves the cluster `running` still wants every member
        // up: one it could not start (its node's agent was unreachable, say)
        // is recorded `exited`, so the health monitor keeps starting it with
        // backoff instead of leaving it stopped until someone notices.
        // Written while the claim is held, before the watch can see it. If
        // it cannot be written, the claim is not released: the Start stays
        // unfinished, and the health monitor finishes it once the claim is
        // stale (see `resume_abandoned_cluster_start`).
        let mut handed_off = true;
        if let Ok(report) = &outcome {
            if action == ClusterLifecycleAction::Start
                && status == "running"
                && !report.failed_member_ids.is_empty()
            {
                handed_off = self
                    .hand_unstarted_members_to_watch(service_id, &report.failed_member_ids)
                    .await;
            }
        }

        // The role reconciler keeps the cluster's primary DNS record
        // pointed at the live primary. It is only started for running
        // clusters at boot, so a cluster started here needs its own.
        // Changed while the claim is held, so a Stop finishing late cannot
        // shut down the reconciler of a Start that ran after it.
        if let Ok(report) = &outcome {
            match action {
                ClusterLifecycleAction::Start if !report.done.is_empty() => {
                    self.spawn_role_reconciler(service_id, service.name.clone())
                        .await;
                }
                ClusterLifecycleAction::Stop if report.failures.is_empty() => {
                    self.stop_role_reconciler(service_id).await;
                }
                _ => {}
            }
        }
        if handed_off
            && !self
                .release_cluster_claim(&claim, status, error_message)
                .await?
        {
            // Taken over after the last member: this action's result was
            // not recorded, and the new holder decides the cluster.
            let done = match &outcome {
                Ok(report) => report.progress(),
                Err(_) => "none".to_string(),
            };
            return Err(ExternalServiceError::ClusterClaimTakenOver {
                service_id,
                action: action.verb(),
                done,
            });
        }

        self.spawn_server_tls_pass_after_start(service_id, action, &outcome);

        let report = outcome?;
        if report.failures.is_empty() {
            Ok(())
        } else {
            Err(cluster_lifecycle_failure(&service, action, &report))
        }
    }

    /// Record the `stopped` members `member_ids` of cluster `service_id`,
    /// which a Start that leaves it running could not start, as `exited`.
    /// Returns whether that was recorded; a failed write is logged.
    async fn hand_unstarted_members_to_watch(&self, service_id: i32, member_ids: &[i32]) -> bool {
        match service_members::Entity::update_many()
            .col_expr(
                service_members::Column::Status,
                sea_orm::sea_query::Expr::value(MEMBER_EXITED_STATUS),
            )
            .col_expr(
                service_members::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(service_members::Column::ServiceId.eq(service_id))
            .filter(service_members::Column::Id.is_in(member_ids.iter().copied()))
            .filter(service_members::Column::Status.eq("stopped"))
            .exec(self.db.as_ref())
            .await
        {
            Ok(_) => true,
            Err(e) => {
                error!(
                    service_id,
                    ?member_ids,
                    error = %e,
                    "Could not hand the cluster members a Start could not start to the health \
                     monitor; leaving the Start unfinished so it is finished once its claim \
                     is stale"
                );
                false
            }
        }
    }

    /// After a Start that brought members up, converge the data nodes on
    /// their TLS setting. Data nodes keep their certificate across
    /// restarts, so this applies a mode changed while the cluster was
    /// stopped, a renewal, or a member that missed an earlier change.
    ///
    /// Not async on purpose: the pass runs on its own task, which this only
    /// starts. It never fails the Start, and waiting for every data node to
    /// switch (each up to the member apply deadline, behind any TLS change
    /// holding the service's lock) would hold the Start response for
    /// minutes. Returns the pass's task, or `None` when there is none.
    fn spawn_server_tls_pass_after_start(
        &self,
        service_id: i32,
        action: ClusterLifecycleAction,
        outcome: &Result<ClusterLifecycleReport, ExternalServiceError>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        (action == ClusterLifecycleAction::Start
            && outcome.as_ref().is_ok_and(|report| !report.done.is_empty()))
        .then(|| self.spawn_cluster_server_tls_reconcile(vec![service_id], "cluster start"))
    }

    /// Claim cluster `service_id` for `action`: under the row lock, check
    /// [`cluster_claim_decision`] and move it to `stopping`/`starting`.
    /// Returns the cluster as it was before the claim. With
    /// `only_abandoned_claim`, only a stale claim of this same action is
    /// taken over (see [`Self::resume_abandoned_cluster_start`]).
    ///
    /// The row lock lives only for this check and write. Add Replica and
    /// Retry check the status under the same lock, so once the claim
    /// commits neither can change the member set a Stop/Start is acting
    /// on, and a second Stop/Start is refused as busy.
    pub(super) async fn claim_cluster(
        &self,
        service_id: i32,
        action: ClusterLifecycleAction,
        only_abandoned_claim: bool,
    ) -> Result<(external_services::Model, ClusterClaim), ExternalServiceError> {
        let txn = self.db.begin().await?;
        let claimed = async {
            let service = external_services::Entity::find_by_id(service_id)
                .lock_exclusive()
                .one(&txn)
                .await?
                .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })?;
            if only_abandoned_claim && service.status != action.claim_status() {
                return Err(ExternalServiceError::ClusterNotSettled {
                    service_id,
                    action: "finish the interrupted start of",
                    status: service.status.clone(),
                    remedy: "Another action took it over since the interrupted Start was found; \
                             its decision stands and nothing was resumed",
                });
            }
            cluster_claim_decision(
                service_id,
                &service.status,
                cluster_claim_refreshed_at(&service),
                Utc::now(),
                action,
            )?;
            // A fresh token, also when taking over a stale claim: the
            // former holder's writes, filtered by its own token, then
            // match nothing.
            let claim = ClusterClaim {
                service_id,
                action,
                token: uuid::Uuid::new_v4(),
            };
            let now = Utc::now();
            external_services::Entity::update_many()
                .col_expr(
                    external_services::Column::Status,
                    sea_orm::sea_query::Expr::value(action.claim_status()),
                )
                .col_expr(
                    external_services::Column::ClaimToken,
                    sea_orm::sea_query::Expr::value(Some(claim.token)),
                )
                .col_expr(
                    external_services::Column::ClaimHeartbeatAt,
                    sea_orm::sea_query::Expr::value(Some(now)),
                )
                .col_expr(
                    external_services::Column::UpdatedAt,
                    sea_orm::sea_query::Expr::value(now),
                )
                .filter(external_services::Column::Id.eq(service_id))
                .exec(&txn)
                .await?;
            Ok((service, claim))
        }
        .await;
        let claimed = match claimed {
            Ok(claimed) => claimed,
            Err(error) => return Err(rollback_before_error(txn, error).await),
        };
        txn.commit().await?;
        Ok(claimed)
    }

    /// Refresh `claim`'s heartbeat so it is not mistaken for one whose
    /// process died (see [`CLUSTER_CLAIM_STALE_AFTER`]). Returns whether the
    /// cluster still holds this claim; `false` once another action took it
    /// over.
    pub(super) async fn refresh_cluster_claim(
        &self,
        claim: &ClusterClaim,
    ) -> Result<bool, sea_orm::DbErr> {
        let now = Utc::now();
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::ClaimHeartbeatAt,
                sea_orm::sea_query::Expr::value(Some(now)),
            )
            // Also `updated_at`, which a binary older than the heartbeat
            // column (after a rollback) ages a claim by.
            .col_expr(
                external_services::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(now),
            )
            .filter(external_services::Column::Id.eq(claim.service_id))
            .filter(external_services::Column::Status.eq(claim.action.claim_status()))
            .filter(cluster_claim_token_is(Some(claim.token)))
            .exec(self.db.as_ref())
            .await
            .map(|result| result.rows_affected > 0)
    }

    /// End `claim` with the cluster's resulting status. Only a claim this
    /// action still holds is replaced: one another action took over is
    /// left to it. Returns whether the claim was released.
    pub(super) async fn release_cluster_claim(
        &self,
        claim: &ClusterClaim,
        status: &str,
        error_message: Option<String>,
    ) -> Result<bool, ExternalServiceError> {
        let ClusterClaim {
            service_id, action, ..
        } = *claim;
        let released = external_services::Entity::update_many()
            .col_expr(
                external_services::Column::Status,
                sea_orm::sea_query::Expr::value(status),
            )
            .col_expr(
                external_services::Column::ErrorMessage,
                sea_orm::sea_query::Expr::value(error_message),
            )
            .col_expr(
                external_services::Column::ClaimToken,
                sea_orm::sea_query::Expr::value(Option::<uuid::Uuid>::None),
            )
            .col_expr(
                external_services::Column::ClaimHeartbeatAt,
                sea_orm::sea_query::Expr::value(Option::<chrono::DateTime<Utc>>::None),
            )
            .col_expr(
                external_services::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .filter(external_services::Column::Status.eq(action.claim_status()))
            .filter(cluster_claim_token_is(Some(claim.token)))
            .exec(self.db.as_ref())
            .await
            .map_err(|e| {
                error!(
                    service_id,
                    error = %e,
                    "Cluster {} finished on its members but its status stayed '{}'; \
                     another Stop or Start may take it over after {} minutes",
                    action.verb(),
                    action.claim_status(),
                    CLUSTER_CLAIM_STALE_AFTER.num_minutes()
                );
                ExternalServiceError::from(e)
            })?
            .rows_affected
            > 0;
        if !released {
            warn!(
                service_id,
                "Cluster {} finished, but another action took the cluster over after this one \
                 stalled; left the cluster's status to that action",
                action.verb()
            );
        }
        Ok(released)
    }

    /// Act on the members of a cluster held by `claim`. `Err` when nothing
    /// was done (the members could not be read, or one is still being
    /// provisioned), or when another action took the cluster over: then
    /// this one stops before its next member.
    pub(super) async fn drive_cluster_members(
        &self,
        service: &external_services::Model,
        claim: &ClusterClaim,
    ) -> Result<ClusterLifecycleReport, ExternalServiceError> {
        let service_id = service.id;
        let action = claim.action;
        let mut members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .order_by_asc(service_members::Column::Ordinal)
            .all(self.db.as_ref())
            .await?;
        if service.status == "failed" {
            let abandoned = settle_members_of_failed_cluster(&mut members);
            if !abandoned.is_empty() {
                // Saved before any container changes, so the API stops
                // reporting these members as still being provisioned.
                service_members::Entity::update_many()
                    .col_expr(
                        service_members::Column::Status,
                        sea_orm::sea_query::Expr::value("failed"),
                    )
                    .col_expr(
                        service_members::Column::ProvisioningStep,
                        sea_orm::sea_query::Expr::value(Some(
                            member_provisioning_step::FAILED.to_string(),
                        )),
                    )
                    .col_expr(
                        service_members::Column::UpdatedAt,
                        sea_orm::sea_query::Expr::value(Utc::now()),
                    )
                    .filter(service_members::Column::Id.is_in(abandoned))
                    .filter(service_members::Column::Status.is_in(["pending", "creating"]))
                    .exec(self.db.as_ref())
                    .await?;
            }
        }
        if let Some(busy) = members
            .iter()
            .find(|m| !cluster_member_is_settled(&m.status))
        {
            return Err(ExternalServiceError::ClusterMemberProvisioning {
                service_id,
                action: action.verb(),
                container_name: busy.container_name.clone(),
                status: busy.status.clone(),
            });
        }
        let live_primary = match action {
            ClusterLifecycleAction::Stop => self
                .find_live_primary_member(service, &members)
                .await
                .ok()
                .flatten()
                .map(|member| member.container_name.clone()),
            ClusterLifecycleAction::Start => None,
        };

        let mut report = ClusterLifecycleReport::default();
        for member in cluster_lifecycle_order(&members, live_primary.as_deref(), action) {
            if action == ClusterLifecycleAction::Stop && !report.failures.is_empty() {
                report.not_attempted.push(member.container_name.clone());
                continue;
            }
            // Before every member, the first included: a holder that was
            // taken over, or cannot confirm it still holds the claim, acts
            // on no further member. One member's operation is bounded
            // (300 s at most), well under the stale window, so the claim
            // cannot be taken over between this check and the member's
            // status write.
            self.confirm_cluster_claim(claim, &report).await?;
            let result = match (action, recorded_member_status(member, action)) {
                // Stop records the member stopped before stopping its
                // container: a container stopped while its row still said
                // `running` would read as one that exited on its own, and
                // the health monitor would start it again.
                (ClusterLifecycleAction::Stop, Some(status)) => {
                    // Text only here, for the Stop's report.
                    self.stop_member_recorded_first(member, status)
                        .await
                        .map_err(|error| error.to_string())
                }
                (_, recorded) => match self.set_cluster_member_running(member, action).await {
                    Ok(()) => match recorded {
                        Some(status) => self
                            .record_cluster_member_status(member.id, status)
                            .await
                            .map_err(|e| {
                                format!(
                                    "its container is now {} but its row could not be updated: {}",
                                    action.member_status(),
                                    e
                                )
                            }),
                        None => Ok(()),
                    },
                    Err(reason) => Err(reason),
                },
            };
            match result {
                Ok(()) => {
                    info!(
                        service_id,
                        member = %member.container_name,
                        role = %member.role,
                        "Cluster member is now {}",
                        action.member_status()
                    );
                    report.done.push(member.container_name.clone());
                }
                Err(reason) => {
                    error!(
                        service_id,
                        member = %member.container_name,
                        "Failed to {} cluster member: {}",
                        action.verb(),
                        reason
                    );
                    report
                        .failures
                        .push(format!("'{}' ({})", member.container_name, reason));
                    report.failed_member_ids.push(member.id);
                }
            }
        }
        Ok(report)
    }

    /// Refresh `claim` before acting on another member. `Err` when the
    /// cluster no longer holds it ([`ExternalServiceError::ClusterClaimTakenOver`])
    /// or the refresh failed, so ownership is unknown
    /// ([`ExternalServiceError::ClusterClaimUnconfirmed`]); either names the
    /// members already acted on.
    async fn confirm_cluster_claim(
        &self,
        claim: &ClusterClaim,
        report: &ClusterLifecycleReport,
    ) -> Result<(), ExternalServiceError> {
        let ClusterClaim {
            service_id, action, ..
        } = *claim;
        let done = || report.progress();
        match self.refresh_cluster_claim(claim).await {
            Ok(true) => Ok(()),
            // Taken over after this action stalled past the stale window:
            // the new holder decides the remaining members.
            Ok(false) => {
                warn!(
                    service_id,
                    done = ?report.done,
                    "Another action took over the cluster during its {}; stopping before its \
                     next member",
                    action.verb()
                );
                Err(ExternalServiceError::ClusterClaimTakenOver {
                    service_id,
                    action: action.verb(),
                    done: done(),
                })
            }
            Err(e) => {
                warn!(
                    service_id,
                    done = ?report.done,
                    error = %e,
                    "Could not refresh the cluster's {} claim; stopping before its next member",
                    action.verb()
                );
                Err(ExternalServiceError::ClusterClaimUnconfirmed {
                    service_id,
                    action: action.verb(),
                    done: done(),
                    reason: e.to_string(),
                })
            }
        }
    }

    /// Record member `member_id` as `status`.
    async fn record_cluster_member_status(
        &self,
        member_id: i32,
        status: &str,
    ) -> Result<(), sea_orm::DbErr> {
        service_members::ActiveModel {
            id: Set(member_id),
            status: Set(status.to_string()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .update(self.db.as_ref())
        .await
        .map(|_| ())
    }

    /// Stop `member` for a cluster Stop: record it `status` first, then
    /// stop its container. If the container could not be stopped, its row
    /// goes back to what it was, so the member is not reported stopped
    /// while it runs; should that write fail too, it stays `stopped`, which
    /// nothing starts on its own, and the error says so.
    async fn stop_member_recorded_first(
        &self,
        member: &service_members::Model,
        status: &'static str,
    ) -> Result<(), MemberStopError> {
        self.record_cluster_member_status(member.id, status)
            .await
            .map_err(|source| MemberStopError::RecordBeforeStop {
                member_id: member.id,
                status,
                source,
            })?;
        let Err(reason) = self
            .set_cluster_member_running(member, ClusterLifecycleAction::Stop)
            .await
        else {
            return Ok(());
        };
        // The error may hide a stop that took effect (a reply lost after the
        // node stopped it): judge by what the container is doing now.
        let observed = self.observe_member_container(member).await;
        match after_failed_stop(&observed) {
            AfterFailedStop::Stopped => return Ok(()),
            AfterFailedStop::KeepStopped => {
                return Err(MemberStopError::Unconfirmed {
                    member_id: member.id,
                    reason,
                    observed: observed.describe(),
                })
            }
            AfterFailedStop::Restore => {}
        }
        match self
            .record_cluster_member_status(member.id, &member.status)
            .await
        {
            Ok(()) => Err(MemberStopError::Stop {
                member_id: member.id,
                reason,
            }),
            Err(source) => Err(MemberStopError::Restore {
                member_id: member.id,
                reason,
                status,
                previous: member.status.clone(),
                source,
            }),
        }
    }

    /// Stop or start one cluster member's container, locally or through
    /// its node's agent. A container already in the wanted state is
    /// success; so is, for a Stop, a missing container of a member whose
    /// provisioning failed or that was recorded `exited`, which has nothing
    /// to stop.
    pub(super) async fn set_cluster_member_running(
        &self,
        member: &service_members::Model,
        action: ClusterLifecycleAction,
    ) -> Result<(), String> {
        // A member that never got a container has a name that may be another
        // service's: there is nothing of it to stop, nor to start.
        if member.container_id.is_none() {
            match self.member_remains(member.into()).await {
                Ok(MemberRemains::NotTheMembers(reason)) => {
                    return match action {
                        ClusterLifecycleAction::Stop => Ok(()),
                        ClusterLifecycleAction::Start => Err(reason),
                    };
                }
                Ok(MemberRemains::ContainerAndVolume | MemberRemains::ContainerOnly(_)) => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        if let Some(node_id) = member.node_id {
            let client = self
                .get_remote_client(node_id)
                .await
                .map_err(|e| format!("cannot reach node {node_id}: {e}"))?;
            let observe = || async {
                client
                    .service_status(&member.container_name)
                    .await
                    .map_err(|e| format!("on node {node_id}: cannot read its state: {e}"))
            };
            // A Start of a running container is skipped. A Stop is always
            // sent, even to a container that already reads stopped: the
            // agent records it, and refuses a start issued before it that
            // arrives later (a member restart whose wait timed out here).
            if action == ClusterLifecycleAction::Start {
                if let Some(outcome) = remote_member_outcome(member, action, &observe().await?) {
                    return outcome;
                }
            }
            let result = match action {
                ClusterLifecycleAction::Stop => client.stop_service(&member.container_name).await,
                ClusterLifecycleAction::Start => client.start_service(&member.container_name).await,
            };
            return match result {
                Ok(()) => Ok(()),
                // The container may have reached the wanted state anyway
                // (it was stopped or started concurrently): judge by state.
                Err(e) => match remote_member_outcome(member, action, &observe().await?) {
                    Some(Ok(())) => Ok(()),
                    // What the container's state says is wrong (it does
                    // not exist), rather than the agent's error.
                    Some(Err(reason)) => Err(reason),
                    None => Err(format!("on node {node_id}: {e}")),
                },
            };
        }

        let docker = self.docker.get().ok_or_else(|| {
            "this process has no local Docker daemon to manage the member".to_string()
        })?;
        let result = match action {
            ClusterLifecycleAction::Stop => {
                docker
                    .stop_container(
                        &member.container_name,
                        None::<bollard::query_parameters::StopContainerOptions>,
                    )
                    .await
            }
            ClusterLifecycleAction::Start => {
                docker
                    .start_container(
                        &member.container_name,
                        None::<bollard::query_parameters::StartContainerOptions>,
                    )
                    .await
            }
        };
        match result {
            Ok(()) => Ok(()),
            // 304: already stopped / already running.
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 304, ..
            }) => Ok(()),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) if action == ClusterLifecycleAction::Stop
                && member_without_container_counts_as_stopped(member) =>
            {
                Ok(())
            }
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Err(format!(
                "its container '{}' does not exist on this host",
                member.container_name
            )),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Run the reconciler of `service_id` until it is stopped, restarting it
/// after a panic.
fn supervise_role_reconciler(
    deps: crate::externalsvc::postgres_role_reconciler::ReconcilerDeps,
    service_id: i32,
    service_name: String,
    shutdown: Arc<crate::externalsvc::postgres_role_reconciler::ReconcilerShutdown>,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    // Supervised loop: a panic inside `run` (e.g. unexpected enum
    // value from a future pg_auto_failover release that breaks
    // `query_monitor`) used to silently kill DNS sync for one
    // cluster forever. Now we re-spawn after a 30s backoff. Bounded
    // restart rate (max 6 panics per hour) so a deterministic crash
    // doesn't become an infinite restart loop hammering the
    // monitor.
    const RESTART_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);
    const RESTART_WINDOW: std::time::Duration = std::time::Duration::from_secs(3600);
    const MAX_RESTARTS_PER_WINDOW: usize = 6;

    async move {
        let mut crash_times: Vec<std::time::Instant> = Vec::new();
        loop {
            let task_deps = deps.clone();
            let task_name = service_name.clone();
            let task_shutdown = shutdown.clone();
            // Wrap the future in AssertUnwindSafe + catch_unwind so
            // a panic in the reconciler returns Err instead of
            // killing this supervisor task.
            use futures::future::FutureExt;
            let result =
                std::panic::AssertUnwindSafe(crate::externalsvc::postgres_role_reconciler::run(
                    task_deps,
                    service_id,
                    task_name,
                    task_shutdown,
                ))
                .catch_unwind()
                .await;

            match result {
                Ok(()) => {
                    // Clean exit (shutdown was notified). Don't restart.
                    debug!(service_id, "role reconciler exited cleanly");
                    return;
                }
                Err(panic) => {
                    let now = std::time::Instant::now();
                    crash_times.retain(|t| now.duration_since(*t) < RESTART_WINDOW);
                    crash_times.push(now);

                    let panic_msg = panic
                        .downcast_ref::<&'static str>()
                        .map(|s| s.to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "<non-string panic payload>".to_string());

                    if crash_times.len() > MAX_RESTARTS_PER_WINDOW {
                        error!(
                            service_id,
                            panic = %panic_msg,
                            crashes_in_last_hour = crash_times.len(),
                            "Role reconciler crashed too many times; giving up. \
                             DNS records for this cluster will go stale until \
                             the control plane is restarted."
                        );
                        return;
                    }

                    error!(
                        service_id,
                        panic = %panic_msg,
                        crashes_in_last_hour = crash_times.len(),
                        backoff_secs = RESTART_BACKOFF.as_secs(),
                        "Role reconciler panicked; restarting after backoff"
                    );
                }
            }

            // Backoff respects shutdown so a delete_service called
            // mid-backoff doesn't have to wait the full 30s. Also
            // re-checks `is_stopped()` after waking in case the signal
            // landed just before this select armed (same race the loop
            // in `run()` guards against — see `ReconcilerShutdown`).
            if shutdown.is_stopped() {
                debug!(
                    service_id,
                    "role reconciler shutdown during restart backoff"
                );
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(RESTART_BACKOFF) => {}
                _ = shutdown.wait() => {
                    debug!(service_id, "role reconciler shutdown during restart backoff");
                    return;
                }
            }
        }
    }
}

/// Stop serving `service_id`'s primary endpoint once its reconciler (the run
/// `shutdown` stops) has exited: the cluster is gone or no longer reconciled,
/// so no node should keep forwarding to its members. Not when a newer
/// reconciler already took the cluster over, whose endpoint this would
/// delete until its next tick.
async fn release_primary_endpoint(
    reconcilers: &tokio::sync::Mutex<
        HashMap<i32, Arc<crate::externalsvc::postgres_role_reconciler::ReconcilerShutdown>>,
    >,
    endpoints: &temps_network::primary_endpoint::PrimaryEndpointTable,
    service_id: i32,
    shutdown: &Arc<crate::externalsvc::postgres_role_reconciler::ReconcilerShutdown>,
) {
    // Held while removing, so a reconciler starting now registers after.
    let reconcilers = reconcilers.lock().await;
    let replaced = reconcilers
        .get(&service_id)
        .is_some_and(|current| !Arc::ptr_eq(current, shutdown));
    if replaced {
        debug!(
            service_id,
            "A newer role reconciler serves this cluster's primary endpoint"
        );
        return;
    }
    endpoints.remove(service_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::*;
    use chrono::Utc;
    #[cfg(feature = "docker-tests")]
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};
    use std::sync::Arc;

    /// A stopped reconciler stops its cluster's endpoint, unless a newer
    /// one already took the cluster over: deleting that one's endpoint
    /// would leave apps without it until its next tick.
    #[tokio::test]
    async fn a_stopped_reconciler_releases_the_endpoint_only_while_nothing_replaced_it() {
        use crate::externalsvc::postgres_role_reconciler::ReconcilerShutdown;
        use temps_network::primary_endpoint::{ClusterPrimary, PrimaryEndpointTable, Upstream};
        let served = |table: &PrimaryEndpointTable| {
            table.set(
                7,
                ClusterPrimary {
                    listen_port: 6040,
                    control_plane: None,
                    workers: Some(Upstream {
                        member: "db-node-1".into(),
                        host: "10.0.0.2".into(),
                        port: 5432,
                    }),
                },
            )
        };
        let table = PrimaryEndpointTable::new();
        let old = ReconcilerShutdown::new();
        let newer = ReconcilerShutdown::new();
        let reconcilers = tokio::sync::Mutex::new(HashMap::from([(7, newer.clone())]));

        served(&table);
        release_primary_endpoint(&reconcilers, &table, 7, &old).await;
        assert_eq!(table.workers().endpoints.len(), 1, "the newer one keeps it");

        release_primary_endpoint(&reconcilers, &table, 7, &newer).await;
        assert!(table.workers().endpoints.is_empty(), "its own run ended");

        served(&table);
        reconcilers.lock().await.clear();
        release_primary_endpoint(&reconcilers, &table, 7, &old).await;
        assert!(table.workers().endpoints.is_empty(), "nothing replaced it");
    }
    use temps_entities::{external_services, service_members};

    /// CodeRabbit on #2267: a member whose container stop failed had its
    /// row restored to running whatever the container was doing, so one
    /// that could not be read, or was mid-stop, read running. Only a
    /// container confirmed running (or missing, as before the Stop) is
    /// restored; a stopped one stays stopped, and an unconfirmed one keeps
    /// the stopped row and fails the Stop.
    #[test]
    fn a_failed_stop_restores_only_a_member_confirmed_running() {
        assert_eq!(
            after_failed_stop(&MemberContainerState::Running),
            AfterFailedStop::Restore
        );
        assert_eq!(
            after_failed_stop(&MemberContainerState::Missing),
            AfterFailedStop::Restore
        );
        assert_eq!(
            after_failed_stop(&MemberContainerState::NotRunning {
                detail: "exited (code 0)".to_string()
            }),
            AfterFailedStop::Stopped
        );
        assert_eq!(
            after_failed_stop(&MemberContainerState::Transitioning {
                state: "removing".to_string()
            }),
            AfterFailedStop::KeepStopped
        );
        assert_eq!(
            after_failed_stop(&MemberContainerState::Unknown {
                reason: "the node agent is unreachable".to_string()
            }),
            AfterFailedStop::KeepStopped
        );
    }

    /// A second Retry of a cluster gets no record while the first runs, so
    /// it cannot remove the first one's when it ends. Every clone of the
    /// manager sees the same record, and the cluster can be retried again
    /// once the first Retry's claim is dropped.
    #[test]
    fn only_the_retry_that_recorded_a_cluster_releases_it() {
        let manager = mock_service_manager(vec![]);
        let first = ClusterRetryClaim::try_new(&manager.cluster_work, 42)
            .expect("the first Retry is recorded");
        assert!(
            ClusterRetryClaim::try_new(&manager.clone().cluster_work, 42).is_err(),
            "a second Retry of the same cluster is refused"
        );
        assert!(
            manager.cluster_work.is_retrying(42),
            "the refused Retry left the first one's record in place"
        );
        let other = ClusterRetryClaim::try_new(&manager.cluster_work, 43)
            .expect("another cluster is independent");
        drop(first);
        assert!(!manager.cluster_work.is_retrying(42));
        assert!(manager.cluster_work.is_retrying(43));
        drop(other);
        assert!(ClusterRetryClaim::try_new(&manager.cluster_work, 42).is_ok());
    }

    /// A Retry gives a member's container name to a new one, and a removal
    /// deletes by that name: neither starts while the other runs on the same
    /// cluster, in either order. Other clusters, and other members of the same
    /// cluster, are not held up.
    #[test]
    fn a_retry_and_a_member_removal_exclude_each_other() {
        let manager = mock_service_manager(vec![]);
        let work = &manager.cluster_work;

        let member = RemovalOf::Member(8);
        let left = RemovalOf::LeftContainer(8);
        let removing = |what| ClusterWorkConflict::RemovalRunning {
            service_id: 42,
            what,
        };

        let removal = MemberRemovalClaim::try_new(work, 42, member).expect("nothing runs yet");
        assert_eq!(
            ClusterRetryClaim::try_new(work, 42).expect_err("a removal runs"),
            removing(member)
        );
        assert!(!work.is_retrying(42), "the refused Retry left no record");
        assert_eq!(
            MemberRemovalClaim::try_new(work, 42, member).expect_err("the same member"),
            removing(member)
        );
        drop(ClusterRetryClaim::try_new(work, 43).expect("another cluster"));

        // The clean-up of a leftover container counts the same.
        let clean_up = MemberRemovalClaim::try_new(work, 42, left).expect("beside a removal");
        drop(removal);
        assert_eq!(
            ClusterRetryClaim::try_new(work, 42).expect_err("the clean-up still runs"),
            removing(left)
        );
        drop(clean_up);

        let retry = ClusterRetryClaim::try_new(work, 42).expect("both ended");
        for what in [member, left] {
            assert_eq!(
                MemberRemovalClaim::try_new(work, 42, what).expect_err("a Retry runs"),
                ClusterWorkConflict::RetryRunning { service_id: 42 }
            );
        }
        drop(retry);
        MemberRemovalClaim::try_new(work, 42, member).expect("the Retry ended");
    }

    /// Regression for the `ExternalServiceManager::Clone` fix: background
    /// tasks (create_service's cluster-init task and its retry path) must
    /// `self.clone()` rather than `::new(...)` so a role reconciler they
    /// spawn registers its shutdown handle where `stop_role_reconciler` --
    /// called on the real, shared manager -- can actually find it.
    /// `::new(...)` would silently allocate a fresh, empty
    /// `reconciler_shutdowns` map, reintroducing the leak this PR fixed.
    #[tokio::test]
    async fn clone_shares_reconciler_shutdowns_with_original() {
        let manager = mock_service_manager(vec![]);
        let cloned = manager.clone();

        let shutdown = crate::externalsvc::postgres_role_reconciler::ReconcilerShutdown::new();
        manager
            .reconciler_shutdowns
            .lock()
            .await
            .insert(99, shutdown.clone());

        assert!(
            cloned.reconciler_shutdowns.lock().await.contains_key(&99),
            "Clone must share the same reconciler_shutdowns map as the \
             original, not construct a fresh empty one -- otherwise \
             stop_role_reconciler on the original can never see a handle \
             registered through the clone, and the reconciler leaks forever"
        );

        // And the sharing is bidirectional / live, not a one-shot copy at
        // clone time: something inserted through the clone must also be
        // visible on the original.
        cloned.reconciler_shutdowns.lock().await.insert(
            100,
            crate::externalsvc::postgres_role_reconciler::ReconcilerShutdown::new(),
        );
        assert!(manager.reconciler_shutdowns.lock().await.contains_key(&100));
    }

    /// A cluster Start does not wait for its data nodes' TLS pass: with a TLS
    /// change holding the service's lock, the Start still returns at once,
    /// and the pass runs once the lock is free. Only a Start that brought a
    /// member up starts one.
    #[tokio::test]
    async fn a_cluster_start_does_not_wait_for_its_tls_pass() {
        let mut cluster = encrypted_service_model(7, serde_json::json!({}));
        cluster.service_type = "postgres".to_string();
        cluster.topology = "cluster".to_string();
        cluster.status = "running".to_string();
        // The pass loads the cluster, then waits for the TLS lock.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![cluster]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db);
        let lock = manager.service_tls_locks.for_service(7).await;
        let held = lock.lock().await;

        let started = Ok(ClusterLifecycleReport {
            done: vec!["postgres-orders-1".to_string()],
            ..Default::default()
        });
        let pass = manager
            .spawn_server_tls_pass_after_start(7, ClusterLifecycleAction::Start, &started)
            .expect("a Start that brought a member up converges its TLS");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !pass.is_finished(),
            "the pass waits for the TLS change, in the background"
        );
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(10), pass)
            .await
            .expect("the pass runs once the lock is free")
            .expect("the pass did not panic");

        // No pass without a member brought up, or for a Stop.
        let nothing_started = Ok(ClusterLifecycleReport::default());
        assert!(manager
            .spawn_server_tls_pass_after_start(7, ClusterLifecycleAction::Start, &nothing_started)
            .is_none());
        let refused = Err(ExternalServiceError::ServiceNotFound { id: 7 });
        assert!(manager
            .spawn_server_tls_pass_after_start(7, ClusterLifecycleAction::Start, &refused)
            .is_none());
        assert!(manager
            .spawn_server_tls_pass_after_start(7, ClusterLifecycleAction::Stop, &started)
            .is_none());
    }

    /// Run a cluster Stop or Start against a mock database holding a
    /// cluster with `parent_status`, last changed `age` ago. With `members`
    /// the claim is expected to succeed and the members to be refused;
    /// without, the claim itself must be refused. Returns the error and the
    /// statements issued.
    async fn refused_cluster_lifecycle(
        action: &str,
        parent_status: &str,
        age: chrono::Duration,
        members: Option<Vec<service_members::Model>>,
    ) -> (ExternalServiceError, Vec<sea_orm::Statement>) {
        let mut cluster = encrypted_service_model(7, serde_json::json!({}));
        cluster.topology = "cluster".to_string();
        cluster.status = parent_status.to_string();
        cluster.updated_at = Utc::now() - age;
        let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres);
        if action == "start" {
            // `start_service` first checks for an active major upgrade.
            db = db.append_query_results([
                Vec::<temps_entities::postgres_major_upgrades::Model>::new(),
            ]);
        }
        // `get_service`, the duplicate-name check (no other service has this
        // name), then the claim's locked read.
        db = db
            .append_query_results([vec![cluster.clone()]])
            .append_query_results([Vec::<external_services::Model>::new()])
            .append_query_results([vec![cluster.clone()]]);
        if let Some(members) = members {
            // The claim's write, the members, then the release.
            let one_row = sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            };
            db = db
                .append_exec_results([one_row.clone()])
                .append_query_results([members])
                .append_exec_results([one_row]);
        }
        let db = Arc::new(db.into_connection());
        let manager = mock_service_manager_with_db(db.clone());
        let error = if action == "stop" {
            manager.stop_service(7).await.unwrap_err()
        } else {
            manager.start_service(7).await.unwrap_err()
        };
        drop(manager);
        let statements = Arc::try_unwrap(db)
            .expect("the manager holds no other database handle")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements().to_vec())
            .collect();
        (error, statements)
    }

    /// Regression for #1353: Stop/Start of a cluster never targets the
    /// standalone container name, and refuses with a 409-class error while a
    /// member is still being provisioned (`creating`, or `pending` before
    /// its provisioning started) instead of a Docker 404. The members are
    /// read only after the cluster is claimed, and the claim is released
    /// back to the cluster's previous status.
    #[tokio::test]
    async fn cluster_stop_and_start_refuse_while_a_member_is_provisioning() {
        for action in ["stop", "start"] {
            for busy_status in ["creating", "pending"] {
                let previous = if action == "stop" {
                    "running"
                } else {
                    "stopped"
                };
                let (error, statements) = refused_cluster_lifecycle(
                    action,
                    previous,
                    chrono::Duration::zero(),
                    Some(vec![
                        cluster_member(0, "monitor", "running"),
                        cluster_member(1, "primary", "running"),
                        cluster_member(2, "replica", busy_status),
                    ]),
                )
                .await;
                assert!(
                    matches!(
                        &error,
                        ExternalServiceError::ClusterMemberProvisioning {
                            service_id: 7,
                            container_name,
                            status,
                            ..
                        } if container_name == "postgres-ha-2" && status == busy_status
                    ),
                    "{action}/{busy_status}: {error:?}"
                );
                assert!(error.to_string().contains(action), "{error}");
                assert!(!error.to_string().contains("No such container"));

                let position = |needle: &str| {
                    statements
                        .iter()
                        .position(|s| s.sql.contains(needle))
                        .unwrap_or_else(|| panic!("{action}: no statement with {needle}"))
                };
                assert!(position("FOR UPDATE") < position("service_members"));
                let release = statements.last().expect("the claim must be released");
                assert!(release.sql.starts_with("UPDATE"), "{}", release.sql);
                let values = format!("{:?}", release.values);
                assert!(values.contains(&format!("\"{previous}\"")), "{values}");
                let claim = if action == "stop" {
                    "stopping"
                } else {
                    "starting"
                };
                assert!(values.contains(&format!("\"{claim}\"")), "{values}");
            }
        }
    }

    /// Greptile on #1366: a cluster still in its initial provisioning has
    /// no member rows yet; Stop must not report success and mark it stopped
    /// while the background job goes on to start it. A cluster whose
    /// provisioning failed is not started either (Retry provisions it), and
    /// one another Stop/Start holds is refused as busy. None of them is
    /// claimed or read further.
    #[tokio::test]
    async fn cluster_lifecycle_refuses_a_cluster_it_cannot_claim() {
        for (action, parent_status) in [
            ("stop", "creating"),
            ("start", "creating"),
            ("start", "failed"),
            ("stop", "starting"),
            ("start", "stopping"),
        ] {
            let (error, statements) = refused_cluster_lifecycle(
                action,
                parent_status,
                chrono::Duration::minutes(1),
                None,
            )
            .await;
            match parent_status {
                "stopping" | "starting" => assert!(
                    matches!(
                        &error,
                        ExternalServiceError::ClusterBusy { service_id: 7, .. }
                    ),
                    "{action}/{parent_status}: {error:?}"
                ),
                _ => assert!(
                    matches!(
                        &error,
                        ExternalServiceError::ClusterNotSettled { service_id: 7, status, .. }
                            if status == parent_status
                    ),
                    "{action}/{parent_status}: {error:?}"
                ),
            }
            assert!(error.to_string().contains(action), "{error}");
            assert!(statements.iter().any(|s| s.sql.contains("FOR UPDATE")));
            assert!(statements
                .iter()
                .all(|s| !s.sql.contains("service_members")));
            assert!(statements.iter().all(|s| !s.sql.starts_with("UPDATE")));
        }
    }

    /// Greptile on #1366: a Stop/Start claims the cluster in a short
    /// committed write, so no connection is held while containers change; a
    /// second action is refused as busy, Add Replica's locked status check
    /// refuses a claimed cluster, and releasing the claim records the
    /// result only while this action still holds it.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn cluster_claim_excludes_other_actions_until_released() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let service_id =
            insert_cluster_at_auth_version(&manager, "claim-test", None, &[("monitor", "running")])
                .await;

        let (before, stop) = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Stop, false)
            .await
            .unwrap();
        assert_eq!(before.status, "running");
        let claimed = manager.get_service(service_id).await.unwrap();
        assert_eq!(claimed.status, "stopping");
        assert_eq!(claimed.claim_token, Some(stop.token));
        assert!(claimed.claim_heartbeat_at.is_some());

        let busy = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Start, false)
            .await
            .unwrap_err();
        assert!(
            matches!(busy, ExternalServiceError::ClusterBusy { .. }),
            "{busy:?}"
        );

        // A release by an action that does not hold the claim changes nothing.
        let other = ClusterClaim {
            service_id,
            action: ClusterLifecycleAction::Stop,
            token: uuid::Uuid::new_v4(),
        };
        assert!(!manager
            .release_cluster_claim(&other, "stopped", None)
            .await
            .unwrap());
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "stopping"
        );

        assert!(manager
            .release_cluster_claim(&stop, "stopped", None)
            .await
            .unwrap());
        let released = manager.get_service(service_id).await.unwrap();
        assert_eq!(released.status, "stopped");
        assert_eq!(released.claim_token, None);
        assert_eq!(released.claim_heartbeat_at, None);

        // A claim whose process died is taken over once stale, judged by
        // its heartbeat, and the takeover writes a fresh token.
        let (_, start) = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Start, false)
            .await
            .unwrap();
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::ClaimHeartbeatAt,
                sea_orm::sea_query::Expr::value(Some(
                    Utc::now() - CLUSTER_CLAIM_STALE_AFTER - chrono::Duration::minutes(1),
                )),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(manager.db.as_ref())
            .await
            .unwrap();
        let (taken_over, stop) = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Stop, false)
            .await
            .unwrap();
        assert_eq!(taken_over.status, "starting");
        assert_ne!(stop.token, start.token);
    }

    /// CodeRabbit on #2267: a Start that stalled past the stale window was
    /// taken over, then refreshed and released the replacement's claim,
    /// because both filtered on the status alone. They filter on the
    /// claim's own token: the stalled Start's refresh reports the loss and
    /// its release leaves the new holder's claim in place.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_stalled_start_never_releases_the_claim_that_replaced_it() {
        let (manager, _test_db) = setup_test_manager_or_skip!();
        let service_id =
            insert_cluster_at_auth_version(&manager, "stalled", None, &[("monitor", "stopped")])
                .await;
        let (_, stalled) = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Start, false)
            .await
            .unwrap();
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::ClaimHeartbeatAt,
                sea_orm::sea_query::Expr::value(Some(
                    Utc::now() - CLUSTER_CLAIM_STALE_AFTER - chrono::Duration::minutes(1),
                )),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(manager.db.as_ref())
            .await
            .unwrap();
        // Recovery takes the abandoned Start over.
        let (_, recovery) = manager
            .claim_cluster(service_id, ClusterLifecycleAction::Start, true)
            .await
            .unwrap();

        assert!(!manager.refresh_cluster_claim(&stalled).await.unwrap());
        assert!(!manager
            .release_cluster_claim(&stalled, "running", None)
            .await
            .unwrap());
        let service = manager.get_service(service_id).await.unwrap();
        assert_eq!(service.status, "starting");
        assert_eq!(service.claim_token, Some(recovery.token));

        let before = manager.get_service(service_id).await.unwrap().updated_at;
        assert!(manager.refresh_cluster_claim(&recovery).await.unwrap());
        let refreshed = manager.get_service(service_id).await.unwrap();
        // A binary older than the heartbeat (after a rollback) ages the
        // claim by `updated_at`: the heartbeat moves it too.
        assert!(refreshed.updated_at > before);
        assert_eq!(Some(refreshed.updated_at), refreshed.claim_heartbeat_at);
        assert!(manager
            .release_cluster_claim(&recovery, "running", None)
            .await
            .unwrap());
        assert_eq!(
            manager.get_service(service_id).await.unwrap().status,
            "running"
        );
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_retry_cluster_not_found() {
        let (manager, _test_db) = setup_test_manager_or_skip!();

        let result = manager.retry_cluster(99999, &[]).await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ExternalServiceError::ServiceNotFound { id: 99999 }
        ));
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_retry_cluster_standalone_rejected() {
        let (manager, _test_db) = setup_test_manager_or_skip!();

        let service_id = insert_test_service(
            manager.db.as_ref(),
            "test-standalone-retry",
            "postgres",
            "standalone",
            "failed",
        )
        .await;

        let result = manager.retry_cluster(service_id, &[]).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, ExternalServiceError::ParameterValidationFailed { .. }),
            "Expected ParameterValidationFailed for standalone topology, got: {:?}",
            err
        );
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_retry_cluster_wrong_status() {
        let (manager, _test_db) = setup_test_manager_or_skip!();

        let service_id = insert_test_service(
            manager.db.as_ref(),
            "test-running-retry",
            "postgres",
            "cluster",
            "running",
        )
        .await;

        let result = manager.retry_cluster(service_id, &[]).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, ExternalServiceError::ParameterValidationFailed { .. }),
            "Expected ParameterValidationFailed for running status, got: {:?}",
            err
        );
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_retry_cluster_no_members() {
        let (manager, _test_db) = setup_test_manager_or_skip!();

        let service_id = insert_test_service(
            manager.db.as_ref(),
            "test-no-members-retry",
            "postgres",
            "cluster",
            "failed",
        )
        .await;

        // Empty member request + no preserved members in DB: the retry falls
        // back to the default layout instead of asking for a member list.
        // Claimed inside a transaction that is rolled back, so no cluster is
        // actually rebuilt.
        let lock = manager.db.begin().await.expect("begin transaction");
        let (leftover, members) = manager
            .claim_cluster_retry(&lock, service_id, &[])
            .await
            .expect("a failed cluster with no members retries with the default layout");
        lock.rollback().await.expect("rollback transaction");

        assert!(leftover.is_empty());
        let roles: Vec<_> = members
            .iter()
            .map(|m| (m.role.as_str(), m.node_id))
            .collect();
        assert_eq!(
            roles,
            vec![("monitor", None), ("primary", None), ("replica", None)]
        );
    }

    // ── add_cluster_member validation ──────────────────────────────────
}
