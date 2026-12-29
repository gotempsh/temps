// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing a member's data only once the failover monitor has dropped it.
//!
//! Dropping a member asks the monitor's worker to run a command, and that can
//! end in more ways than done or refused: no answer in time, a connection
//! lost before or after the command ran, a worker that restarted. Whatever
//! happened, a member the monitor may still list keeps its container and data
//! volume: the monitor can still promote it, and it may then be the only copy
//! of what was written since.
//!
//! [`DroppedFromMonitor`] is that rule as a type. Only this module makes one,
//! from the monitor's own answer that it dropped the member or does not list
//! it, and [`ExternalServiceManager::remove_member_container`] cannot be
//! called without it.
//!
//! A drop that failed is settled by [`confirm_failed_drop`]: the monitor is
//! read again, and a member it still lists as a standby has its container
//! *stopped*, not removed, before the drop is forced. If that fails too, the
//! stopped container and its data are still there.

use super::*;
use crate::remote_service_client::RemovedData;
use crate::services::manager::member_ownership::{MemberName, MemberRemains};
use crate::services::manager::member_watch::MemberContainerState;
use crate::services::manager::node_loss::LostNode;
use temps_core::retry::RetryConfig;

/// Giving a member its status back is tried again: a lost write would leave it
/// marked for a removal that was refused.
const RELEASE_RETRY: RetryConfig = RetryConfig {
    max_attempts: 3,
    base_delay: std::time::Duration::from_millis(200),
    max_delay: std::time::Duration::from_secs(1),
    backoff_factor: 2,
};

/// The monitor dropped the member, or does not list it under any of its
/// names. What deleting the member's data requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DroppedFromMonitor(());

#[cfg(test)]
impl DroppedFromMonitor {
    /// For a test of what follows the drop.
    pub(crate) const FOR_TESTS: Self = Self(());
}

/// Why a member is not known to be dropped from the monitor.
#[derive(Debug)]
pub(crate) struct DropFailure {
    pub error: ExternalServiceError,
    /// An attempt ended without the monitor's answer, so it may have dropped
    /// the member all the same. `false` when every attempt was refused
    /// before it ran, or found nothing by the name it was given.
    pub may_have_run: bool,
}

impl DropFailure {
    fn unanswered(error: ExternalServiceError) -> Self {
        Self {
            error,
            may_have_run: true,
        }
    }
}

impl std::fmt::Display for DropFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

/// Whether the output of a failed `pg_autoctl drop node --name <name>`
/// says the monitor lists no node by that name, so there is nothing left
/// to drop. pg_auto_failover 2.x logs "Failed to find the node to remove on
/// the monitor" and exits nonzero; older releases and the monitor's own
/// SQL errors name the node and say "not found" or "does not exist". Those
/// words about anything else (a missing `pg_autoctl`, database or role) say
/// nothing about the node, and the registration may still be listed.
pub(crate) fn drop_output_says_absent(node_name: &str, detail: &str) -> bool {
    let quoted = [format!("\"{node_name}\""), format!("'{node_name}'")];
    detail.contains("Failed to find the node to remove")
        || detail.lines().any(|line| {
            quoted.iter().any(|name| line.contains(name.as_str()))
                && (line.contains("not found") || line.contains("does not exist"))
        })
}

/// Why a removal that had marked its member ended before it was cleared.
#[derive(Debug)]
pub(crate) enum RemovalStopped {
    /// The monitor's worker refused the drop, and nothing was done before that:
    /// the member gets back the status it had.
    NothingChanged(ExternalServiceError),
    /// The member stays marked, so a retry can finish.
    StaysMarked(ExternalServiceError),
}

impl From<ExternalServiceError> for RemovalStopped {
    fn from(error: ExternalServiceError) -> Self {
        Self::StaysMarked(error)
    }
}

/// What one `pg_autoctl drop node --name <name>` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MonitorDropOutcome {
    /// The monitor listed the node and dropped it.
    Dropped,
    /// The monitor does not list a node by that name.
    Absent,
}

