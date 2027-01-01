// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing the containers of failed and cancelled deployments that nothing
//! recorded, and keeping retained ones stopped.
//!
//! A replica's container is recorded in `deployment_containers` only when its
//! deployment completes, or when it fails and is retained for its logs. A
//! deployment the server was running when it restarted is marked cancelled or
//! failed at startup, but the job that knew its containers is gone: they kept
//! running, unrouted and invisible in Temps, and every other cleanup starts
//! from a recorded row. This one starts from the runtime instead.
//!
//! # What is removed
//!
//! A container, by its exact id, only when all of these hold, and they are
//! read again under the environment's lifecycle lock (the one a completing
//! deployment is promoted under) right before it is stopped:
//!
//! - its labels carry this install's owner ID, and its name is the one it was
//!   created with ([`container_ownership`]); another install's container, or
//!   one an operator started, never matches;
//! - the deployment, environment and project ids in those labels are one
//!   deployment of this database, `failed` or `cancelled`, settled for
//!   [`SETTLE_SECS`], and created before the container;
//! - no environment serves that deployment;
//! - no `deployment_containers` row of any deployment names the container: a
//!   recorded one (retained for its logs, live, or being torn down) belongs
//!   to the paths that work from the row.
//!
//! A container started before the owner label existed cannot be proven ours.
//! It is reported in the log once and left alone.
//!
//! Replicas run by the workload plane are found from its own tables, which
//! name the deployment by id, and are retired through the plane.
//!
//! # When
//!
//! Each runtime is read once after a start, then while a deployment failed or
//! was cancelled in the last [`LATE_CREATE_SECS`] (a worker may still finish
//! creating a container after the server that asked for it died), and again
//! every [`FULL_RESCAN_SECS`]: a runtime's listing leaves out a container it
//! could not inspect, without saying so. A worker that is offline is not read
//! and stays due until it is back.

use super::*;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::{DatabaseBackend, FromQueryResult, Statement};
use temps_deployer::{ContainerInfo, ContainerStatus, DeployerError};

use crate::services::container_ownership::{
    container_ownership, ContainerOwnership, LabelledDeployment,
};
use crate::services::plane_deployer::{
    deployment_replica_workload, retire_replica_workload, ReplicaWorkload, DEPLOYMENT_OWNER_KIND,
};

/// How long a deployment must have been failed or cancelled before its
/// containers are removed, so its own cleanup is never raced.
pub const SETTLE_SECS: i64 = 120;

/// How long after a deployment ended a runtime is still read for containers
/// of it that were created late.
pub const LATE_CREATE_SECS: i64 = 30 * 60;

/// How often a runtime is read again although nothing failed since its last
/// read, for a container its listing left out then.
pub const FULL_RESCAN_SECS: i64 = 6 * 60 * 60;

/// Allowed clock difference between a worker and the control plane when
/// comparing a container's creation with its deployment's.
const CLOCK_SKEW_SECS: i64 = 300;

/// Time between SIGTERM and SIGKILL. These containers never served traffic.
const STOP_GRACE: Duration = Duration::from_secs(10);
const LIST_TIMEOUT: Duration = Duration::from_secs(120);
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// Stop and remove together, the grace period included.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(60);

/// Runtimes read at the same time.
const MAX_CONCURRENT_RUNTIMES: usize = 4;
/// Retained containers checked, and plane replicas retired, per pass.
const MAX_ROWS_PER_PASS: i64 = 100;

/// What a pass remembers for the next one. Lost on restart on purpose: the
/// first pass after a start reads every runtime.
#[derive(Debug)]
pub struct AbandonedCleanupState {
    /// Per runtime (`None` is the control plane): failures and cancellations
    /// up to this time had their containers looked for.
    swept_through: HashMap<Option<i32>, DateTime<Utc>>,
    /// Containers already reported as not provably ours.
    reported_unproven: HashSet<String>,
    /// Where the next pass over retained containers starts.
    retained_cursor: i32,
    /// How long a retained container is seen running before it is stopped,
    /// so one the user is starting is recorded as running first.
    pub(super) retained_recheck: Duration,
    /// How long after its last read a runtime is read again regardless.
    pub(super) full_rescan: chrono::Duration,
}

