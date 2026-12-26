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
use crate::services::manager::member_watch::MemberContainerState;
use crate::services::manager::node_loss::LostNode;

/// The monitor dropped the member, or does not list it under any of its
/// names. What deleting the member's data requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DroppedFromMonitor(());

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
/// to run the drop at all, under either name, is returned over any other
/// failure, which [`DropFailure::may_have_run`] still tells.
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
        // The worker refuses the drop under any name.
        Err(error) if error.refused_service_operation() => return Err(refused(error, false)),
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
        (first, Err(error)) if error.refused_service_operation() => {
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
    Standby,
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
    fn stop_container(&self) -> impl std::future::Future<Output = Result<(), String>> + Send;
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
/// stands, and nothing was deleted.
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
    match steps.listing().await {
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
        MonitorListing::Standby => {}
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
        MonitorListing::Primary | MonitorListing::Standby | MonitorListing::Unreadable(_) => {
            Err(refusal)
        }
    }
}

/// What became of a member's container and data volume during its removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MemberContainer {
    /// Removed, or never there.
    Gone,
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

/// [`DropSteps`] of a member of `service`: its container `container_name` on
/// worker `node_id`, or on this host.
pub(crate) struct MemberDrop<'a> {
    manager: &'a ExternalServiceManager,
    service: &'a external_services::Model,
    node_id: Option<i32>,
    container_name: &'a str,
    legacy_name: String,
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
            legacy_name: format!("node-{}", member.ordinal),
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
        let legacy_name = orphan
            .container_name
            .rsplit_once('-')
            .and_then(|(_, ordinal)| ordinal.parse::<u32>().ok())
            .map_or_else(
                || orphan.container_name.clone(),
                |ordinal| format!("node-{ordinal}"),
            );
        Self {
            manager,
            service,
            node_id: Some(orphan.node_id),
            container_name: &orphan.container_name,
            legacy_name,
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

    async fn stop_container(&self) -> Result<(), String> {
        let stop = async {
            if let Some(node_id) = self.node_id {
                return self
                    .manager
                    .get_remote_client(node_id)
                    .await
                    .map_err(|e| e.to_string())?
                    .stop_service(self.container_name)
                    .await
                    .map_err(|e| e.to_string());
            }
            let Some(docker) = self.manager.docker.get() else {
                return Err("this server has no local Docker daemon".to_string());
            };
            docker
                .stop_container(
                    self.container_name,
                    None::<bollard::query_parameters::StopContainerOptions>,
                )
                .await
                .map_err(|e| e.to_string())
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
            )
            .await
    }
}

/// How the monitor read `health` lists the member known by `names`.
pub(crate) fn listing_in(health: &ClusterHealthReport, names: &[String]) -> MonitorListing {
    if let Some(reason) = &health.monitor_error {
        return MonitorListing::Unreadable(reason.clone());
    }
    if !health
        .members
        .iter()
        .any(|row| names.contains(&row.nodename))
    {
        MonitorListing::Absent
    } else if ExternalServiceManager::primary_member_from_health(health, names) {
        MonitorListing::Primary
    } else {
        MonitorListing::Standby
    }
}