/// Drop a member registered under `container_name` or, on older clusters,
/// `legacy_name`, with `drop` running one attempt. The legacy name is tried
/// when the container name is absent or its drop failed. A failure is only
/// excused by the member being dropped under the other name: when the legacy
/// name is absent too, the container name's failure is returned, so a
/// registration that may still be listed is never reported as gone. A refusal
/// to run the drop at all, or a request the agent rejects, is returned over any
/// other failure, which [`DropFailure::may_have_run`] still tells, and nothing
/// more is asked: the answer would be the same.
pub(crate) async fn drop_under_either_name<'a, F, Fut>(
    container_name: &'a str,
    legacy_name: &'a str,
    mut drop: F,
) -> Result<DroppedFromMonitor, DropFailure>
where
    F: FnMut(&'a str) -> Fut,
    Fut: std::future::Future<Output = Result<MonitorDropOutcome, ExternalServiceError>>,
{
    let refused = |error, may_have_run| DropFailure {
        error,
        may_have_run,
    };
    let first = match drop(container_name).await {
        Ok(MonitorDropOutcome::Dropped) => return Ok(DroppedFromMonitor(())),
        // The worker refuses the drop, or rejects the request, under any name.
        Err(error) if error.answered_without_running() => return Err(refused(error, false)),
        first => first,
    };
    if let Err(error) = &first {
        debug!(
            container_name,
            legacy_name,
            error = %error,
            "drop_node by container name failed; trying the legacy node-N name"
        );
    }
    match (first, drop(legacy_name).await) {
        (_, Ok(MonitorDropOutcome::Dropped)) => Ok(DroppedFromMonitor(())),
        (first, Err(error)) if error.answered_without_running() => {
            Err(refused(error, first.is_err()))
        }
        // The container name's failure stands unless the legacy name dropped it.
        (Err(error), _) => Err(DropFailure::unanswered(error)),
        (Ok(_), Err(error)) => Err(DropFailure::unanswered(error)),
        // Listed under neither name: nothing is left to drop.
        (Ok(_), Ok(MonitorDropOutcome::Absent)) => Ok(DroppedFromMonitor(())),
    }
}

/// How the monitor lists a member, read after its drop failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MonitorListing {
    /// It answered, and lists the member under neither of its names.
    Absent,
    /// It lists the member as the writable primary.
    Primary,
    /// It lists the member, and not as the writable primary.
    Standby {
        /// The monitor vouches for it (its health check passes and it
        /// reported just now), so it runs, whatever its worker's agent says.
        serving: bool,
    },
    /// It did not answer: the reason.
    Unreadable(String),
}

/// Whether a drop that failed may be forced: a forced drop does not wait for
/// the member, so nothing may still serve under the registration it removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForcedDrop {
    /// It was forced already, or the monitor did not answer when the removal
    /// was admitted, so nothing confirmed the member is not the primary.
    Never,
    /// Once the member's container is stopped.
    OnceStopped,
    /// At once: its node is lost, so it can neither confirm nor be stopped.
    /// Not while the monitor vouches for it: then only the node's agent is
    /// silent, and the member still serves.
    NodeLost,
}

impl ForcedDrop {
    pub(crate) fn allowed(lost_node: &Option<LostNode>) -> Self {
        match lost_node {
            Some(_) => Self::NodeLost,
            None => Self::OnceStopped,
        }
    }
}

/// What settling a failed drop asks of the member and its monitor.
pub(crate) trait DropSteps {
    fn listing(&self) -> impl std::future::Future<Output = MonitorListing> + Send;
    /// Stop the member's container and leave it, with its data, in place.
    /// `Ok` when nothing runs any more, a missing container included.
    fn stop_container(
        &self,
    ) -> impl std::future::Future<Output = Result<(), MemberStepError>> + Send;
    fn drop_member(
        &self,
        mode: MonitorDrop,
    ) -> impl std::future::Future<Output = Result<DroppedFromMonitor, DropFailure>> + Send;
}

