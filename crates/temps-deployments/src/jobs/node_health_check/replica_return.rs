// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Restoring the replicas a failover took out of routing, once their node
//! sends heartbeats again, by reconciling instead of rebuilding.

use std::collections::HashSet;
use std::sync::Arc;

use temps_monitoring::alarm_service::{
    AlarmError, AlarmService, AlarmType, FailedNodeAlarmPage, FailedNodeAlarmScope,
};

use super::{
    group_by_deployment, FailedOverReplica, NodeError, NodeService, MAX_REPLICA_RESTORES_PER_TICK,
    REPLICA_RESTORE_RETRY_SECS,
};

/// Open capacity alarms read at once. A pass reads every page, so memory
/// stays bounded by one page however many alarms are open.
const CAPACITY_ALARMS_PER_PAGE: u64 = 100;
use crate::services::{CapacityRestore, DeploymentError, ReturnedReplica};
use crate::DeploymentService;

/// What one restore pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReplicaReturnSummary {
    /// Replicas whose container still ran the deployment: back in routing.
    pub reinstated: usize,
    /// Replicas whose container was gone or changed, removed from the node.
    pub dropped: usize,
    /// Deployments a recovery redeploy was queued for, to replace dropped
    /// replicas: from their image, or a rebuild when they have none.
    pub redeployed: usize,
}