impl ExternalServiceManager {
    /// Drop a member from the monitor under its container name, or under
    /// the legacy `node-N` name older clusters registered it with (see
    /// [`drop_under_either_name`]), within a bound: a forced drop within
    /// [`MONITOR_DROP_TIMEOUT`], a graceful one within
    /// [`MEMBER_GRACEFUL_DROP_TIMEOUT`].
    ///
    /// [`MONITOR_DROP_TIMEOUT`]: super::super::lost_members::MONITOR_DROP_TIMEOUT
    async fn drop_member_from_monitor_within(
        &self,
        service_id: i32,
        container_name: &str,
        legacy_name: &str,
        mode: MonitorDrop,
    ) -> Result<DroppedFromMonitor, DropFailure> {
        let limit = match mode {
            MonitorDrop::Force => super::super::lost_members::MONITOR_DROP_TIMEOUT,
            MonitorDrop::Graceful => MEMBER_GRACEFUL_DROP_TIMEOUT,
        };
        tokio::time::timeout(
            limit,
            drop_under_either_name(container_name, legacy_name, |name| {
                self.drop_node_from_monitor_reporting(service_id, name, mode)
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
    pub(crate) async fn drop_admitted_member(
        &self,
        service: &external_services::Model,
        member: &service_members::Model,
        mode: MonitorDrop,
        held: &HeldRemoval,
    ) -> Result<Result<DroppedFromMonitor, DropFailure>, ExternalServiceError> {
        let dropped = self
            .drop_member_from_monitor_within(
                member.service_id,
                &member.container_name,
                &format!("node-{}", member.ordinal),
                mode,
            )
            .await;
        match dropped {
            Err(failure) if failure.error.refused_service_operation() => {
                let taken_back = !held.already_admitted && !failure.may_have_run;
                let failure = if taken_back {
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
                    taken_back,
                    error = %failure,
                    "The failover monitor's worker refused to drop the member; it is not removed"
                );
                if taken_back {
                    self.release_refused_removal(member, held).await;
                }
                Err(failure.error)
            }
            dropped => Ok(dropped),
        }
    }

    /// Give a member held for a removal that was refused before anything
    /// changed its earlier status back, unless another request has marked it
    /// for removal since: that one may have begun, so the member stays
    /// `removing`. Best effort: a member left `removing` is finished by
    /// removing it again.
    async fn release_refused_removal(&self, member: &service_members::Model, held: &HeldRemoval) {
        let released = service_members::Entity::update_many()
            .col_expr(
                service_members::Column::Status,
                Expr::value(held.status_before.as_str()),
            )
            .col_expr(service_members::Column::UpdatedAt, Expr::value(Utc::now()))
            .filter(service_members::Column::Id.eq(member.id))
            .filter(service_members::Column::Status.eq(MEMBER_REMOVING_STATUS))
            .filter(service_members::Column::UpdatedAt.eq(held.marked_at))
            .exec(self.db.as_ref())
            .await;
        match released {
            Ok(released) if released.rows_affected == 0 => warn!(
                service_id = member.service_id,
                member_id = member.id,
                "Left a cluster member as being removed: its row changed since this removal \
                 marked it"
            ),
            Ok(_) => {}
            Err(error) => error!(
                service_id = member.service_id,
                member_id = member.id,
                status = %held.status_before,
                %error,
                "Could not take back the removal of a cluster member; remove it again"
            ),
        }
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
        if let Some(node_id) = member.node_id {
            // Remote: dispatch to the worker's agent, within a bound.
            let removed = within(
                MEMBER_CONTAINER_REMOVAL_TIMEOUT,
                "removing the member's container on its worker",
                async {
                    self.get_remote_client(node_id)
                        .await
                        .map_err(|e| e.to_string())?
                        .remove_service(&member.container_name)
                        .await
                        .map_err(|e| e.to_string())
                },
            )
            .await;
            return match removed {
                Ok(()) => MemberContainer::Gone,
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
mod tests {
    //! Every way a member's removal can go, and what is left of its container,
    //! its data volume and its row.

    use super::*;
    use crate::services::manager::pending_removals::drop_orphan;
    use crate::services::test_support::*;
    use crate::services::test_worker::{TestWorker, DENIED, DONE, HANGS_UP, NO_ROUTE, OPERATION};
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::sync::Mutex;

    const MEMBER: &str = "/agent/services/cluster-member-3";
    const STOP: &str = "/agent/services/cluster-member-3/stop";
    const FAILED: (&str, &str) = (
        "500 Internal Server Error",
        r#"{"success":false,"data":null,"error":"no answer from the engine"}"#,
    );

    fn failed(reason: &str) -> ExternalServiceError {
        ExternalServiceError::InternalError {
            reason: reason.to_string(),
        }
    }

    fn refused() -> ExternalServiceError {
        ExternalServiceError::ServiceOperationUnsupported {
            node: "worker-3".to_string(),
            operation: "drop_cluster_node",
        }
    }

    /// A member and its monitor, answering as scripted and recording what they
    /// were asked.
    struct Scripted {
        listing: MonitorListing,
        stops: bool,
        /// What a graceful drop, then a forced one, answers.
        graceful: Option<fn() -> ExternalServiceError>,
        forced: Option<fn() -> ExternalServiceError>,
        asked: Mutex<Vec<&'static str>>,
    }

    impl Scripted {
        fn listed_as(listing: MonitorListing) -> Self {
            Self {
                listing,
                stops: true,
                graceful: None,
                forced: None,
                asked: Mutex::default(),
            }
        }

        fn asked(&self) -> Vec<&'static str> {
            std::mem::take(&mut self.asked.lock().unwrap())
        }
    }

    impl DropSteps for Scripted {
        async fn listing(&self) -> MonitorListing {
            self.asked.lock().unwrap().push("read the monitor");
            self.listing.clone()
        }

        async fn stop_container(&self) -> Result<(), String> {
            self.asked.lock().unwrap().push("stop");
            self.stops
                .then_some(())
                .ok_or_else(|| "worker did not answer".to_string())
        }

        async fn drop_member(&self, mode: MonitorDrop) -> Result<DroppedFromMonitor, DropFailure> {
            let (step, answer) = match mode {
                MonitorDrop::Graceful => ("drop", self.graceful),
                MonitorDrop::Force => ("force the drop", self.forced),
            };
            self.asked.lock().unwrap().push(step);
            match answer {
                Some(error) => Err(DropFailure::unanswered(error())),
                None => Ok(DroppedFromMonitor(())),
            }
        }
    }

    fn unanswered() -> DropFailure {
        DropFailure::unanswered(failed("pg_autoctl drop node timed out after 20s"))
    }

    /// A drop that ended without an answer (a timeout, a lost connection, a
    /// worker that restarted) is settled by what the monitor says next.
    #[tokio::test]
    async fn a_drop_without_an_answer_is_settled_by_the_monitor() {
        // It ran, and only its answer was lost: dropped.
        let steps = Scripted::listed_as(MonitorListing::Absent);
        assert!(
            confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
                .await
                .is_ok()
        );
        assert_eq!(steps.asked(), ["read the monitor"]);

        // Still a standby: stopped, with its data in place, then forced.
        let steps = Scripted::listed_as(MonitorListing::Standby);
        assert!(
            confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
                .await
                .is_ok()
        );
        assert_eq!(
            steps.asked(),
            ["read the monitor", "stop", "force the drop"]
        );

        // On a lost node there is nothing to stop.
        assert!(
            confirm_failed_drop(&steps, ForcedDrop::NodeLost, unanswered())
                .await
                .is_ok()
        );
        assert_eq!(steps.asked(), ["read the monitor", "force the drop"]);
    }

    /// A repeat the monitor's worker refuses still finishes a removal whose
    /// drop went through before; a member the monitor lists, or may list,
    /// stays, and nothing is stopped or forced.
    #[tokio::test]
    async fn a_refused_repeat_finishes_only_what_the_monitor_already_dropped() {
        let refusal = || DropFailure {
            error: refused(),
            may_have_run: false,
        };
        for (listing, dropped) in [
            (MonitorListing::Absent, true),
            (MonitorListing::Standby, false),
            (MonitorListing::Primary, false),
            (MonitorListing::Unreadable("timed out".to_string()), false),
        ] {
            let steps = Scripted::listed_as(listing.clone());
            let settled = settle_refused_drop(&steps, refusal()).await;
            assert_eq!(settled.is_ok(), dropped, "{listing:?}");
            if let Err(failure) = settled {
                assert!(failure.error.refused_service_operation(), "{listing:?}");
            }
            assert_eq!(steps.asked(), ["read the monitor"]);
        }
    }

    /// Everything that leaves the monitor's answer open is a failure, and none of
    /// it goes further than it may: a primary, and a member of a monitor that
    /// does not answer, are not even stopped.
    #[tokio::test]
    async fn a_member_the_monitor_may_still_list_is_not_dropped() {
        let steps = Scripted::listed_as(MonitorListing::Unreadable("connection refused".into()));
        let failure = confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
            .await
            .unwrap_err();
        assert!(failure.to_string().contains("connection refused"));
        assert!(failure.to_string().contains("timed out after 20s"));
        assert_eq!(steps.asked(), ["read the monitor"]);

        let steps = Scripted::listed_as(MonitorListing::Primary);
        let failure = confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
            .await
            .unwrap_err();
        assert!(failure.to_string().contains("trigger a failover first"));
        assert_eq!(steps.asked(), ["read the monitor"]);

        let steps = Scripted::listed_as(MonitorListing::Standby);
        assert!(confirm_failed_drop(&steps, ForcedDrop::Never, unanswered())
            .await
            .is_err());
        assert_eq!(steps.asked(), ["read the monitor"]);

        // Its container may still run: the registration stays.
        let steps = Scripted {
            stops: false,
            ..Scripted::listed_as(MonitorListing::Standby)
        };
        let failure = confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
            .await
            .unwrap_err();
        assert!(failure.to_string().contains("worker did not answer"));
        assert_eq!(steps.asked(), ["read the monitor", "stop"]);

        // The forced drop fails, or is refused by a policy changed meanwhile.
        for forced in [(|| failed("no answer")) as fn() -> _, refused] {
            let steps = Scripted {
                forced: Some(forced),
                ..Scripted::listed_as(MonitorListing::Standby)
            };
            assert!(
                confirm_failed_drop(&steps, ForcedDrop::OnceStopped, unanswered())
                    .await
                    .is_err()
            );
            assert_eq!(
                steps.asked(),
                ["read the monitor", "stop", "force the drop"]
            );
        }
    }

    /// A container recorded on a lost node is back with its node, its member
    /// perhaps still registered. It goes only once the monitor does not list it.
    #[tokio::test]
    async fn a_recorded_container_waits_for_the_monitor_too() {
        let steps = Scripted::listed_as(MonitorListing::Absent);
        assert_eq!(drop_orphan(&steps).await, Ok(()));
        assert_eq!(steps.asked(), ["read the monitor"]);

        for listing in [
            MonitorListing::Unreadable("connection refused".into()),
            MonitorListing::Primary,
        ] {
            let steps = Scripted::listed_as(listing);
            assert!(drop_orphan(&steps).await.is_err());
            assert_eq!(steps.asked(), ["read the monitor"]);
        }

        let steps = Scripted::listed_as(MonitorListing::Standby);
        assert_eq!(drop_orphan(&steps).await, Ok(()));
        assert_eq!(steps.asked(), ["read the monitor", "drop"]);

        let steps = Scripted {
            graceful: Some(|| failed("timed out")),
            forced: Some(|| failed("timed out")),
            ..Scripted::listed_as(MonitorListing::Standby)
        };
        assert!(drop_orphan(&steps).await.is_err());
        assert_eq!(
            steps.asked(),
            [
                "read the monitor",
                "drop",
                "read the monitor",
                "stop",
                "force the drop"
            ]
        );
    }

    #[test]
    fn a_member_is_listed_under_either_of_its_names() {
        let names = ["cluster-member-3".to_string(), "node-3".to_string()];
        let listing = |rows, error: Option<&str>| {
            listing_in(
                &ClusterHealthReport {
                    configured_standbys: 1,
                    checked_at: Utc::now(),
                    monitor_response_ms: 5,
                    monitor_error: error.map(str::to_string),
                    members: rows,
                    down_members: Vec::new(),
                    data_members: Vec::new(),
                    primary_app_access: None,
                    primary_refusal: None,
                },
                &names,
            )
        };
        let primary = cluster_member_health("cluster-member-1", "primary");
        for name in &names {
            assert_eq!(
                listing(
                    vec![primary.clone(), cluster_member_health(name, "secondary")],
                    None
                ),
                MonitorListing::Standby
            );
            assert_eq!(
                listing(vec![cluster_member_health(name, "wait_primary")], None),
                MonitorListing::Primary
            );
        }
        assert_eq!(listing(vec![primary], None), MonitorListing::Absent);
        assert_eq!(
            listing(Vec::new(), Some("timed out")),
            MonitorListing::Unreadable("timed out".to_string())
        );
    }

    /// Only words about the node itself say it is not listed. A monitor
    /// container without `pg_autoctl`, or whose database is missing, says "not
    /// found" and "does not exist" too, with the member still registered.
    #[test]
    fn only_a_missing_node_reads_as_absent() {
        let node = "postgres-orders-2";
        for absent in [
            "15:02:11 812 ERROR Failed to find the node to remove on the monitor",
            "ERROR: node \"postgres-orders-2\" not found in formation \"default\"",
            "ERROR: node 'postgres-orders-2' does not exist",
        ] {
            assert!(drop_output_says_absent(node, absent), "{absent}");
        }
        for failure in [
            "exec: \"pg_autoctl\": executable file not found in $PATH",
            "sh: 1: exec: pg_autoctl: not found",
            "FATAL: database \"pg_auto_failover\" does not exist",
            "dropping \"postgres-orders-2\"\nFATAL: role \"autoctl_node\" does not exist",
            "Failed to connect to \"postgres://autoctl_node@monitor:5432/pg_auto_failover\"",
            "pg_autoctl drop node timed out",
        ] {
            assert!(!drop_output_says_absent(node, failure), "{failure}");
        }
    }

    /// CodeRabbit on #2306: while a monitor that answered still lists the member,
    /// the removal keeps its row for a retry. A member whose data is within reach
    /// is kept whether the monitor answered or not. Only a first removal of a
    /// member out of reach, with the monitor down from the start, may end without
    /// its answer: nothing is deleted then.
    #[test]
    fn a_removal_keeps_the_member_until_its_drop_is_confirmed() {
        let not_dropped = || Err(unanswered());
        let kept = MemberContainer::Kept("still there".to_string());
        let (orphaned, no_daemon) = (MemberContainer::Orphaned, MemberContainer::NoLocalDaemon);
        for (container, readable, retried) in [
            (&kept, true, false),
            (&kept, false, false),
            (&kept, false, true),
            (&orphaned, true, false),
            (&orphaned, false, true),
            (&no_daemon, true, false),
            (&no_daemon, false, false),
            (&no_daemon, false, true),
        ] {
            assert!(
                removal_not_confirmed(&not_dropped(), container, readable, retried)
                    .is_some_and(|reason| reason.contains("timed out")),
                "{container:?} {readable} {retried}"
            );
        }
        assert_eq!(
            removal_not_confirmed(&not_dropped(), &orphaned, false, false),
            None
        );
        let dropped = Ok(DroppedFromMonitor(()));
        assert_eq!(removal_not_confirmed(&dropped, &kept, true, true), None);
    }

    /// The worker that runs both the monitor and member 8 of cluster 7.
    struct Cluster {
        worker: TestWorker,
        service: external_services::Model,
        monitor: service_members::Model,
        member: service_members::Model,
    }

    /// What one admitted removal did.
    #[derive(Debug)]
    struct Ran {
        result: Result<ClusterMemberRemoval, ExternalServiceError>,
        asked: Vec<String>,
        row_deleted: bool,
        status_given_back: bool,
    }

    impl Cluster {
        async fn on_a_worker_answering(
            answer: impl Fn(&str) -> (&'static str, &'static str) + Send + 'static,
        ) -> Self {
            let mut service = encrypted_service_model(7, serde_json::json!({}));
            service.topology = "cluster".to_string();
            let mut monitor = service_member_model(1, 0, "monitor");
            monitor.node_id = Some(3);
            let mut member = service_member_model(8, 3, "replica");
            member.node_id = Some(3);
            Self {
                worker: TestWorker::answering(answer).await,
                service,
                monitor,
                member,
            }
        }

        /// The worker's address and the authority that signed its certificate.
        fn client_reads(&self, mock: MockDatabase) -> MockDatabase {
            mock.append_query_results([vec![self.worker.node.clone()]])
                .append_query_results([vec![self.worker.settings.clone()]])
        }

        /// Carry out the removal of member 8, whose drop asks the worker `drops`
        /// times. The monitor itself cannot be read here (no server is running),
        /// so nothing but a drop's own answer can confirm it.
        async fn remove(&self, drops: usize, already_admitted: bool, readable: bool) -> Ran {
            let node = || vec![self.worker.node.clone()];
            let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
            for _ in 0..drops {
                mock = mock
                    .append_query_results([vec![self.monitor.clone(), self.member.clone()]])
                    // Whether the monitor's node is lost.
                    .append_query_results([node()]);
                mock = self.client_reads(mock);
            }
            // Whether the member's own node is lost.
            mock = self.client_reads(mock.append_query_results([node()]));
            let done = MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            };
            let db = Arc::new(
                mock.append_exec_results([done.clone(), done.clone(), done])
                    .into_connection(),
            );
            let manager = mock_service_manager_with_db(db.clone());
            let held = HeldRemoval {
                standing: None,
                monitor_readable: Some(readable),
                already_admitted,
                status_before: "running".to_string(),
                marked_at: "2026-01-02T03:04:05.678901Z".parse().unwrap(),
            };
            let result = manager
                .carry_out_removal(&self.service, &self.member, &held, false, readable)
                .await;
            drop(manager);
            let statements: Vec<String> = Arc::try_unwrap(db)
                .expect("database released")
                .into_transaction_log()
                .iter()
                .flat_map(|transaction| transaction.statements())
                .map(|statement| statement.sql.clone())
                .collect();
            let did = |verb: &str| {
                statements
                    .iter()
                    .any(|sql| sql.starts_with(&format!("{verb} \"service_members\"")))
            };
            Ran {
                result,
                asked: self.worker.asked(),
                row_deleted: did("DELETE FROM"),
                status_given_back: did("UPDATE"),
            }
        }
    }

    /// Dropped: the container and its data go next, then the row.
    #[tokio::test]
    async fn a_dropped_member_is_deleted() {
        let cluster = Cluster::on_a_worker_answering(|_| DONE).await;
        let ran = cluster.remove(1, false, true).await;
        assert!(ran.result.is_ok(), "{ran:?}");
        assert_eq!(ran.asked, [OPERATION, MEMBER]);
        assert!(ran.row_deleted);
    }

    /// The connection is lost, the command fails, or the worker restarts and
    /// answers nothing: the monitor may still list the member. Neither its
    /// container nor its data is touched and it stays `removing`, whether this is
    /// the first try or the background retry, and whether the monitor answered
    /// when the removal was admitted.
    #[tokio::test]
    async fn a_member_whose_drop_got_no_answer_keeps_its_data() {
        for answer in [HANGS_UP, FAILED] {
            for (retried, readable) in [(false, true), (false, false), (true, true), (true, false)]
            {
                let cluster = Cluster::on_a_worker_answering(move |_| answer).await;
                let ran = cluster.remove(2, retried, readable).await;
                assert!(
                    matches!(
                        &ran.result,
                        Err(ExternalServiceError::ClusterMemberRemovalIncomplete { reason, .. })
                            if reason.contains("its data was not deleted")
                    ),
                    "{ran:?}"
                );
                assert_eq!(ran.asked, [OPERATION, OPERATION], "asked for nothing else");
                assert!(!ran.row_deleted && !ran.status_given_back, "{ran:?}");
            }
        }
    }

    /// A drop that never answers is given up at its bound, the same way.
    #[tokio::test(start_paused = true)]
    async fn a_member_whose_drop_never_answers_keeps_its_data() {
        let never = |_| std::future::pending::<Result<MonitorDropOutcome, ExternalServiceError>>();
        assert!(tokio::time::timeout(
            MEMBER_GRACEFUL_DROP_TIMEOUT,
            drop_under_either_name("cluster-member-3", "node-3", never),
        )
        .await
        .is_err());

        // Its worker is gone altogether: nothing listens at its address.
        let mut cluster = Cluster::on_a_worker_answering(|_| DONE).await;
        cluster.worker.node.address = "https://127.0.0.1:1".to_string();
        let ran = cluster.remove(2, false, true).await;
        assert!(
            matches!(
                &ran.result,
                Err(ExternalServiceError::ClusterMemberRemovalIncomplete { .. })
            ),
            "{ran:?}"
        );
        assert!(!ran.row_deleted && ran.asked.is_empty(), "{ran:?}");
    }

    /// Refused outright: nothing changed, so the member is given its status back,
    /// unless an earlier request had begun removing it.
    #[tokio::test]
    async fn a_refused_removal_deletes_nothing() {
        for answer in [NO_ROUTE, DENIED] {
            for retried in [false, true] {
                let cluster = Cluster::on_a_worker_answering(move |_| answer).await;
                let ran = cluster.remove(1, retried, true).await;
                assert!(ran
                    .result
                    .as_ref()
                    .is_err_and(ExternalServiceError::refused_service_operation));
                assert_eq!(ran.asked, [OPERATION]);
                assert!(!ran.row_deleted);
                assert_eq!(ran.status_given_back, !retried);
            }
        }
    }

    /// The first name's drop is lost, then the older name's is refused. The
    /// monitor may have run the first one, so the member is not given back as a
    /// healthy one: it stays `removing`, its data in place.
    #[tokio::test]
    async fn a_refusal_after_a_lost_answer_keeps_the_member_removing() {
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let cluster = Cluster::on_a_worker_answering(move |_| {
            match asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => HANGS_UP,
                _ => DENIED,
            }
        })
        .await;
        let ran = cluster.remove(2, false, true).await;
        assert!(ran
            .result
            .as_ref()
            .is_err_and(ExternalServiceError::refused_service_operation));
        assert_eq!(ran.asked, [OPERATION, OPERATION]);
        assert!(!ran.row_deleted && !ran.status_given_back, "{ran:?}");
    }

    /// The monitor dropped the member and the worker then failed halfway through
    /// deleting it: the row stays, and the retry finds the member already dropped
    /// and deletes what is left.
    #[tokio::test]
    async fn a_failure_while_deleting_is_finished_by_the_retry() {
        for answer in [HANGS_UP, FAILED] {
            let cluster =
                Cluster::on_a_worker_answering(
                    move |path| if path == OPERATION { DONE } else { answer },
                )
                .await;
            let ran = cluster.remove(1, false, true).await;
            assert!(
                matches!(
                    &ran.result,
                    Err(ExternalServiceError::ClusterMemberRemovalIncomplete { reason, .. })
                        if reason.contains("could not be removed")
                ),
                "{ran:?}"
            );
            assert_eq!(ran.asked, [OPERATION, MEMBER]);
            assert!(!ran.row_deleted && !ran.status_given_back, "{ran:?}");
        }

        const ABSENT: (&str, &str) = (
            "200 OK",
            r#"{"success":true,"data":{"exit_code":1,"stdout":"","stderr":"Failed to find the node to remove on the monitor"},"error":null}"#,
        );
        let cluster = Cluster::on_a_worker_answering(|path| match path {
            OPERATION => ABSENT,
            _ => DONE,
        })
        .await;
        let ran = cluster.remove(2, true, true).await;
        assert!(ran.result.is_ok(), "{ran:?}");
        assert_eq!(ran.asked, [OPERATION, OPERATION, MEMBER]);
        assert!(ran.row_deleted);
    }

    /// Stopping before a forced drop never removes anything. A container that is
    /// already gone counts as stopped; one that may still run does not.
    #[tokio::test]
    async fn a_member_is_stopped_without_removing_it() {
        const RUNNING: (&str, &str) = (
            "200 OK",
            r#"{"success":true,"data":{"container_name":"cluster-member-3","container_id":"c3","running":true,"health":null},"error":null}"#,
        );
        const MISSING: (&str, &str) = (
            "200 OK",
            r#"{"success":true,"data":{"container_name":"cluster-member-3","container_id":null,"running":false,"health":null},"error":null}"#,
        );
        const STOPPED: (&str, &str) = (
            "200 OK",
            r#"{"success":true,"data":"stopped","error":null}"#,
        );
        for (stop, status, stopped) in [
            (STOPPED, RUNNING, true),
            (FAILED, MISSING, true),
            (FAILED, RUNNING, false),
            (FAILED, FAILED, false),
            (HANGS_UP, HANGS_UP, false),
        ] {
            let cluster =
                Cluster::on_a_worker_answering(
                    move |path| {
                        if path.starts_with(STOP) {
                            stop
                        } else {
                            status
                        }
                    },
                )
                .await;
            let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
            for _ in 0..2 {
                mock = cluster.client_reads(mock);
            }
            let manager = mock_service_manager_with_db(Arc::new(mock.into_connection()));
            let steps = MemberDrop::of_member(&manager, &cluster.service, &cluster.member);
            assert_eq!(steps.stop_container().await.is_ok(), stopped);
            let asked = cluster.worker.asked();
            assert!(asked[0].starts_with(STOP), "{asked:?}");
            assert!(asked[1..]
                .iter()
                .all(|path| path == &format!("{MEMBER}/status")));
        }
    }

    /// A second removal of a member while the first still runs is turned away
    /// before it does anything.
    #[tokio::test]
    async fn overlapping_removals_of_a_member_never_both_act() {
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.topology = "cluster".to_string();
        let member = service_member_model(8, 3, "replica");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![service.clone()]])
                .append_query_results([vec![member]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let first = manager.member_removal_locks.for_service(8).await;
        let _running = first.lock().await;
        let error = manager.remove_cluster_member(7, 8).await.unwrap_err();
        assert!(
            matches!(
                &error,
                ExternalServiceError::ClusterMemberRemovalIncomplete { member_id: 8, reason, .. }
                    if reason == "another request is already removing it"
            ),
            "{error:?}"
        );
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        assert_eq!(log.len(), 2, "only the service and member lookups ran");
    }

    /// A removal that read the member before another one finished it stops at the
    /// hold: the container name may already belong to a new member.
    #[tokio::test]
    async fn a_removal_of_a_member_already_gone_stops_at_the_hold() {
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.topology = "cluster".to_string();
        let member = service_member_model(8, 3, "replica");
        let replacement = service_member_model(9, 3, "replica");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![service]])
                .append_query_results([vec![replacement]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db);
        let quorum = RemovalQuorum {
            lost_replacement: None,
            member_out_of_quorum: true,
            not_protecting: HashSet::new(),
            protecting: None,
            vouched: HashSet::new(),
        };
        let error = manager
            .hold_member_for_removal(7, &member, &quorum)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                ExternalServiceError::ClusterMemberNotFound {
                    service_id: 7,
                    member_id: 8
                }
            ),
            "{error:?}"
        );
    }

    /// With the monitor down nothing tells the primary from a standby: every data
    /// member is stored as `replica`. A member whose node is reachable is refused,
    /// first try or retry, before it is marked and before its worker, which would
    /// still run the drop, is asked for anything.
    #[tokio::test]
    async fn a_reachable_member_is_not_removed_while_the_monitor_is_down() {
        let health = |monitor_error: Option<&str>| ClusterHealthReport {
            configured_standbys: 2,
            checked_at: Utc::now(),
            monitor_response_ms: 5,
            monitor_error: monitor_error.map(str::to_string),
            members: match monitor_error {
                None => vec![cluster_member_health("cluster-member-3", "primary")],
                Some(_) => Vec::new(),
            },
            down_members: Vec::new(),
            data_members: Vec::new(),
            primary_app_access: None,
            primary_refusal: None,
        };
        for status in ["running", MEMBER_REMOVING_STATUS] {
            let mut cluster = Cluster::on_a_worker_answering(|_| DONE).await;
            cluster.member.status = status.to_string();
            // The member is the real primary, which only an answer shows.
            let is_primary = |error| {
                super::super::super::lost_members::standing_of(
                    &cluster.member,
                    false,
                    &health(error),
                )
                .live_primary
            };
            assert_eq!(cluster.member.role, "replica");
            assert!(is_primary(None) && !is_primary(Some("connection refused")));

            // The worker's agent answers; nothing listens at the monitor's port.
            cluster.worker.node.private_address = "127.0.0.1".to_string();
            cluster.monitor.port = Some(1);
            let service = || [vec![cluster.service.clone()]];
            let members = || [vec![cluster.monitor.clone(), cluster.member.clone()]];
            let node = || [vec![cluster.worker.node.clone()]];
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(service())
                    .append_query_results([vec![cluster.member.clone()]])
                    // The request's own read: the monitor's member, node and
                    // credentials, then the members, their nodes and this one's.
                    .append_query_results(members())
                    .append_query_results(node())
                    .append_query_results(service())
                    .append_query_results(members())
                    .append_query_results(node())
                    .append_query_results(node())
                    // The read that decides, the same way.
                    .append_query_results(service())
                    .append_query_results(members())
                    .append_query_results(members())
                    .append_query_results(node())
                    .append_query_results(service())
                    .append_query_results(node())
                    .append_query_results(node())
                    .into_connection(),
            );
            let manager = mock_service_manager_with_db(db.clone());
            let error = manager.remove_cluster_member(7, 8).await.unwrap_err();
            assert!(
                matches!(
                    &error,
                    ExternalServiceError::ClusterMemberRemovalNeedsMonitor {
                        service_id: 7,
                        member_id: 8,
                        container_name,
                        reason,
                    } if container_name == "cluster-member-3" && reason.contains("127.0.0.1:1")
                ),
                "{status}: {error:?}"
            );
            assert!(cluster.worker.asked().is_empty(), "the drop was not sent");
            drop(manager);
            let log = Arc::try_unwrap(db)
                .expect("database released")
                .into_transaction_log();
            assert!(
                log.iter()
                    .flat_map(|transaction| transaction.statements())
                    .all(|statement| statement.sql.starts_with("SELECT")),
                "nothing was changed: {log:?}"
            );
        }
    }
}