/// Settle a drop that ended in `failure`: whether the monitor is known to
/// have dropped the member after all. It is read again first. A member it no
/// longer lists was dropped, its answer lost. One it lists as a standby is
/// dropped with `--force` if `force` allows it, its container stopped before
/// so that nothing serves unregistered. In every other case the failure
/// stands, and nothing was deleted. So it does after a drop the monitor's
/// agent answered without running it, a wrong token for one: a forced one
/// would get the same answer, with the member stopped for nothing.
pub(crate) async fn confirm_failed_drop(
    steps: &impl DropSteps,
    force: ForcedDrop,
    failure: DropFailure,
) -> Result<DroppedFromMonitor, DropFailure> {
    let still = |why: String| DropFailure {
        error: ExternalServiceError::InternalError {
            reason: format!("{failure}; {why}"),
        },
        may_have_run: true,
    };
    let serving = match steps.listing().await {
        MonitorListing::Absent => return Ok(DroppedFromMonitor(())),
        MonitorListing::Unreadable(reason) => {
            return Err(still(format!("the monitor could not be read: {reason}")))
        }
        // Promoted since the removal was admitted: it holds the newest data.
        MonitorListing::Primary => {
            return Err(still(
                "the monitor now reports it as the primary: trigger a failover first".to_string(),
            ))
        }
        MonitorListing::Standby { serving } => serving,
    };
    if failure.error.answered_without_running() {
        return Err(failure);
    }
    match force {
        ForcedDrop::Never => return Err(failure),
        ForcedDrop::OnceStopped => {
            if let Err(reason) = steps.stop_container().await {
                return Err(still(format!(
                    "its container could not be stopped, so the drop was not forced: {reason}"
                )));
            }
        }
        ForcedDrop::NodeLost if serving => {
            return Err(still(
                "its node's agent is not reporting, but the monitor still sees the member \
                 serving, so the drop was not forced: bring the agent back, or stop the member \
                 on its host first"
                    .to_string(),
            ))
        }
        ForcedDrop::NodeLost => {}
    }
    steps.drop_member(MonitorDrop::Force).await
}

/// Settle a drop the monitor's worker refused, when an earlier attempt may
/// have run: a member the monitor no longer lists was dropped by it, and only
/// its container and data are left to delete. In every other case the refusal
/// stands, and nothing more is asked of the worker.
async fn settle_refused_drop(
    steps: &impl DropSteps,
    refusal: DropFailure,
) -> Result<DroppedFromMonitor, DropFailure> {
    match steps.listing().await {
        MonitorListing::Absent => Ok(DroppedFromMonitor(())),
        MonitorListing::Primary
        | MonitorListing::Standby { .. }
        | MonitorListing::Unreadable(_) => Err(refusal),
    }
}

/// What became of a member's container and data volume during its removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MemberContainer {
    /// Removed, or never there.
    Gone,
    /// The container is gone, and its volume, which may be another service's,
    /// was left.
    VolumeLeft(KeptVolume),
    /// On a lost node, which cannot be reached: they are removed when the
    /// node comes back.
    Orphaned,
    /// Still there, at least in part: the reason.
    Kept(String),
    /// No worker and no local Docker daemon: nothing to remove here.
    NoLocalDaemon,
}

/// Why a removal must stop and keep the member's row, `None` when it may
/// finish: the monitor is not known to have dropped the member, and
/// - its node is not lost, so the member may still run; or
/// - the monitor answered the removal's health read, so it still lists it; or
/// - this retries a removal that already stopped (`retried`: the row was
///   `removing`), which must not end untracked just because the monitor is
///   down now.
///
/// What is left is a first removal with the monitor unreadable from the
/// start, of a member on a lost node (any other is not admitted then, see
/// [`ExternalServiceManager::read_removal_quorum`]). It ends with the
/// container recorded and nothing deleted, so a dead node can be deleted.
pub(crate) fn removal_not_confirmed(
    dropped: &Result<DroppedFromMonitor, DropFailure>,
    container: &MemberContainer,
    monitor_readable: bool,
    retried: bool,
) -> Option<String> {
    let on_lost_node = matches!(container, MemberContainer::Orphaned);
    match dropped {
        Err(failure) if !on_lost_node || monitor_readable || retried => Some(failure.to_string()),
        _ => None,
    }
}

/// The ordinal a member's container name ends in.
pub(crate) fn ordinal_in_name(container_name: &str) -> Option<i32> {
    let (_, ordinal) = container_name.rsplit_once('-')?;
    ordinal.parse().ok().filter(|ordinal| *ordinal >= 0)
}