impl Default for AbandonedCleanupState {
    fn default() -> Self {
        Self {
            swept_through: HashMap::new(),
            reported_unproven: HashSet::new(),
            retained_cursor: 0,
            retained_recheck: Duration::from_secs(10),
            full_rescan: chrono::Duration::seconds(FULL_RESCAN_SECS),
        }
    }
}

/// What one pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AbandonedCleanupPass {
    /// Abandoned containers and plane replicas removed.
    pub removed: usize,
    /// Retained containers that were running again and were stopped.
    pub stopped: usize,
}

#[derive(Debug, Clone, FromQueryResult)]
struct AbandonedDeployment {
    id: i32,
    project_id: i32,
    environment_id: i32,
    created_at: DateTime<Utc>,
}

impl AbandonedDeployment {
    /// Whether `container` can have been created by this deployment. The
    /// time check covers a database restored from a backup, which gives out
    /// deployment ids it had already used.
    fn created(&self, container: &ContainerInfo, labelled: LabelledDeployment) -> bool {
        labelled.deployment_id == self.id
            && labelled.project_id == self.project_id
            && labelled.environment_id == self.environment_id
            && container.created_at >= self.created_at - chrono::Duration::seconds(CLOCK_SKEW_SECS)
    }
}

/// The deployments among `$1` whose containers nothing needs. The deployment
/// is checked against every environment's current one, not only its own.
const ABANDONED_DEPLOYMENTS_SQL: &str = r#"
SELECT d.id, d.project_id, d.environment_id, d.created_at
FROM deployments d
WHERE d.id = ANY($1)
  AND d.state IN ('failed', 'cancelled')
  AND COALESCE(d.finished_at, d.updated_at) <= $2
  AND NOT EXISTS (SELECT 1 FROM environments e WHERE e.current_deployment_id = d.id)
"#;

const LAST_ENDED_SQL: &str = r#"
SELECT MAX(COALESCE(d.finished_at, d.updated_at)) AS ended_at
FROM deployments d
WHERE d.state IN ('failed', 'cancelled')
  AND COALESCE(d.finished_at, d.updated_at) <= $1
"#;

#[derive(Debug, FromQueryResult)]
struct LastEnded {
    ended_at: Option<DateTime<Utc>>,
}

/// Live plane workloads of such deployments, none of whose instances is a
/// recorded container. `$3` limits the answer to one workload, or 0.
const ABANDONED_WORKLOADS_SQL: &str = r#"
SELECT w.id AS workload_id, d.id AS deployment_id, d.environment_id,
       (SELECT wi.handle->>'id' FROM workload_instances wi
        WHERE wi.workload_id = w.id ORDER BY wi.id DESC LIMIT 1) AS container_id
FROM workloads w
JOIN deployments d ON d.id = w.owner_id
WHERE w.owner_kind = $1
  AND w.deleted_at IS NULL
  AND ($3 = 0 OR w.id = $3)
  AND d.state IN ('failed', 'cancelled')
  AND COALESCE(d.finished_at, d.updated_at) <= $2
  AND NOT EXISTS (SELECT 1 FROM environments e WHERE e.current_deployment_id = d.id)
  AND NOT EXISTS (
        SELECT 1 FROM workload_instances wi
        JOIN deployment_containers dc ON dc.container_id = wi.handle->>'id'
        WHERE wi.workload_id = w.id)
ORDER BY w.id
LIMIT $4
"#;

#[derive(Debug, FromQueryResult)]
struct AbandonedWorkload {
    workload_id: i64,
    deployment_id: i32,
    environment_id: i32,
    container_id: Option<String>,
}

/// Recorded containers kept, stopped, for the logs of a failed deployment, on
/// a node that is not offline. Starting one from the console records it as
/// `running`, so it no longer matches.
const RETAINED_SQL: &str = r#"
SELECT dc.id, dc.container_id, dc.deployment_id, d.environment_id, dc.node_id
FROM deployment_containers dc
JOIN deployments d ON d.id = dc.deployment_id
LEFT JOIN nodes n ON n.id = dc.node_id
WHERE dc.id > $1
  AND dc.deleted_at IS NULL
  AND dc.status LIKE 'retained:%'
  AND d.state = 'failed'
  AND (dc.node_id IS NULL OR n.status <> 'offline')
  AND NOT EXISTS (SELECT 1 FROM environments e WHERE e.current_deployment_id = d.id)