/// What a restore pass reads and changes, so the pass can be tested without
/// a database or a node.
#[async_trait::async_trait]
pub(super) trait ReturnTargets: Send + Sync {
    async fn failed_over_replicas(
        &self,
        retry_queued_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<FailedOverReplica>, NodeError>;
    async fn bring_back(
        &self,
        container_row_id: i32,
        project_id: i32,
    ) -> Result<ReturnedReplica, DeploymentError>;
    async fn reload_routes(
        &self,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<(), DeploymentError>;
    async fn restore_capacity(
        &self,
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<CapacityRestore, DeploymentError>;
    async fn mark_recovery_queued(&self, container_row_ids: &[i32]) -> Result<u64, NodeError>;
    async fn settle(&self, container_row_ids: &[i32]) -> Result<u64, NodeError>;
    async fn defer(&self, container_row_ids: &[i32]) -> Result<u64, NodeError>;
    /// One page of the open alarms that an environment was left below its
    /// replica count by a node's failure, after the alarm `after`.
    async fn open_capacity_alarms(
        &self,
        after: Option<i32>,
    ) -> Result<FailedNodeAlarmPage, AlarmError>;
    /// Whether the alarm's failed node is back, none of its failed-over
    /// replicas of the deployment the environment serves is pending any
    /// more, and the failover took its replicas of the alarmed deployment out
    /// of routing (the alarm is raised first, so a heartbeat in between is
    /// not the gap closing).
    async fn gap_closed(&self, scope: FailedNodeAlarmScope) -> Result<bool, NodeError>;
    /// Close the alarm that the environment was left below its replica count
    /// when the node failed, now that its replicas are back.
    async fn close_capacity_alarm(&self, scope: FailedNodeAlarmScope) -> Result<usize, AlarmError>;
}

struct LiveReturnTargets<'a> {
    node_service: &'a NodeService,
    deployment_service: &'a DeploymentService,
    alarm_service: Option<&'a Arc<AlarmService>>,
}

#[async_trait::async_trait]
impl ReturnTargets for LiveReturnTargets<'_> {
    async fn failed_over_replicas(
        &self,
        retry_queued_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<FailedOverReplica>, NodeError> {
        self.node_service
            .failed_over_replicas_on_recovered_nodes(
                MAX_REPLICA_RESTORES_PER_TICK,
                retry_queued_before,
            )
            .await
    }

    async fn bring_back(
        &self,
        container_row_id: i32,
        project_id: i32,
    ) -> Result<ReturnedReplica, DeploymentError> {
        self.deployment_service
            .bring_back_failed_over_replica(container_row_id, project_id)
            .await
    }

    async fn reload_routes(
        &self,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<(), DeploymentError> {
        self.deployment_service
            .reload_routes_for(environment_id, deployment_id)
            .await
    }

    async fn restore_capacity(
        &self,
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<CapacityRestore, DeploymentError> {
        self.deployment_service
            .restore_failover_capacity(project_id, environment_id, deployment_id)
            .await
    }

    async fn mark_recovery_queued(&self, container_row_ids: &[i32]) -> Result<u64, NodeError> {
        self.node_service
            .mark_failed_over_recovery_queued(container_row_ids)
            .await
    }

    async fn settle(&self, container_row_ids: &[i32]) -> Result<u64, NodeError> {
        self.node_service
            .settle_failed_over_replicas(container_row_ids)
            .await
    }

    async fn defer(&self, container_row_ids: &[i32]) -> Result<u64, NodeError> {
        self.node_service
            .defer_failed_over_replicas(container_row_ids)
            .await
    }

    async fn open_capacity_alarms(
        &self,
        after: Option<i32>,
    ) -> Result<FailedNodeAlarmPage, AlarmError> {
        let Some(alarm_service) = self.alarm_service else {
            return Ok(FailedNodeAlarmPage::default());
        };
        alarm_service
            .open_environment_alarms_of_failed_nodes(
                AlarmType::NodeFailover,
                after,
                CAPACITY_ALARMS_PER_PAGE,
            )
            .await
    }

    async fn gap_closed(&self, scope: FailedNodeAlarmScope) -> Result<bool, NodeError> {
        self.node_service
            .failed_node_gap_closed(
                scope.environment_id,
                scope.failed_node_id,
                scope.deployment_id,
            )
            .await
    }

    async fn close_capacity_alarm(&self, scope: FailedNodeAlarmScope) -> Result<usize, AlarmError> {
        let Some(alarm_service) = self.alarm_service else {
            return Ok(0);
        };
        alarm_service
            .resolve_environment_alarms_of_failed_node(scope, AlarmType::NodeFailover)
            .await
            .map(|closed| closed.len())
    }
}

/// Restore the replica count of deployments whose replicas a failover took
/// out of routing, once the node they were on sends heartbeats again.
///
/// A failover only retires replicas when the environment keeps serving from
/// other nodes, so nothing else would ever bring the count back. A node that
/// comes back usually still runs those containers, so each one is checked on
/// its node ([`DeploymentService::bring_back_failed_over_replica`]): one that
/// still runs the serving deployment goes back into routing as it is, with no
/// deploy and no other replica touched. Only a replica that is gone or
/// changed is removed from the node and replaced: a recovery redeploy fenced
/// like every failover recovery, from the deployment's recorded image, or a
/// rebuild of its source when it has none, retried
/// [`REPLICA_RESTORE_RETRY_SECS`] later if the deployment is still served
/// then. Only a deployment with nothing to rebuild from keeps serving from
/// the replicas it has, with the gap logged for the operator.
///
/// A node whose replica could not be inspected is skipped for the rest of
/// the pass and retried on the next tick, so an unreachable node costs one
/// timeout per pass, not one per replica. At most
/// [`MAX_REPLICA_RESTORES_PER_TICK`] rows per pass.
///
/// Each pass then closes every open alarm that an environment was left below
/// its replica count by a node's failure once that node is back and none of
/// its failed-over replicas of the serving deployment is pending, whichever
/// pass handled each ([`close_restored_capacity_alarms`]). A gap that stays
/// (a replica dropped and not re-created yet) keeps it open until the
/// environment deploys successfully, and a close that fails is tried again
/// on the next pass.
pub async fn restore_recovered_replicas(
    node_service: &NodeService,
    deployment_service: &DeploymentService,
    alarm_service: Option<&Arc<AlarmService>>,
) -> ReplicaReturnSummary {
    restore_with(
        &LiveReturnTargets {
            node_service,
            deployment_service,
            alarm_service,
        },
        chrono::Utc::now(),
    )
    .await
}

pub(super) async fn restore_with(
    targets: &dyn ReturnTargets,
    now: chrono::DateTime<chrono::Utc>,
) -> ReplicaReturnSummary {
    let summary = restore_replicas(targets, now).await;
    close_restored_capacity_alarms(targets).await;
    summary
}

/// Close each open alarm that an environment was left below its replica
/// count by a node's failure, once the gap is closed: the node is back, none
/// of its failed-over replicas of the serving deployment is pending, and the
/// failover took its replicas of the alarmed deployment out of routing.
/// Read from what is recorded, not from what this pass did, so a replica
/// dropped by an earlier pass keeps the alarm open, and a close that failed
/// is retried by the next pass even when no replica is pending any more.
/// Every open capacity alarm is checked, a page at a time: alarms whose gap
/// stays open never keep the pass from reaching the ones raised after them.
async fn close_restored_capacity_alarms(targets: &dyn ReturnTargets) {
    let mut after = None;
    loop {
        let page = match targets.open_capacity_alarms(after).await {
            Ok(page) => page,
            Err(e) => {
                tracing::warn!(
                    "Could not list the open alarms of environments below their replica count; \
                     checking them again next health check: {}",
                    e
                );
                return;
            }
        };
        close_restored_capacity_alarms_of(targets, page.scopes).await;
        match page.next_after {
            // The cursor only moves forward, so the walk ends.
            Some(next) if after.is_none_or(|previous| next > previous) => after = Some(next),
            _ => return,
        }
    }
}

async fn close_restored_capacity_alarms_of(
    targets: &dyn ReturnTargets,
    scopes: Vec<FailedNodeAlarmScope>,
) {
    for scope in scopes {
        let FailedNodeAlarmScope {
            project_id,
            environment_id,
            failed_node_id,
            deployment_id,
        } = scope;
        match targets.gap_closed(scope).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                tracing::warn!(
                    project_id,
                    environment_id,
                    failed_node_id,
                    deployment_id,
                    "Could not check whether the replicas a failed node owed an environment are \
                     back; checking again next health check: {}",
                    e
                );
                continue;
            }
        }
        match targets.close_capacity_alarm(scope).await {
            Ok(0) => {}
            Ok(closed) => tracing::info!(
                project_id,
                environment_id,
                failed_node_id,
                deployment_id,
                closed,
                "Node recovered with its replicas; closed the alarm that the environment was \
                 below its replica count"
            ),
            Err(e) => tracing::warn!(
                project_id,
                environment_id,
                failed_node_id,
                deployment_id,
                "Node recovered with its replicas, but the alarm that the environment was below \
                 its replica count could not be closed; trying again next health check: {}",
                e
            ),
        }
    }
}

async fn restore_replicas(
    targets: &dyn ReturnTargets,
    now: chrono::DateTime<chrono::Utc>,
) -> ReplicaReturnSummary {
    let mut summary = ReplicaReturnSummary::default();
    let retry_queued_before = now - chrono::Duration::seconds(REPLICA_RESTORE_RETRY_SECS);
    let replicas = match targets.failed_over_replicas(retry_queued_before).await {
        Ok(replicas) => replicas,
        Err(e) => {
            tracing::error!(
                "Failed to query failed-over replicas on recovered nodes: {}",
                e
            );
            return summary;
        }
    };

    let mut unanswered_nodes: HashSet<i32> = HashSet::new();
    // Rows that could not be handled, moved behind the rest at the end of
    // the pass so they cannot hold every later pass. Rows skipped untried
    // (their node failed on another row) go ahead of the rows that were
    // tried and failed: an error that belongs to one replica must not keep
    // its siblings on the same node out of routing, pass after pass.
    let mut untried: Vec<i32> = Vec::new();
    let mut deferred: Vec<i32> = Vec::new();
    for (deployment, group) in group_by_deployment(&replicas) {
        let rows: Vec<i32> = group.iter().map(|r| r.container_row_id).collect();
        if !deployment.is_current() {
            // Replaced (by a restoring redeploy or anything newer): the
            // replica count is the new deployment's now.
            if let Err(e) = targets.settle(&rows).await {
                tracing::error!(
                    deployment_id = deployment.deployment_id,
                    "Failed to settle failed-over replicas of a replaced deployment; retrying \
                     next health check: {}",
                    e
                );
            }
            continue;
        }

        let mut reinstated = 0;
        let mut dropped = Vec::new();
        for replica in &group {
            if unanswered_nodes.contains(&replica.node_id) {
                untried.push(replica.container_row_id);
                continue;
            }
            match targets
                .bring_back(replica.container_row_id, replica.project_id)
                .await
            {
                Ok(ReturnedReplica::Reinstated) => reinstated += 1,
                Ok(ReturnedReplica::Dropped) => dropped.push(replica.container_row_id),
                Ok(ReturnedReplica::AlreadyHandled) => {}
                // Paused: left out of routing as it is, for a pass after the
                // resume, and behind the rows that can be handled now.
                Ok(ReturnedReplica::Postponed) => deferred.push(replica.container_row_id),
                Err(e) => {
                    unanswered_nodes.insert(replica.node_id);
                    deferred.push(replica.container_row_id);
                    tracing::warn!(
                        node_id = replica.node_id,
                        project_id = replica.project_id,
                        environment_id = replica.environment_id,
                        deployment_id = replica.deployment_id,
                        container_row_id = replica.container_row_id,
                        "Node recovered, but its failed-over replica could not be checked; \
                         retrying next health check: {}",
                        e
                    );
                }
            }
        }
        summary.reinstated += reinstated;
        summary.dropped += dropped.len();

        if reinstated > 0 {
            if let Err(e) = targets
                .reload_routes(deployment.environment_id, deployment.deployment_id)
                .await
            {
                tracing::warn!(
                    environment_id = deployment.environment_id,
                    deployment_id = deployment.deployment_id,
                    "Replicas are back in routing, but the immediate route reload could not be \
                     requested; the route table's periodic reconcile serves them within a minute: {}",
                    e
                );
            }
        }
        if dropped.is_empty() {
            continue;
        }

        match targets
            .restore_capacity(
                deployment.project_id,
                deployment.environment_id,
                deployment.deployment_id,
            )
            .await
        {
            Ok(restore @ (CapacityRestore::FromImage | CapacityRestore::Rebuilt)) => {
                summary.redeployed += 1;
                let from = if restore == CapacityRestore::FromImage {
                    "the deployment's image"
                } else {
                    "a rebuild of the deployment's source"
                };
                tracing::info!(
                    project_id = deployment.project_id,
                    environment_id = deployment.environment_id,
                    deployment_id = deployment.deployment_id,
                    node_id = deployment.node_id,
                    replicas = dropped.len(),
                    "Node recovered without some of its replicas: queued a recovery redeploy \
                     from {} to replace them",
                    from
                );
                if let Err(e) = targets.mark_recovery_queued(&dropped).await {
                    tracing::error!(
                        deployment_id = deployment.deployment_id,
                        "Failed to record the queued replica restore; the next health check \
                         repeats it, which the recovery redeploy fencing absorbs: {}",
                        e
                    );
                }
            }
            Ok(CapacityRestore::Impossible { reason }) => {
                tracing::error!(
                    project_id = deployment.project_id,
                    environment_id = deployment.environment_id,
                    deployment_id = deployment.deployment_id,
                    node_id = deployment.node_id,
                    replicas = dropped.len(),
                    "Node recovered without {} replica(s) of deployment {}, and they cannot be \
                     re-created automatically: {}. Deploy the environment again to restore the \
                     replica count",
                    dropped.len(),
                    deployment.deployment_id,
                    reason
                );
                // Kept pending, not settled: they are the gap the
                // environment's capacity alarm is about, and it closes only
                // when none of the node's replicas is pending. Checked again
                // after the retry interval, and settled once a deployment
                // replaces this one.
                if let Err(e) = targets.mark_recovery_queued(&dropped).await {
                    tracing::error!(
                        deployment_id = deployment.deployment_id,
                        "Failed to record the dropped replicas that cannot be re-created; \
                         retrying next health check: {}",
                        e
                    );
                }
            }
            Err(e) => {
                tracing::error!(
                    project_id = deployment.project_id,
                    environment_id = deployment.environment_id,
                    deployment_id = deployment.deployment_id,
                    node_id = deployment.node_id,
                    "Node recovered without some of its replicas, and replacing them could not \
                     be queued; retrying next health check: {}",
                    e
                );
                deferred.extend_from_slice(&dropped);
            }
        }
    }
    for rows in [untried, deferred] {
        if let Err(e) = targets.defer(&rows).await {
            tracing::error!(
                rows = rows.len(),
                "Failed to move unhandled failed-over replicas behind the others; they are \
                 retried first on the next health check: {}",
                e
            );
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The capacity alarm node `failed_node_id`'s failure raised about
    /// deployment 12 of environment 9.
    fn capacity_alarm(failed_node_id: i32) -> FailedNodeAlarmScope {
        FailedNodeAlarmScope {
            project_id: 5,
            environment_id: 9,
            failed_node_id,
            deployment_id: 12,
        }
    }

    fn replica(row: i32, node_id: i32, deployment_id: i32, current: i32) -> FailedOverReplica {
        FailedOverReplica {
            container_row_id: row,
            node_id,
            deployment_id,
            project_id: 5,
            environment_id: 9,
            current_deployment_id: Some(current),
        }
    }

    #[derive(Default)]
    struct Recorded {
        bring_back: Vec<i32>,
        reloads: Vec<(i32, i32)>,
        redeploys: Vec<i32>,
        queued: Vec<Vec<i32>>,
        settled: Vec<Vec<i32>>,
        deferred: Vec<i32>,
        closed_alarms: Vec<FailedNodeAlarmScope>,
        /// Rows still failed over (out of routing, or dropped and queued):
        /// what the gap check reads, as the database would.
        pending: HashSet<i32>,
        /// Rows whose restore was queued: not selected again this soon.
        queued_rows: HashSet<i32>,
        /// Open capacity alarms, one per failed node and deployment of the
        /// environment.
        open_alarms: Vec<FailedNodeAlarmScope>,
        /// Every alarm raised, in order: an alarm's id is its position + 1.
        raised_alarms: Vec<FailedNodeAlarmScope>,
        /// `(node_id, deployment_id)` whose replicas the failover has not
        /// taken out of routing yet: it raises the alarm first.
        in_routing: HashSet<(i32, i32)>,
        /// The `after` of each page of open alarms read.
        alarm_pages: Vec<Option<i32>>,
        /// How many of the next alarm closes fail.
        close_failures: u32,
    }

    struct FakeTargets {
        replicas: Vec<FailedOverReplica>,
        outcome: fn(i32) -> Result<ReturnedReplica, DeploymentError>,
        /// What a row brought back a second time answers, when it differs.
        later_outcome: Option<fn(i32) -> Result<ReturnedReplica, DeploymentError>>,
        restore: CapacityRestore,
        recorded: Mutex<Recorded>,
    }

    impl FakeTargets {
        fn new(
            replicas: Vec<FailedOverReplica>,
            outcome: fn(i32) -> Result<ReturnedReplica, DeploymentError>,
            image: bool,
        ) -> Self {
            let mut open_alarms: Vec<FailedNodeAlarmScope> = replicas
                .iter()
                .map(|r| FailedNodeAlarmScope {
                    project_id: r.project_id,
                    environment_id: r.environment_id,
                    failed_node_id: r.node_id,
                    deployment_id: r.deployment_id,
                })
                .collect();
            open_alarms.sort_unstable();
            open_alarms.dedup();
            let recorded = Recorded {
                pending: replicas.iter().map(|r| r.container_row_id).collect(),
                raised_alarms: open_alarms.clone(),
                open_alarms,
                ..Recorded::default()
            };
            Self {
                replicas,
                outcome,
                later_outcome: None,
                restore: if image {
                    CapacityRestore::FromImage
                } else {
                    CapacityRestore::Impossible {
                        reason: "it records no Git repository, image reference or uploaded \
                                 source bundle"
                            .to_string(),
                    }
                },
                recorded: Mutex::new(recorded),
            }
        }

        /// The deployment has no recorded image but can be rebuilt.
        fn rebuilt_from_source(mut self) -> Self {
            self.restore = CapacityRestore::Rebuilt;
            self
        }

        fn recorded(&self) -> std::sync::MutexGuard<'_, Recorded> {
            self.recorded.lock().expect("not poisoned")
        }
    }

    #[async_trait::async_trait]
    impl ReturnTargets for FakeTargets {
        async fn failed_over_replicas(
            &self,
            _retry_queued_before: chrono::DateTime<chrono::Utc>,
        ) -> Result<Vec<FailedOverReplica>, NodeError> {
            // Like the real query: rows never deferred first, then the
            // deferred ones in the order they were last deferred.
            let recorded = self.recorded();
            let deferred = recorded.deferred.clone();
            let mut replicas: Vec<FailedOverReplica> = self
                .replicas
                .iter()
                .filter(|r| {
                    recorded.pending.contains(&r.container_row_id)
                        && !recorded.queued_rows.contains(&r.container_row_id)
                })
                .cloned()
                .collect();
            drop(recorded);
            replicas.sort_by_key(|replica| {
                deferred
                    .iter()
                    .rposition(|row| *row == replica.container_row_id)
                    .map_or(-1, |position| position as i64)
            });
            Ok(replicas)
        }

        async fn bring_back(
            &self,
            container_row_id: i32,
            _project_id: i32,
        ) -> Result<ReturnedReplica, DeploymentError> {
            let mut recorded = self.recorded();
            let again = recorded.bring_back.contains(&container_row_id);
            recorded.bring_back.push(container_row_id);
            let outcome = match self.later_outcome {
                Some(later) if again => later(container_row_id),
                _ => (self.outcome)(container_row_id),
            };
            if matches!(outcome, Ok(ReturnedReplica::Reinstated)) {
                recorded.pending.remove(&container_row_id);
            }
            outcome
        }

        async fn reload_routes(
            &self,
            environment_id: i32,
            deployment_id: i32,
        ) -> Result<(), DeploymentError> {
            self.recorded()
                .reloads
                .push((environment_id, deployment_id));
            Ok(())
        }

        async fn restore_capacity(
            &self,
            _project_id: i32,
            _environment_id: i32,
            deployment_id: i32,
        ) -> Result<CapacityRestore, DeploymentError> {
            if !matches!(self.restore, CapacityRestore::Impossible { .. }) {
                self.recorded().redeploys.push(deployment_id);
            }
            Ok(self.restore.clone())
        }

        async fn mark_recovery_queued(&self, rows: &[i32]) -> Result<u64, NodeError> {
            let mut recorded = self.recorded();
            recorded.queued.push(rows.to_vec());
            recorded.queued_rows.extend(rows);
            Ok(rows.len() as u64)
        }

        async fn settle(&self, rows: &[i32]) -> Result<u64, NodeError> {
            let mut recorded = self.recorded();
            recorded.settled.push(rows.to_vec());
            for row in rows {
                recorded.pending.remove(row);
            }
            Ok(rows.len() as u64)
        }

        async fn defer(&self, rows: &[i32]) -> Result<u64, NodeError> {
            self.recorded().deferred.extend_from_slice(rows);
            Ok(rows.len() as u64)
        }

        /// Paged like the real query: by id, after `after`, a page at most.
        async fn open_capacity_alarms(
            &self,
            after: Option<i32>,
        ) -> Result<FailedNodeAlarmPage, AlarmError> {
            let mut recorded = self.recorded();
            recorded.alarm_pages.push(after);
            let page: Vec<(i32, FailedNodeAlarmScope)> = recorded
                .raised_alarms
                .iter()
                .enumerate()
                .map(|(position, alarm)| (position as i32 + 1, *alarm))
                .filter(|(id, alarm)| {
                    after.is_none_or(|after| *id > after) && recorded.open_alarms.contains(alarm)
                })
                .take(CAPACITY_ALARMS_PER_PAGE as usize)
                .collect();
            let next_after = (page.len() as u64 == CAPACITY_ALARMS_PER_PAGE)
                .then(|| page.last().map(|(id, _)| *id))
                .flatten();
            Ok(FailedNodeAlarmPage {
                scopes: page.into_iter().map(|(_, alarm)| alarm).collect(),
                next_after,
            })
        }

        async fn gap_closed(&self, scope: FailedNodeAlarmScope) -> Result<bool, NodeError> {
            let recorded = self.recorded();
            Ok(!recorded
                .in_routing
                .contains(&(scope.failed_node_id, scope.deployment_id))
                && !self.replicas.iter().any(|r| {
                    r.environment_id == scope.environment_id
                        && r.node_id == scope.failed_node_id
                        && recorded.pending.contains(&r.container_row_id)
                }))
        }

        async fn close_capacity_alarm(
            &self,
            alarm: FailedNodeAlarmScope,
        ) -> Result<usize, AlarmError> {
            let mut recorded = self.recorded();
            if recorded.close_failures > 0 {
                recorded.close_failures -= 1;
                return Err(AlarmError::Database {
                    operation: "resolving a capacity alarm".to_string(),
                    reason: "connection lost".to_string(),
                });
            }
            recorded.open_alarms.retain(|open| *open != alarm);
            recorded.closed_alarms.push(alarm);
            Ok(1)
        }
    }

    #[tokio::test]
    async fn replicas_still_running_go_back_into_routing_without_a_redeploy() {
        let targets = FakeTargets::new(
            vec![replica(1, 3, 12, 12), replica(2, 3, 12, 12)],
            |_| Ok(ReturnedReplica::Reinstated),
            true,
        );
        let summary = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(
            summary,
            ReplicaReturnSummary {
                reinstated: 2,
                dropped: 0,
                redeployed: 0
            }
        );
        let recorded = targets.recorded();
        assert!(
            recorded.redeploys.is_empty(),
            "nothing is rebuilt or redeployed"
        );
        assert_eq!(
            recorded.reloads,
            vec![(9, 12)],
            "one route reload per deployment"
        );
        assert!(recorded.settled.is_empty() && recorded.queued.is_empty());
        assert_eq!(
            recorded.closed_alarms,
            vec![capacity_alarm(3)],
            "the replica count is back: node 3's under-replication alarm closes"
        );
    }

    /// The node is back but a replica is not: the environment is still below
    /// its replica count, so the alarm about it stays open, on that node and
    /// on another node whose replica could not be checked.
    #[tokio::test]
    async fn the_capacity_alarm_stays_open_while_a_replica_is_still_missing() {
        let targets = FakeTargets::new(
            vec![
                replica(1, 3, 12, 12),
                replica(2, 3, 12, 12),
                replica(3, 4, 12, 12),
                replica(4, 6, 12, 12),
            ],
            |row| match row {
                2 => Ok(ReturnedReplica::Dropped),
                3 => Err(DeploymentError::ContainerOperation {
                    container_id: "replica-3".into(),
                    operation: "inspect",
                    location: "node 4".into(),
                    reason: "the node did not answer within 10s".into(),
                }),
                _ => Ok(ReturnedReplica::Reinstated),
            },
            false,
        );
        restore_with(&targets, chrono::Utc::now()).await;
        let recorded = targets.recorded();
        assert_eq!(
            recorded.closed_alarms,
            vec![capacity_alarm(6)],
            "only node 6 brought back everything it had"
        );
        assert!(recorded.settled.is_empty());
        assert_eq!(
            recorded.queued,
            vec![vec![2]],
            "the replica that cannot be re-created stays pending: the gap stays"
        );
    }

    /// A replica of a node is dropped in one pass and leaves the selector
    /// while its re-creation is queued; another replica of the same node
    /// comes back in a later pass. The node still owes the dropped one, so
    /// the alarm stays open.
    #[tokio::test]
    async fn a_replica_dropped_in_an_earlier_pass_keeps_the_alarm_open() {
        let mut targets = FakeTargets::new(
            vec![replica(1, 3, 12, 12), replica(2, 3, 12, 12)],
            |row| {
                Ok(if row == 1 {
                    ReturnedReplica::Dropped
                } else {
                    ReturnedReplica::Postponed
                })
            },
            true,
        );
        targets.later_outcome = Some(|_| Ok(ReturnedReplica::Reinstated));
        restore_with(&targets, chrono::Utc::now()).await;
        let second = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(
            second.reinstated, 1,
            "replica 2 came back in the second pass"
        );
        let recorded = targets.recorded();
        assert_eq!(recorded.queued, vec![vec![1]]);
        assert!(
            recorded.closed_alarms.is_empty(),
            "replica 1 is still being re-created: {:?}",
            recorded.closed_alarms
        );
        assert_eq!(recorded.open_alarms, vec![capacity_alarm(3)]);
    }

    /// Failover raises the capacity alarm before it takes the node's
    /// replicas out of routing. The node heartbeats in between and the
    /// return check runs: nothing is pending yet, but the failover has not
    /// recorded what the node lost, so the alarm stays open. It closes once
    /// the replicas were recorded and came back.
    #[tokio::test]
    async fn a_heartbeat_before_the_failover_recorded_its_replicas_keeps_the_alarm_open() {
        let targets = FakeTargets::new(
            vec![replica(1, 3, 12, 12)],
            |_| Ok(ReturnedReplica::Reinstated),
            true,
        );
        {
            let mut recorded = targets.recorded();
            recorded.pending.clear();
            recorded.in_routing.insert((3, 12));
        }
        let early = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(
            early,
            ReplicaReturnSummary::default(),
            "nothing recorded yet"
        );
        assert!(
            targets.recorded().closed_alarms.is_empty(),
            "a heartbeat alone does not close the alarm"
        );

        // The failover records the replica, and the next pass brings it back.
        {
            let mut recorded = targets.recorded();
            recorded.in_routing.clear();
            recorded.pending.insert(1);
        }
        let later = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(later.reinstated, 1);
        assert_eq!(targets.recorded().closed_alarms, vec![capacity_alarm(3)]);
    }

    /// Every replica is back, but closing the alarm fails once. Nothing is
    /// pending any more, so no replica brings the pass back to it: the next
    /// pass closes it from the open alarms themselves.
    #[tokio::test]
    async fn an_alarm_whose_close_failed_is_closed_by_the_next_pass() {
        let targets = FakeTargets::new(
            vec![replica(1, 3, 12, 12)],
            |_| Ok(ReturnedReplica::Reinstated),
            true,
        );
        targets.recorded().close_failures = 1;
        let first = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(first.reinstated, 1);
        assert!(targets.recorded().closed_alarms.is_empty());
        let second = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(
            second,
            ReplicaReturnSummary::default(),
            "nothing left to restore"
        );
        let recorded = targets.recorded();
        assert_eq!(recorded.closed_alarms, vec![capacity_alarm(3)]);
        assert!(recorded.open_alarms.is_empty());
    }

    /// More than a page of alarms stays open, their replicas still out. An
    /// alarm raised after them, whose node's replicas are all back, must not
    /// wait behind them: the pass reads every page and closes it.
    #[tokio::test]
    async fn an_alarm_beyond_a_page_of_alarms_that_stay_open_is_closed_once_its_gap_is() {
        let still_out: Vec<FailedOverReplica> = (0..CAPACITY_ALARMS_PER_PAGE as i32 + 5)
            .map(|n| FailedOverReplica {
                container_row_id: 1_000 + n,
                node_id: 3,
                deployment_id: 12,
                project_id: 5,
                environment_id: 100 + n,
                current_deployment_id: Some(12),
            })
            .collect();
        let targets = FakeTargets::new(still_out, |_| Ok(ReturnedReplica::Postponed), true);
        let recovered = capacity_alarm(4);
        {
            let mut recorded = targets.recorded();
            recorded.raised_alarms.push(recovered);
            recorded.open_alarms.push(recovered);
        }

        restore_with(&targets, chrono::Utc::now()).await;

        let recorded = targets.recorded();
        assert_eq!(
            recorded.closed_alarms,
            vec![recovered],
            "only the alarm whose replicas are back closes"
        );
        assert_eq!(
            recorded.open_alarms.len(),
            CAPACITY_ALARMS_PER_PAGE as usize + 5
        );
        assert_eq!(
            recorded.alarm_pages,
            vec![None, Some(CAPACITY_ALARMS_PER_PAGE as i32)],
            "the second page starts after the first"
        );
    }

    #[tokio::test]
    async fn only_the_missing_replicas_are_replaced_from_the_image() {
        let targets = FakeTargets::new(
            vec![replica(1, 3, 12, 12), replica(2, 3, 12, 12)],
            |row| {
                Ok(if row == 1 {
                    ReturnedReplica::Reinstated
                } else {
                    ReturnedReplica::Dropped
                })
            },
            true,
        );
        let summary = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(
            summary,
            ReplicaReturnSummary {
                reinstated: 1,
                dropped: 1,
                redeployed: 1
            }
        );
        let recorded = targets.recorded();
        assert_eq!(recorded.redeploys, vec![12]);
        assert_eq!(
            recorded.queued,
            vec![vec![2]],
            "only the dropped row waits on it"
        );
        assert_eq!(recorded.reloads, vec![(9, 12)]);
    }

    /// The reported failure: a worker rebooted, its replicas of an app built
    /// from source were gone, and they were dropped and never replaced. A
    /// deployment with no recorded image is rebuilt to replace them.
    #[tokio::test]
    async fn a_missing_replica_of_a_source_built_deployment_is_rebuilt() {
        let targets = FakeTargets::new(
            vec![replica(1, 3, 12, 12), replica(2, 3, 12, 12)],
            |_| Ok(ReturnedReplica::Dropped),
            false,
        )
        .rebuilt_from_source();
        let summary = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(
            summary,
            ReplicaReturnSummary {
                reinstated: 0,
                dropped: 2,
                redeployed: 1
            }
        );
        let recorded = targets.recorded();
        assert_eq!(
            recorded.redeploys,
            vec![12],
            "one rebuild for the deployment"
        );
        assert_eq!(recorded.queued, vec![vec![1, 2]]);
        assert!(recorded.settled.is_empty());
    }

    /// Nothing to rebuild from: nothing is queued, and the dropped replica
    /// stays pending (checked again only after the retry interval), so the
    /// alarm about the gap stays open until a deployment replaces this one.
    #[tokio::test]
    async fn a_deployment_with_nothing_to_rebuild_from_keeps_its_gap_pending() {
        let targets = FakeTargets::new(
            vec![replica(1, 3, 12, 12)],
            |_| Ok(ReturnedReplica::Dropped),
            false,
        );
        let summary = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(summary.redeployed, 0);
        let recorded = targets.recorded();
        assert!(recorded.redeploys.is_empty());
        assert!(recorded.settled.is_empty());
        assert_eq!(recorded.queued, vec![vec![1]], "retried after the interval");
        assert!(recorded.closed_alarms.is_empty(), "the gap is still open");
    }

    #[tokio::test]
    async fn a_replaced_deployment_is_settled_without_asking_the_node() {
        let targets = FakeTargets::new(
            vec![replica(1, 3, 12, 14)],
            |_| Ok(ReturnedReplica::Reinstated),
            true,
        );
        let summary = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(summary, ReplicaReturnSummary::default());
        let recorded = targets.recorded();
        assert!(recorded.bring_back.is_empty());
        assert_eq!(recorded.settled, vec![vec![1]]);
    }

    #[tokio::test]
    async fn a_node_that_does_not_answer_is_asked_once_per_pass() {
        let targets = FakeTargets::new(
            vec![
                replica(1, 3, 12, 12),
                replica(2, 3, 13, 13),
                replica(3, 4, 13, 13),
            ],
            |row| {
                if row == 3 {
                    Ok(ReturnedReplica::Reinstated)
                } else {
                    Err(DeploymentError::ContainerOperation {
                        container_id: format!("replica-{row}"),
                        operation: "inspect",
                        location: "node 3".into(),
                        reason: "the node did not answer within 10s".into(),
                    })
                }
            },
            true,
        );
        let summary = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(summary.reinstated, 1);
        let recorded = targets.recorded();
        assert_eq!(
            recorded.bring_back,
            vec![1, 3],
            "node 3 was skipped after its timeout"
        );
        assert!(recorded.redeploys.is_empty() && recorded.settled.is_empty());
        assert_eq!(
            recorded.deferred,
            vec![2, 1],
            "the rows node 3 did not answer for go behind the others, so later passes reach \
             other recovered nodes, the one never tried ahead of the one that failed"
        );
    }

    #[tokio::test]
    async fn a_paused_deployments_replicas_wait_behind_the_others_untouched() {
        let targets = FakeTargets::new(
            vec![replica(1, 3, 12, 12), replica(2, 4, 13, 13)],
            |row| {
                Ok(if row == 1 {
                    ReturnedReplica::Postponed
                } else {
                    ReturnedReplica::Reinstated
                })
            },
            true,
        );
        let summary = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(summary.reinstated, 1);
        let recorded = targets.recorded();
        assert_eq!(recorded.bring_back, vec![1, 2]);
        assert_eq!(
            recorded.reloads,
            vec![(9, 13)],
            "no reload for the paused one"
        );
        assert!(recorded.redeploys.is_empty() && recorded.settled.is_empty());
        assert_eq!(
            recorded.deferred,
            vec![1],
            "kept for a pass after the resume"
        );
    }

    /// A replica whose own check keeps failing does not keep a sibling on
    /// the same node out of routing: the sibling, skipped untried, is
    /// checked first on the next pass.
    #[tokio::test]
    async fn a_replica_that_keeps_failing_does_not_hold_back_its_sibling() {
        let targets = FakeTargets::new(
            vec![replica(1, 3, 12, 12), replica(2, 3, 12, 12)],
            |row| {
                if row == 1 {
                    Err(DeploymentError::ContainerOperation {
                        container_id: "replica-1".into(),
                        operation: "remove",
                        location: "node 3".into(),
                        reason: "the container is being removed already".into(),
                    })
                } else {
                    Ok(ReturnedReplica::Reinstated)
                }
            },
            true,
        );
        let first = restore_with(&targets, chrono::Utc::now()).await;
        let second = restore_with(&targets, chrono::Utc::now()).await;
        assert_eq!(first.reinstated + second.reinstated, 1);
        assert_eq!(
            targets.recorded().bring_back,
            vec![1, 2, 1],
            "the sibling went first on the second pass"
        );
    }
}