/// [`DropSteps`] of a member of `service`: its container `container_name` on
/// worker `node_id`, or on this host.
pub(crate) struct MemberDrop<'a> {
    manager: &'a ExternalServiceManager,
    service: &'a external_services::Model,
    node_id: Option<i32>,
    container_name: &'a str,
    container_id: Option<&'a str>,
    legacy_name: String,
    /// The record of a member whose row is gone. Nothing then keeps its name
    /// from a cluster restored meanwhile, so it is looked up again before
    /// every request made under it.
    orphan: Option<&'a orphaned_service_containers::Model>,
}

impl<'a> MemberDrop<'a> {
    pub(crate) fn of_member(
        manager: &'a ExternalServiceManager,
        service: &'a external_services::Model,
        member: &'a service_members::Model,
    ) -> Self {
        Self {
            manager,
            service,
            node_id: member.node_id,
            container_name: &member.container_name,
            container_id: MemberName::from(member).container_id,
            legacy_name: format!("node-{}", member.ordinal),
            orphan: None,
        }
    }

    /// A member of `service` whose row is gone and whose container was left
    /// on `orphan`'s node. The name ends in the member's ordinal, which no
    /// other member takes while the container is recorded.
    pub(crate) fn of_orphan(
        manager: &'a ExternalServiceManager,
        service: &'a external_services::Model,
        orphan: &'a orphaned_service_containers::Model,
    ) -> Self {
        let legacy_name = ordinal_in_name(&orphan.container_name).map_or_else(
            || orphan.container_name.clone(),
            |ordinal| format!("node-{ordinal}"),
        );
        Self {
            manager,
            service,
            node_id: Some(orphan.node_id),
            container_name: &orphan.container_name,
            container_id: None,
            legacy_name,
            orphan: Some(orphan),
        }
    }
}

impl DropSteps for MemberDrop<'_> {
    async fn listing(&self) -> MonitorListing {
        let health = self.manager.cluster_health(self.service).await;
        listing_in(
            &health,
            &[self.container_name.to_string(), self.legacy_name.clone()],
        )
    }

    async fn stop_container(&self) -> Result<(), MemberStepError> {
        self.manager.orphans_name_is_free(self.orphan).await?;
        if let Some(orphan) = self.orphan {
            self.manager.orphans_container_is_its_own(orphan).await?;
        } else {
            let name = MemberName {
                service_id: Some(self.service.id),
                node_id: self.node_id,
                container_name: self.container_name,
                container_id: self.container_id,
            };
            if let MemberRemains::NotTheMembers(_) = self.manager.member_remains(name).await? {
                return Ok(());
            }
        }
        let stop = async {
            if let Some(node_id) = self.node_id {
                self.manager
                    .get_remote_client(node_id)
                    .await?
                    .stop_service(self.container_name)
                    .await?;
                return Ok(());
            }
            let Some(docker) = self.manager.docker.get() else {
                return Err(MemberStepError::NoLocalDaemon {
                    container_name: self.container_name.to_string(),
                });
            };
            docker
                .stop_container(
                    self.container_name,
                    None::<bollard::query_parameters::StopContainerOptions>,
                )
                .await
                .map_err(|source| MemberStepError::Stop {
                    container_name: self.container_name.to_string(),
                    source,
                })
        };
        let stopped = within(
            MEMBER_CONTAINER_REMOVAL_TIMEOUT,
            "stopping the member's container",
            stop,
        )
        .await;
        let Err(reason) = stopped else { return Ok(()) };
        // Docker and the agent answer an error for a container that is
        // already stopped or gone, which is all that is asked for here.
        match self
            .manager
            .observe_container(self.node_id, self.container_name)
            .await
        {
            MemberContainerState::NotRunning { .. } | MemberContainerState::Missing => Ok(()),
            _ => Err(reason),
        }
    }

    async fn drop_member(&self, mode: MonitorDrop) -> Result<DroppedFromMonitor, DropFailure> {
        self.manager
            .drop_member_from_monitor_within(
                self.service.id,
                self.container_name,
                &self.legacy_name,
                mode,
                self.orphan,
            )
            .await
    }
}