ORDER BY dc.id
LIMIT $2
"#;

#[derive(Debug, Clone, FromQueryResult)]
struct RetainedContainer {
    id: i32,
    container_id: String,
    deployment_id: i32,
    environment_id: i32,
    node_id: Option<i32>,
}

/// The answer of a runtime call, with a timeout read as an error.
async fn bounded<T>(
    limit: Duration,
    call: impl std::future::Future<Output = Result<T, DeployerError>>,
) -> Result<T, DeployerError> {
    tokio::time::timeout(limit, call).await.unwrap_or_else(|_| {
        Err(DeployerError::Other(format!(
            "no answer after {}s",
            limit.as_secs()
        )))
    })
}

impl WorkflowExecutionService {
    /// Set how environments' public ports are published and handed over.
    pub(crate) fn set_public_ports(
        &self,
        rollout: Arc<crate::services::public_ports::PublicPortRollout>,
    ) {
        let _ = self.public_ports.set(rollout);
    }

    /// One pass (see the [module docs](self)). Failures are logged, never
    /// returned: the next pass retries them.
    pub async fn remove_abandoned_containers(
        &self,
        state: &mut AbandonedCleanupState,
    ) -> AbandonedCleanupPass {
        let cutoff = Utc::now() - chrono::Duration::seconds(SETTLE_SECS);
        let mut pass = AbandonedCleanupPass {
            stopped: self.stop_restarted_retained_containers(state).await,
            removed: self.retire_abandoned_workloads(cutoff).await,
        };
        match self.sweep_runtimes(state, cutoff).await {
            Ok(removed) => pass.removed += removed,
            Err(error) => warn!(
                "Could not look for containers of failed and cancelled deployments; retrying \
                 next pass: {error}"
            ),
        }
        self.recover_public_ports(cutoff).await;
        pass
    }

    /// Finishes the public port handovers (ADR-142) of deployments that ended
    /// before `ended_by` without doing it, because the process running them
    /// died: removes what they left running, then starts the version they had
    /// stopped. Then it goes on with the ports being closed that nothing is
    /// closing any more. Failures are logged, and the next pass tries again.
    pub(crate) async fn recover_public_ports(&self, ended_by: DateTime<Utc>) {
        let Some(rollout) = self.public_ports.get() else {
            return;
        };
        self.finish_interrupted_handovers(rollout, ended_by).await;
        rollout.resume_removals(ended_by).await;
    }

    async fn finish_interrupted_handovers(
        &self,
        rollout: &crate::services::public_ports::PublicPortRollout,
        ended_by: DateTime<Utc>,
    ) {
        let interrupted = match rollout.interrupted(ended_by).await {
            Ok(interrupted) if interrupted.is_empty() => return,
            Ok(interrupted) => interrupted,
            Err(error) => {
                warn!(%error, "Could not look for unfinished public port handovers");
                return;
            }
        };
        let owner = temps_docker_housekeeping::services::image_ownership::load_image_owner_id(
            self.db.as_ref(),
            &self.config_service.data_dir(),
        )
        .await
        .unwrap_or_else(|error| {
            warn!(%error, "Could not read this install's owner ID");
            None
        });
        let mut swept = HashSet::new();
        for handover in interrupted {
            info!(
                deployment_id = handover.deployment_id,
                node_id = ?handover.node_id,
                "Finishing an interrupted public port handover"
            );
            // The container it left behind holds the port the old one needs.
            if let Some(owner) = owner.as_deref().filter(|_| swept.insert(handover.node_id)) {
                if let Err(error) = self
                    .sweep_runtime(handover.node_id, owner, ended_by, &HashSet::new())
                    .await
                {
                    warn!(
                        node_id = ?handover.node_id,
                        "Could not remove what an interrupted deployment left running: {error}"
                    );
                }
            }
            rollout
                .finish(
                    handover.deployment_id,
                    Some("The deployment was interrupted before it went live".to_string()),
                )
                .await;
        }
    }