/// How the monitor read `health` lists the member known by `names`.
pub(crate) fn listing_in(health: &ClusterHealthReport, names: &[String]) -> MonitorListing {
    if let Some(reason) = &health.monitor_error {
        return MonitorListing::Unreadable(reason.clone());
    }
    let mut rows = health
        .members
        .iter()
        .filter(|row| names.contains(&row.nodename))
        .peekable();
    if rows.peek().is_none() {
        MonitorListing::Absent
    } else if ExternalServiceManager::primary_member_from_health(health, names) {
        MonitorListing::Primary
    } else {
        MonitorListing::Standby {
            serving: rows.any(crate::services::cluster_state::monitor_row_is_fresh),
        }
    }
}

impl ExternalServiceManager {
    /// Drop a member from the monitor under its container name, or under
    /// the legacy `node-N` name older clusters registered it with (see
    /// [`drop_under_either_name`]), within a bound: a forced drop within
    /// [`MONITOR_DROP_TIMEOUT`], a graceful one within
    /// [`MEMBER_GRACEFUL_DROP_TIMEOUT`]. For the member of an `orphan`, only
    /// while no other member holds its name, checked before each drop.
    ///
    /// [`MONITOR_DROP_TIMEOUT`]: super::super::lost_members::MONITOR_DROP_TIMEOUT
    async fn drop_member_from_monitor_within(
        &self,
        service_id: i32,
        container_name: &str,
        legacy_name: &str,
        mode: MonitorDrop,
        orphan: Option<&orphaned_service_containers::Model>,
    ) -> Result<DroppedFromMonitor, DropFailure> {
        let limit = match mode {
            MonitorDrop::Force => super::super::lost_members::MONITOR_DROP_TIMEOUT,
            MonitorDrop::Graceful => MEMBER_GRACEFUL_DROP_TIMEOUT,
        };
        tokio::time::timeout(
            limit,
            drop_under_either_name(container_name, legacy_name, |name| {
                self.drop_node_from_monitor_reporting(service_id, name, mode, orphan)
            }),
        )
        .await
        .unwrap_or_else(|_| {
            Err(DropFailure::unanswered(
                ExternalServiceError::InternalError {
                    reason: format!(
                    "pg_autoctl drop node of member '{}' in cluster service {} timed out after {}s",
                    container_name,
                    service_id,
                    limit.as_secs()
                ),
                },
            ))
        })
    }

    /// The first monitor drop of an admitted removal. `Err` when the monitor's
    /// worker refused to run it at all: a forced one would be refused too, so
    /// the removal ends there. The member is given back the status it had
    /// when the refusal is all that happened. It stays `removing` when an
    /// earlier request already began removing it, or when an attempt before
    /// the refusal ended without an answer: the monitor may have dropped the
    /// member then, and it must not read as a healthy one. If the monitor
    /// answers that it did, the removal goes on (see [`settle_refused_drop`]).
    /// The inner result is the drop's own, which the removal carries on with.
    ///
    /// Giving the status back is left to the caller, on
    /// [`RemovalStopped::NothingChanged`]: this runs within the removal's limit,
    /// which must not cut that short.
    pub(crate) async fn drop_admitted_member(
        &self,
        service: &external_services::Model,
        member: &service_members::Model,
        mode: MonitorDrop,
        held: &HeldRemoval,
    ) -> Result<Result<DroppedFromMonitor, DropFailure>, RemovalStopped> {
        let dropped = self
            .drop_member_from_monitor_within(
                member.service_id,
                &member.container_name,
                &format!("node-{}", member.ordinal),
                mode,
                None,
            )
            .await;
        match dropped {
            Err(failure) if failure.error.refused_service_operation() => {
                let nothing_changed = !held.already_admitted && !failure.may_have_run;
                let failure = if nothing_changed {
                    failure
                } else {
                    let steps = MemberDrop::of_member(self, service, member);
                    match settle_refused_drop(&steps, failure).await {
                        Ok(dropped) => return Ok(Ok(dropped)),
                        Err(refusal) => refusal,
                    }
                };
                warn!(
                    service_id = member.service_id,
                    member_id = member.id,
                    nothing_changed,
                    error = %failure,
                    "The failover monitor's worker refused to drop the member; it is not removed"
                );
                Err(if nothing_changed {
                    RemovalStopped::NothingChanged(failure.error)
                } else {
                    RemovalStopped::StaysMarked(failure.error)
                })
            }
            dropped => Ok(dropped),
        }
    }

    /// Give a member held for a removal that was `refused` before anything
    /// changed its earlier status back. While it reads `removing` it is this
    /// removal's: no other of it runs meanwhile ([`MemberRemovalClaim`]).
    /// `updated_at` is no condition, since others may write it at any moment,
    /// a health check that clears an old drop record for one.
    /// A member left `removing` is removed later without anyone
    /// asking again (`finish_member_removals_on_recovered_nodes`), so when it is
    /// still marked, or that cannot be read, `Err` says that instead of the
    /// refusal.
    ///
    /// It goes by the member's id, so it may take longer than the removal had
    /// left, and must not be cut short by that.
    pub(super) async fn release_refused_removal(
        &self,
        member: &service_members::Model,
        held: &HeldRemoval,
        refused: &ExternalServiceError,
    ) -> Result<(), ExternalServiceError> {
        let released = RELEASE_RETRY
            .retry(|| {
                service_members::Entity::update_many()
                    .col_expr(
                        service_members::Column::Status,
                        Expr::value(held.status_before.as_str()),
                    )
                    .col_expr(service_members::Column::UpdatedAt, Expr::value(Utc::now()))
                    .filter(service_members::Column::Id.eq(member.id))
                    .filter(service_members::Column::Status.eq(MEMBER_REMOVING_STATUS))
                    .exec(self.db.as_ref())
            })
            .await;
        if matches!(&released, Ok(released) if released.rows_affected > 0) {
            return Ok(());
        }
        // The write may have gone through and only its answer been lost: the
        // try after it then finds nothing to change. The row says which.
        let stored = RELEASE_RETRY
            .retry(|| {
                service_members::Entity::find_by_id(member.id)
                    .select_only()
                    .column(service_members::Column::Status)
                    .into_tuple::<String>()
                    .one(self.db.as_ref())
            })
            .await;
        if let Ok(status) = &stored {
            if status.as_deref() != Some(MEMBER_REMOVING_STATUS) {
                debug!(
                    service_id = member.service_id,
                    member_id = member.id,
                    ?status,
                    "The refused member is not marked for removal any more"
                );
                return Ok(());
            }
        }
        let marked = match &stored {
            Ok(_) => "is still marked",
            Err(_) => "may still be marked",
        };
        let why = match released.and(stored) {
            Ok(_) => {
                warn!(
                    service_id = member.service_id,
                    member_id = member.id,
                    "A cluster member still reads as being removed after its removal was taken back"
                );
                "its row changed meanwhile"
            }
            Err(error) => {
                error!(
                    service_id = member.service_id,
                    member_id = member.id,
                    status = %held.status_before,
                    %error,
                    "Could not take back the removal of a cluster member; it may still be marked \
                     as being removed"
                );
                "the database did not confirm the change"
            }
        };
        Err(ExternalServiceError::ClusterMemberRemovalIncomplete {
            service_id: member.service_id,
            member_id: member.id,
            container_name: member.container_name.clone(),
            reason: format!(
                "{refused}. The removal could not be taken back either ({why}), so the member \
                 {marked} for removal: Temps can then finish it by itself, deleting the member's \
                 data, once its cluster's monitor can drop it"
            ),
        })
    }

    /// Leave a member's container where it is, on a lost node that cannot be
    /// reached: it is reported, and recorded with the row's delete, to be
    /// removed once the node is back.
    pub(crate) fn leave_container_on_lost_node(
        &self,
        member: &service_members::Model,
        lost: LostNode,
    ) -> (ClusterMemberRemoval, MemberContainer) {
        warn!(
            service_id = member.service_id,
            member_id = member.id,
            node_id = lost.node_id,
            node_name = %lost.node_name,
            container = %member.container_name,
            "Node is offline; removing the member without removing its container, recording \
             it as orphaned"
        );
        let removal = ClusterMemberRemoval {
            orphaned_container: Some(OrphanedServiceContainer {
                node_id: lost.node_id,
                node_name: lost.node_name,
                container_name: member.container_name.clone(),
                legacy_container_name: None,
            }),
            ..Default::default()
        };
        (removal, MemberContainer::Orphaned)
    }