    async fn sweep_runtimes(
        &self,
        state: &mut AbandonedCleanupState,
        cutoff: DateTime<Utc>,
    ) -> Result<usize, WorkflowExecutionError> {
        let last_ended = LastEnded::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            LAST_ENDED_SQL,
            [cutoff.into()],
        ))
        .one(self.db.as_ref())
        .await?
        .and_then(|row| row.ended_at);
        let Some(last_ended) = last_ended else {
            return Ok(0);
        };
        let late = chrono::Duration::seconds(LATE_CREATE_SECS);
        let due: Vec<Option<i32>> = self
            .readable_runtimes()
            .await?
            .into_iter()
            .filter(|runtime| {
                state.swept_through.get(runtime).is_none_or(|swept| {
                    last_ended > *swept - late || cutoff - *swept >= state.full_rescan
                })
            })
            .collect();
        if due.is_empty() {
            return Ok(0);
        }
        // No image and no container carries an ID that was never created.
        let Some(owner) =
            temps_docker_housekeeping::services::image_ownership::load_image_owner_id(
                self.db.as_ref(),
                &self.config_service.data_dir(),
            )
            .await
            .map_err(|error| WorkflowExecutionError::JobCreationFailed(error.to_string()))?
        else {
            return Ok(0);
        };

        let owner = owner.as_str();
        let reported = &state.reported_unproven;
        let swept: Vec<(Option<i32>, Result<RuntimeSweep, WorkflowExecutionError>)> =
            futures::stream::iter(due.into_iter().map(|runtime| async move {
                let result = self.sweep_runtime(runtime, owner, cutoff, reported).await;
                (runtime, result)
            }))
            .buffer_unordered(MAX_CONCURRENT_RUNTIMES)
            .collect()
            .await;

        let mut removed = 0;
        for (runtime, result) in swept {
            match result {
                Ok(sweep) => {
                    removed += sweep.removed;
                    state.reported_unproven.extend(sweep.unproven);
                    // Anything that could not be removed keeps the runtime due.
                    if sweep.failed == 0 {
                        state.swept_through.insert(runtime, cutoff);
                    }
                }
                Err(error) => warn!(
                    node_id = ?runtime,
                    "Could not look for containers of failed and cancelled deployments on this \
                     node; retrying next pass: {error}"
                ),
            }
        }
        Ok(removed)
    }

    /// The control plane, when it runs workloads, and every worker that is
    /// not offline. An edge never runs any.
    async fn readable_runtimes(&self) -> Result<Vec<Option<i32>>, WorkflowExecutionError> {
        use temps_entities::nodes;
        let local = self
            .node_scheduler
            .get()
            .is_none_or(|scheduler| scheduler.local_workloads_enabled());
        let workers = nodes::Entity::find()
            .filter(nodes::Column::Status.ne("offline"))
            .order_by_asc(nodes::Column::Id)
            .all(self.db.as_ref())
            .await?;
        Ok(local
            .then_some(None)
            .into_iter()
            .chain(
                workers
                    .iter()
                    .filter(|node| {
                        node.id != temps_core::CONTROL_PLANE_NODE_ID
                            && node.role != "control-plane"
                            && !crate::services::node_scheduler::is_edge_node(node)
                    })
                    .map(|node| Some(node.id)),
            )
            .collect())
    }

    async fn sweep_runtime(
        &self,
        runtime: Option<i32>,
        owner: &str,
        cutoff: DateTime<Utc>,
        reported: &HashSet<String>,
    ) -> Result<RuntimeSweep, WorkflowExecutionError> {
        let deployer = self.teardown_deployer_for_node(runtime).await?;
        let containers = bounded(LIST_TIMEOUT, deployer.list_containers())
            .await
            .map_err(|error| {
                WorkflowExecutionError::JobCreationFailed(format!(
                    "Failed to list the containers on node {runtime:?}: {error}"
                ))
            })?;
        let mut labelled: Vec<(ContainerInfo, LabelledDeployment, bool)> = containers
            .into_iter()
            .filter_map(|container| match container_ownership(&container, owner) {
                ContainerOwnership::Ours(deployment) => Some((container, deployment, true)),
                ContainerOwnership::Unproven(deployment) => Some((container, deployment, false)),
                ContainerOwnership::NotOurs => None,
            })
            .collect();
        let mut sweep = RuntimeSweep::default();
        if labelled.is_empty() {
            return Ok(sweep);
        }
        let abandoned = self
            .abandoned_deployments(
                labelled
                    .iter()
                    .map(|(_, deployment, _)| deployment.deployment_id)
                    .collect(),
                cutoff,
            )
            .await?;
        labelled.retain(|(container, labels, _)| {
            abandoned
                .get(&labels.deployment_id)
                .is_some_and(|deployment| deployment.created(container, *labels))
        });
        let recorded = self
            .recorded_container_ids(
                labelled
                    .iter()
                    .map(|(container, _, _)| container.container_id.clone())
                    .collect(),
            )
            .await?;
        labelled.retain(|(container, _, _)| !recorded.contains(&container.container_id));

        for (container, labels, proven) in labelled {
            if !proven {
                if !reported.contains(&container.container_id) {
                    warn!(
                        container_id = %container.container_id,
                        container_name = %container.container_name,
                        deployment_id = labels.deployment_id,
                        node_id = ?runtime,
                        "This container may be left over from a deployment that failed or was \
                         cancelled, but it was started by a Temps version that did not mark \
                         whose it is, so it is left alone. If this is the only Temps install \
                         on that Docker host, remove it with `docker rm -f {}`",
                        container.container_id
                    );
                    sweep.unproven.push(container.container_id);
                }
                continue;
            }
            match self
                .remove_abandoned_container(deployer.as_ref(), &container, labels, owner, cutoff)
                .await
            {
                Ok(true) => {
                    info!(
                        container_id = %container.container_id,
                        container_name = %container.container_name,
                        deployment_id = labels.deployment_id,
                        environment_id = labels.environment_id,
                        node_id = ?runtime,
                        "Removed a container left over from a deployment that did not finish"
                    );
                    sweep.removed += 1;
                }
                Ok(false) => {}
                Err(error) => {
                    sweep.failed += 1;
                    warn!(
                        container_id = %container.container_id,
                        deployment_id = labels.deployment_id,
                        node_id = ?runtime,
                        "Could not remove a container left over from a deployment that did not \
                         finish; retrying next pass: {error}"
                    );
                }
            }
        }
        Ok(sweep)
    }

    /// Remove one container, after proving again, under the environment's
    /// lifecycle lock, that nothing uses it. `false` when it is gone already
    /// or no longer qualifies.
    async fn remove_abandoned_container(
        &self,
        deployer: &dyn ContainerDeployer,
        container: &ContainerInfo,
        labels: LabelledDeployment,
        owner: &str,
        cutoff: DateTime<Utc>,
    ) -> Result<bool, WorkflowExecutionError> {
        let container_id = container.container_id.as_str();
        // A deployment is completed, recorded and made current under this
        // lock, and so is a rollback to it.
        let lifecycle_lock = crate::jobs::mark_deployment_complete::environment_lifecycle_lock(
            labels.environment_id,
        );
        let _lifecycle_guard = lifecycle_lock.lock().await;

        let deployments = self
            .abandoned_deployments(vec![labels.deployment_id], cutoff)
            .await?;
        let Some(deployment) = deployments.get(&labels.deployment_id) else {
            return Ok(false);
        };
        if !self
            .recorded_container_ids(vec![container_id.to_string()])
            .await?
            .is_empty()
        {
            return Ok(false);
        }
        // The plane would start it again; it is retired there instead.
        if deployment_replica_workload(self.db.as_ref(), labels.deployment_id, container_id)
            .await?
            .is_some()
        {
            return Ok(false);
        }
        let failed = |operation: &str, error: DeployerError| {
            WorkflowExecutionError::JobCreationFailed(format!(
                "Failed to {operation} container {container_id} of deployment {}: {error}",
                labels.deployment_id
            ))
        };
        let current = match bounded(CALL_TIMEOUT, deployer.get_container_info(container_id)).await {
            Ok(current) => current,
            Err(DeployerError::ContainerNotFound(_)) => return Ok(false),
            Err(error) => return Err(failed("inspect", error)),
        };
        if current.container_id != container_id
            || container_ownership(&current, owner) != ContainerOwnership::Ours(labels)
            || !deployment.created(&current, labels)
        {
            return Ok(false);
        }

        bounded(REMOVE_TIMEOUT, async {
            match deployer
                .stop_container_with_grace(container_id, STOP_GRACE)
                .await
            {
                Ok(()) | Err(DeployerError::ContainerNotFound(_)) => {}
                // Removing it also stops it, without the grace period.
                Err(error) => warn!(
                    container_id,
                    deployment_id = labels.deployment_id,
                    "Could not stop a leftover container gracefully before removing it: {error}"
                ),
            }
            deployer.remove_container(container_id).await
        })
        .await
        .map(|()| true)
        .or_else(|error| match error {
            DeployerError::ContainerNotFound(_) => Ok(false),
            error => Err(failed("remove", error)),
        })
    }

    async fn abandoned_deployments(
        &self,
        deployment_ids: Vec<i32>,
        cutoff: DateTime<Utc>,
    ) -> Result<HashMap<i32, AbandonedDeployment>, sea_orm::DbErr> {
        Ok(
            AbandonedDeployment::find_by_statement(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                ABANDONED_DEPLOYMENTS_SQL,
                [deployment_ids.into(), cutoff.into()],
            ))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|deployment| (deployment.id, deployment))
            .collect(),
        )
    }

    /// The ids among `container_ids` that a row of any deployment names,
    /// removed rows included: the path that owns the row owns the container.
    async fn recorded_container_ids(
        &self,
        container_ids: Vec<String>,
    ) -> Result<HashSet<String>, sea_orm::DbErr> {
        use sea_orm::QuerySelect;
        use temps_entities::deployment_containers;
        if container_ids.is_empty() {
            return Ok(HashSet::new());
        }
        Ok(deployment_containers::Entity::find()
            .select_only()
            .column(deployment_containers::Column::ContainerId)
            .filter(deployment_containers::Column::ContainerId.is_in(container_ids))
            .into_tuple::<String>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .collect())
    }

    async fn abandoned_workloads(
        &self,
        cutoff: DateTime<Utc>,
        only: i64,
    ) -> Result<Vec<AbandonedWorkload>, sea_orm::DbErr> {
        AbandonedWorkload::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            ABANDONED_WORKLOADS_SQL,
            [
                DEPLOYMENT_OWNER_KIND.into(),
                cutoff.into(),
                only.into(),
                MAX_ROWS_PER_PASS.into(),
            ],
        ))
        .all(self.db.as_ref())
        .await
    }

    /// Retire plane replicas (containers and microVMs) of deployments that
    /// did not finish and never recorded them.
    async fn retire_abandoned_workloads(&self, cutoff: DateTime<Utc>) -> usize {
        let Some(plane) = self.workload_plane.get() else {
            return 0;
        };
        let workloads = match self.abandoned_workloads(cutoff, 0).await {
            Ok(workloads) => workloads,
            Err(error) => {
                warn!(
                    "Could not look for replicas of failed and cancelled deployments in the \
                     workload plane; retrying next pass: {error}"
                );
                return 0;
            }
        };
        let mut retired = 0;
        for found in workloads {
            let lifecycle_lock = crate::jobs::mark_deployment_complete::environment_lifecycle_lock(
                found.environment_id,
            );
            let _lifecycle_guard = lifecycle_lock.lock().await;
            let result = match self.abandoned_workloads(cutoff, found.workload_id).await {
                Ok(still) if still.is_empty() => continue,
                Ok(_) => retire_replica_workload(
                    Some(plane.as_ref()),
                    found.deployment_id,
                    found.container_id.as_deref().unwrap_or("(not created)"),
                    ReplicaWorkload {
                        workload_id: found.workload_id,
                        retired: false,
                        container: true,
                    },
                )
                .await
                .map_err(WorkflowExecutionError::from),
                Err(error) => Err(error.into()),
            };
            match result {
                Ok(()) => {
                    info!(
                        workload_id = found.workload_id,
                        deployment_id = found.deployment_id,
                        "Retired a replica left over from a deployment that did not finish"
                    );
                    retired += 1;
                }
                Err(error) => warn!(
                    workload_id = found.workload_id,
                    deployment_id = found.deployment_id,
                    "Could not retire a replica left over from a deployment that did not \
                     finish; retrying next pass: {error}"
                ),
            }
        }
        retired
    }

    async fn retained_containers(
        &self,
        after: i32,
    ) -> Result<Vec<RetainedContainer>, sea_orm::DbErr> {
        RetainedContainer::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            RETAINED_SQL,
            [after.into(), MAX_ROWS_PER_PASS.into()],
        ))
        .all(self.db.as_ref())
        .await
    }

    /// Stop retained containers that run again. Docker starts a stopped
    /// container whose restart policy is `always` when its daemon or host
    /// restarts: those retained before replicas were created with
    /// `unless-stopped`, and Compose services that ask for `always`. The
    /// container and its logs are kept.
    async fn stop_restarted_retained_containers(&self, state: &mut AbandonedCleanupState) -> usize {
        let after = state.retained_cursor;
        let retained = match self.retained_containers(after).await {
            Ok(retained) => retained,
            Err(error) => {
                warn!("Could not read the containers kept for failed deployments: {error}");
                return 0;
            }
        };
        state.retained_cursor = if retained.len() as i64 == MAX_ROWS_PER_PASS {
            retained.last().map_or(0, |row| row.id)
        } else {
            0
        };

        let mut deployers: HashMap<Option<i32>, Option<Arc<dyn ContainerDeployer>>> =
            HashMap::new();
        let mut running = Vec::new();
        for row in retained {
            let deployer = match deployers.get(&row.node_id) {
                Some(deployer) => deployer.clone(),
                None => {
                    let deployer = self.teardown_deployer_for_node(row.node_id).await.ok();
                    deployers.insert(row.node_id, deployer.clone());
                    deployer
                }
            };
            let Some(deployer) = deployer else { continue };
            match bounded(CALL_TIMEOUT, deployer.get_container_info(&row.container_id)).await {
                Ok(info) if info.status == ContainerStatus::Running => {
                    running.push((row, deployer))
                }
                Ok(_) | Err(DeployerError::ContainerNotFound(_)) => {}
                Err(error) => {
                    debug!(
                        container_id = %row.container_id,
                        node_id = ?row.node_id,
                        "Could not inspect a retained container: {error}"
                    );
                    // One worker that does not answer costs one timeout.
                    deployers.insert(row.node_id, None);
                }
            }
        }
        if running.is_empty() {
            return 0;
        }

        tokio::time::sleep(state.retained_recheck).await;
        let mut stopped = 0;
        for (row, deployer) in running {
            // The console starts a retained container, and records it as
            // running, under this lock: the row read here is still true when
            // the stop lands.
            let lifecycle_lock = crate::jobs::mark_deployment_complete::environment_lifecycle_lock(
                row.environment_id,
            );
            let _lifecycle_guard = lifecycle_lock.lock().await;
            match self.retained_containers(row.id - 1).await {
                Ok(still) if still.first().is_some_and(|now| now.id == row.id) => {}
                Ok(_) => continue,
                Err(error) => {
                    warn!("Could not read the containers kept for failed deployments: {error}");
                    break;
                }
            }
            match bounded(REMOVE_TIMEOUT, deployer.stop_container(&row.container_id)).await {
                Ok(()) => {
                    info!(
                        container_id = %row.container_id,
                        deployment_id = row.deployment_id,
                        node_id = ?row.node_id,
                        "Stopped the container of a failed deployment that Docker had started \
                         again; it is kept for its logs"
                    );
                    stopped += 1;
                }
                Err(error) => warn!(
                    container_id = %row.container_id,
                    deployment_id = row.deployment_id,
                    node_id = ?row.node_id,
                    "Could not stop the container of a failed deployment that Docker had \
                     started again; retrying next pass: {error}"
                ),
            }
        }
        stopped
    }
}

/// What reading one runtime found.
#[derive(Debug, Default)]
struct RuntimeSweep {
    removed: usize,
    failed: usize,
    /// Containers reported for the first time as not provably ours.
    unproven: Vec<String>,
}