    /// Stop and remove a member's container and its data volume, now that the
    /// monitor dropped it. The call to a worker is bounded by
    /// [`MEMBER_CONTAINER_REMOVAL_TIMEOUT`], so a worker that stopped
    /// answering without being marked lost yet cannot hold the request.
    /// Asking again after a part of it failed removes what is left.
    pub(crate) async fn remove_member_container(
        &self,
        member: &service_members::Model,
        _dropped: &DroppedFromMonitor,
    ) -> MemberContainer {
        let service_id = member.service_id;
        let remains = match self.member_remains(member.into()).await {
            Ok(remains) => remains,
            Err(error) => return MemberContainer::Kept(error.to_string()),
        };
        let kept_volume = remains.kept_volume(member.into());
        if let Some(volume) = &kept_volume {
            warn!(service_id, member_id = member.id, %volume, "Keeping a volume");
        }
        let without_volume = kept_volume.map_or(MemberContainer::Gone, MemberContainer::VolumeLeft);
        if matches!(remains, MemberRemains::NotTheMembers(_)) {
            return without_volume;
        }
        if let Some(node_id) = member.node_id {
            // Remote: dispatch to the worker's agent, within a bound.
            let removed = within(
                MEMBER_CONTAINER_REMOVAL_TIMEOUT,
                "removing the member's container on its worker",
                async {
                    Ok(self
                        .get_remote_client(node_id)
                        .await?
                        .remove_service_and_data(&member.container_name)
                        .await?)
                },
            )
            .await;
            return match removed {
                Ok(RemovedData::Gone) => MemberContainer::Gone,
                Ok(RemovedData::NotReported) => {
                    warn!(
                        service_id,
                        member_id = member.id,
                        node_id,
                        container = %member.container_name,
                        "Removed the cluster member's container, but this node's agent is too old \
                         to report whether a data volume was left; update the agent to have it \
                         reported"
                    );
                    MemberContainer::Gone
                }
                Err(reason) => {
                    warn!(
                        service_id,
                        member_id = member.id,
                        node_id,
                        container = %member.container_name,
                        error = %reason,
                        "Failed to remove remote cluster member container; keeping the member \
                         as being removed"
                    );
                    MemberContainer::Kept(format!(
                        "its container '{}' on node {} could not be removed: {}",
                        member.container_name, node_id, reason
                    ))
                }
            };
        }
        let Some(docker) = self.docker.get() else {
            // No local Docker daemon in this process (control-plane
            // profile) — there is nothing local to remove.
            debug!(
                service_id,
                member_id = member.id,
                container = %member.container_name,
                "No local Docker daemon in this process; skipping local container/volume cleanup"
            );
            return MemberContainer::NoLocalDaemon;
        };
        let removed = docker
            .remove_container(
                &member.container_name,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
        if !local_container_gone(&removed) {
            let reason = removed.err().map(|e| e.to_string()).unwrap_or_default();
            warn!(
                service_id,
                member_id = member.id,
                container = %member.container_name,
                error = %reason,
                "Failed to remove local cluster member container; keeping the member as \
                 being removed"
            );
            return MemberContainer::Kept(format!(
                "its container '{}' could not be removed: {}",
                member.container_name, reason
            ));
        }
        if without_volume != MemberContainer::Gone {
            return without_volume;
        }
        let volume_name = format!("{}_data", member.container_name);
        let removed = docker
            .remove_volume(
                &volume_name,
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await;
        // Already gone is the usual case on a retry. Anything else leaves the
        // old member's identity (`pg_autoctl.cfg`) on a volume a member
        // re-added under this name would mount, so the removal is not done.
        if local_container_gone(&removed) {
            return MemberContainer::Gone;
        }
        let reason = removed.err().map(|e| e.to_string()).unwrap_or_default();
        warn!(
            service_id,
            member_id = member.id,
            volume = %volume_name,
            error = %reason,
            "Failed to remove the member's data volume; keeping the member as being removed"
        );
        MemberContainer::Kept(format!(
            "its container is gone, but its data volume '{volume_name}' could not be removed: \
             {reason}"
        ))
    }
}

#[cfg(test)]
mod tests;
