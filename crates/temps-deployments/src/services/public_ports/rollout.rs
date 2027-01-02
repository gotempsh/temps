// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How an environment's public ports pass from one deployment to the next
//! (ADR-143 D5).
//!
//! Two containers cannot hold one port, and two game servers must not write
//! one world. An environment with a public port is therefore deployed by
//! stopping what runs before starting what replaces it:
//!
//! 1. [`PublicPortRollout::take_up`] says which ports the new container
//!    publishes. Everything that can fail before this leaves the running
//!    container alone.
//! 2. [`PublicPortRollout::begin_stop`] writes down which containers are about
//!    to stop (`public_port_handovers`), and [`Stopping::stop`] stops them
//!    with the environment's stop timeout.
//! 3. The deployment creates and checks its container as any other.
//! 4. [`PublicPortRollout::finish`] settles it, however it ended: the new
//!    version serves and the record is dropped, or what was stopped is
//!    started again.
//!
//! A control plane that dies in between finds the record when it starts
//! again and finishes from there
//! (`WorkflowExecutionService::recover_public_ports`).
//!
//! Steps 2 and 4 of one environment take turns, whoever does them: a
//! deployment finds what runs, and takes over what an earlier one left
//! stopped, without a recovery starting it in between.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, TransactionTrait,
};
use temps_deployer::{ContainerDeployer, ContainerStatus, DeployerError};
use temps_entities::public_port_handovers::{self as handovers, StoppedContainers};
use temps_entities::workload_public_ports as claims;
use temps_entities::{deployment_containers, deployments, environments};
use temps_workload_ports::{Outcome, PublicPortError, PublicPortService, PublishedPort};
use thiserror::Error;
use tracing::{error, info, warn};

use super::workload;

/// One question to a container runtime, which for a worker crosses the
/// network.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How much longer than its stop timeout a container gets before it counts
/// as one that is not stopping.
const STOP_MARGIN: Duration = Duration::from_secs(10);

/// Exit code of a process killed with SIGKILL, which is how Docker ends one
/// that outlives its stop timeout.
const KILLED: i32 = 137;

#[derive(Debug, Error)]
pub enum RolloutError {
    #[error(transparent)]
    Ports(#[from] PublicPortError),

    #[error("Could not {operation} container {container_id} on server {server}: {reason}")]
    Container {
        operation: &'static str,
        container_id: String,
        server: i32,
        reason: String,
    },

    #[error(
        "Stopping what runs in environment {environment_id} ended without saying how: {reason}"
    )]
    StopLost { environment_id: i32, reason: String },

    #[error("Could not reach server {server} while handing over public ports: {reason}")]
    Server { server: i32, reason: String },

    #[error("Database error while {operation} for environment {environment_id}: {source}")]
    Database {
        operation: &'static str,
        environment_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
}

fn db(operation: &'static str, environment_id: i32) -> impl Fn(sea_orm::DbErr) -> RolloutError {
    move |source| RolloutError::Database {
        operation,
        environment_id,
        source,
    }
}

fn server_id(node_id: Option<i32>) -> i32 {
    node_id.unwrap_or(temps_core::CONTROL_PLANE_NODE_ID)
}

/// The ports of the version before this one. A public port that was removed
/// leaves no claim, and the image still has it in its `EXPOSE`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormerPorts {
    /// The container's TCP ports that were public, then or before.
    pub public_tcp: Vec<u16>,
    /// Whether there was a port for HTTP too.
    pub had_web_port: bool,
}

impl FormerPorts {
    /// Whether the app only had public TCP ports: a game, whose next version
    /// has no port at all once they are removed.
    pub fn only_public(&self) -> bool {
        !self.public_tcp.is_empty() && !self.had_web_port
    }
}

/// A container of another deployment that runs now.
#[derive(Debug, Clone)]
pub struct RunningContainer {
    row: deployment_containers::Model,
}

impl RunningContainer {
    pub fn name(&self) -> &str {
        &self.row.container_name
    }
}

/// What a deployment stops before it starts its own container, written down
/// already. Until it is dropped or has stopped them, nothing else changes who
/// holds the environment's ports.
pub struct Stopping {
    rollout: Arc<PublicPortRollout>,
    environment_id: i32,
    previous: Vec<RunningContainer>,
    _changing: tokio::sync::OwnedMutexGuard<()>,
}

impl Stopping {
    /// The containers that run. Empty when there is nothing to stop.
    pub fn names(&self) -> Vec<&str> {
        self.previous.iter().map(RunningContainer::name).collect()
    }

    /// Stops them, giving each `grace` to save and exit. Returns the names of
    /// those that did not make it and were killed.
    ///
    /// On a task of its own, because a deployment that is cancelled stops
    /// waiting, and the runtime does not stop stopping: [`PublicPortRollout::finish`]
    /// must not look at a container that is about to exit and call it
    /// running. When it fails, `finish` starts again whatever was stopped.
    pub async fn stop(self, grace: Duration) -> Result<Vec<String>, RolloutError> {
        let environment_id = self.environment_id;
        tokio::spawn(async move {
            // All of it, lock included: using only its fields here would
            // leave the lock with the caller, to be freed by a cancellation
            // while this still stops containers.
            let stopping = self;
            stopping
                .rollout
                .stop_each(environment_id, &stopping.previous, grace)
                .await
        })
        .await
        .unwrap_or_else(|error| {
            Err(RolloutError::StopLost {
                environment_id,
                reason: error.to_string(),
            })
        })
    }
}

/// An environment's unfinished handover, for recovery.
#[derive(Debug, Clone, PartialEq, Eq, sea_orm::FromQueryResult)]
pub struct Interrupted {
    pub deployment_id: i32,
    /// The server the ports are on. `None` is the control plane.
    pub node_id: Option<i32>,
}

/// Handovers, and claims taken up, whose deployment ended without settling
/// them. `$1` is the latest end that counts, so a deployment that is still
/// cleaning up after itself is left to it. A handover from before `$2`, when
/// this process started, has nobody left to finish it, whatever its
/// deployment says. A port being closed waits for whichever deployment ends
/// next, so the last one that did is its, once none is under way.
const INTERRUPTED_SQL: &str = r#"
SELECT DISTINCT ON (t.deployment_id) t.deployment_id, t.node_id
FROM (
    SELECT deployment_id, node_id, started_at FROM public_port_handovers
    UNION ALL
    SELECT c.deployment_id, c.node_id, NULL
    FROM workload_public_ports c
    JOIN deployments taken_by ON taken_by.id = c.deployment_id
    JOIN environments e ON e.id = taken_by.environment_id
    WHERE c.workload_kind = 'deployment'
      AND (c.state IN ('pending', 'failed')
           OR e.current_deployment_id IS DISTINCT FROM c.deployment_id)
    UNION ALL
    SELECT MAX(later.id), c.node_id, NULL
    FROM workload_public_ports c
    JOIN environments e
      ON e.id = c.environment_id AND e.current_deployment_id = c.deployment_id
    JOIN deployments later
      ON later.environment_id = e.id AND later.id > c.deployment_id
    WHERE c.workload_kind = 'deployment'
      AND c.state = 'releasing'
      AND c.state_reason IS NULL
    GROUP BY c.id, c.node_id, c.updated_at
    HAVING bool_and(later.state NOT IN ('pending', 'running', 'deploying', 'built'))
       AND MAX(COALESCE(later.finished_at, later.updated_at)) >= c.updated_at
) t
JOIN deployments d ON d.id = t.deployment_id
WHERE (d.state NOT IN ('pending', 'running')
       AND COALESCE(d.finished_at, d.updated_at) <= $1)
   OR t.started_at < $2
ORDER BY t.deployment_id
"#;

pub struct PublicPortRollout {
    db: Arc<DatabaseConnection>,
    ports: Arc<PublicPortService>,
    /// Creates containers on the control plane.
    local: Arc<dyn ContainerDeployer>,
    config: Arc<temps_config::ConfigService>,
    encryption: Arc<temps_core::EncryptionService>,
    queue: Arc<dyn temps_core::JobQueue>,
    started_at: chrono::DateTime<chrono::Utc>,
    /// One per environment whose ports changed hands in this process, so a
    /// deployment that failed does not start the old container while the
    /// next deployment is stopping it.
    changing: std::sync::Mutex<HashMap<i32, Arc<tokio::sync::Mutex<()>>>>,
}

impl PublicPortRollout {
    pub fn new(
        db: Arc<DatabaseConnection>,
        ports: Arc<PublicPortService>,
        local: Arc<dyn ContainerDeployer>,
        config: Arc<temps_config::ConfigService>,
        encryption: Arc<temps_core::EncryptionService>,
        queue: Arc<dyn temps_core::JobQueue>,
    ) -> Self {
        Self {
            db,
            ports,
            local,
            config,
            encryption,
            queue,
            started_at: chrono::Utc::now(),
            changing: std::sync::Mutex::default(),
        }
    }

    pub(super) fn changing(&self, environment_id: i32) -> Arc<tokio::sync::Mutex<()>> {
        self.changing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(environment_id)
            .or_default()
            .clone()
    }

    async fn deployer(
        &self,
        node_id: Option<i32>,
    ) -> Result<Arc<dyn ContainerDeployer>, RolloutError> {
        let Some(id) = node_id else {
            return Ok(self.local.clone());
        };
        let unreachable = |reason: String| RolloutError::Server { server: id, reason };
        let node = temps_entities::nodes::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await
            .map_err(|error| unreachable(error.to_string()))?
            .ok_or_else(|| unreachable("it is not registered".to_string()))?;
        let sealed = node
            .token_encrypted
            .as_ref()
            .ok_or_else(|| unreachable("it has no agent token".to_string()))?;
        let token = self
            .encryption
            .decrypt(sealed)
            .map_err(|error| unreachable(format!("its agent token cannot be read: {error}")))
            .and_then(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|error| unreachable(format!("its agent token is damaged: {error}")))
            })?;
        let deployer = crate::cluster_ca::build_node_deployer(
            &node,
            token,
            self.config.as_ref(),
            self.encryption.as_ref(),
        )
        .await
        .map_err(|error| unreachable(error.to_string()))?;
        Ok(Arc::new(deployer))
    }

    /// Why the environment's ports cannot be published now. Asked while
    /// nothing has been touched yet.
    pub async fn check(&self, environment_id: i32) -> Result<(), RolloutError> {
        Ok(self.ports.check(workload(environment_id)).await?)
    }

    /// Whether the environment holds a port, so its running container has to
    /// stop before the next one starts.
    pub async fn stops_first(&self, environment_id: i32) -> Result<bool, RolloutError> {
        Ok(self.ports.holds_any(workload(environment_id)).await?)
    }

    /// The container's TCP ports that were public until this deployment.
    pub async fn closing_tcp(&self, environment_id: i32) -> Result<Vec<u16>, RolloutError> {
        Ok(self.ports.closing_tcp(workload(environment_id)).await?)
    }

    /// What the last version that ran, before `deployment_id`, had for ports.
    /// One that failed says nothing: it never ran.
    pub async fn former_ports(
        &self,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<FormerPorts, RolloutError> {
        let failed = db("reading the last version that ran", environment_id);
        let last = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(deployments::Column::Id.ne(deployment_id))
            .filter(deployments::Column::State.is_in([
                "completed",
                "deployed",
                "paused",
                "stopped",
            ]))
            .order_by_desc(deployments::Column::Id)
            .one(self.db.as_ref())
            .await
            .map_err(&failed)?;
        let Some(last) = last else {
            return Ok(FormerPorts::default());
        };
        let public_tcp =
            crate::services::runtime_health::recorded_public_tcp_ports(self.db.as_ref(), last.id)
                .await
                .map_err(&failed)?;
        if public_tcp.is_empty() {
            return Ok(FormerPorts::default());
        }
        // Also those that are gone: this asks what it was, not what runs.
        let web: Vec<Option<i32>> = deployment_containers::Entity::find()
            .select_only()
            .column(deployment_containers::Column::ContainerPort)
            .filter(deployment_containers::Column::DeploymentId.eq(last.id))
            .into_tuple()
            .all(self.db.as_ref())
            .await
            .map_err(&failed)?;
        Ok(FormerPorts {
            public_tcp,
            // Without a record of its containers, as a website: one without
            // its port loses its route.
            had_web_port: web.is_empty() || web.iter().any(Option::is_some),
        })
    }

    /// The container's TCP ports that `deployment_id` must not take for where
    /// the app answers HTTP, to be recorded with it: the public ones, and
    /// those that were.
    pub async fn public_tcp_ports(
        &self,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<Vec<u16>, RolloutError> {
        let mut ports = self.ports.tcp_ports(workload(environment_id)).await?;
        ports.extend(
            self.former_ports(environment_id, deployment_id)
                .await?
                .public_tcp,
        );
        ports.sort_unstable();
        ports.dedup();
        Ok(ports)
    }

    /// How long the running version gets to save and exit.
    pub async fn stop_grace(&self, environment_id: i32) -> Duration {
        crate::jobs::mark_deployment_complete::environment_stop_grace(
            self.db.as_ref(),
            environment_id,
        )
        .await
    }

    /// The stop timeout set for the environment or its project, if any.
    pub async fn configured_stop_timeout(
        &self,
        environment_id: i32,
    ) -> Result<Option<u32>, RolloutError> {
        let configured = crate::jobs::mark_deployment_complete::configured_stop_timeout(
            self.db.as_ref(),
            environment_id,
        )
        .await
        .map_err(db("reading the stop timeout", environment_id))?;
        Ok(configured
            .seconds
            .and_then(|seconds| u32::try_from(seconds).ok()))
    }

    /// The ports `deployment_id` publishes.
    pub async fn take_up(
        &self,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<Vec<PublishedPort>, RolloutError> {
        Ok(self
            .ports
            .take_up(workload(environment_id), deployment_id)
            .await?)
    }

    /// The environment's recorded containers that run now, apart from
    /// `deployment_id`'s own. Asks the runtimes, not the rows: what matters
    /// is who holds the port. One that cannot be asked is an error, since it
    /// may be running.
    async fn previous(
        &self,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<Vec<RunningContainer>, RolloutError> {
        let rows = deployment_containers::Entity::find()
            .join(
                sea_orm::JoinType::InnerJoin,
                sea_orm::RelationTrait::def(&deployment_containers::Relation::Deployment),
            )
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(deployment_containers::Column::DeploymentId.ne(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .order_by_asc(deployment_containers::Column::Id)
            .all(self.db.as_ref())
            .await
            .map_err(db("reading the running containers", environment_id))?;
        let mut running = Vec::new();
        for row in rows {
            if self.runs(&row).await? {
                running.push(RunningContainer { row });
            }
        }
        Ok(running)
    }

    async fn runs(&self, row: &deployment_containers::Model) -> Result<bool, RolloutError> {
        let deployer = self.deployer(row.node_id).await?;
        match inspect(deployer.as_ref(), &row.container_id).await {
            Ok(info) => Ok(matches!(
                info.status,
                ContainerStatus::Running | ContainerStatus::Paused
            )),
            Err(DeployerError::ContainerNotFound(_)) => Ok(false),
            Err(error) => Err(container_error("inspect", row, error)),
        }
    }

    /// Finds what runs and writes down that `deployment_id` is about to stop
    /// it. Also takes over what an earlier deployment stopped and never
    /// settled, so that is needed even when nothing runs.
    pub async fn begin_stop(
        self: &Arc<Self>,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<Stopping, RolloutError> {
        let changing = self.changing(environment_id).lock_owned().await;
        let previous = self.previous(environment_id, deployment_id).await?;
        self.record(environment_id, deployment_id, &previous)
            .await?;
        Ok(Stopping {
            rollout: self.clone(),
            environment_id,
            previous,
            _changing: changing,
        })
    }

    async fn stop_each(
        &self,
        environment_id: i32,
        previous: &[RunningContainer],
        grace: Duration,
    ) -> Result<Vec<String>, RolloutError> {
        let mut killed = Vec::new();
        for RunningContainer { row } in previous {
            // Marked first: the health monitor must not report a container
            // stopped on purpose as one that crashed.
            let mut stopped: deployment_containers::ActiveModel = row.clone().into();
            stopped.status = Set(Some("stopped".to_string()));
            stopped.finished_at = Set(Some(chrono::Utc::now()));
            stopped
                .update(self.db.as_ref())
                .await
                .map_err(db("marking a container stopped", environment_id))?;
            let deployer = self.deployer(row.node_id).await?;
            match deployer
                .stop_container_with_grace(&row.container_id, grace)
                .await
            {
                Ok(()) | Err(DeployerError::ContainerNotFound(_)) => {}
                Err(error) => return Err(container_error("stop", row, error)),
            }
            // Only for the log: not knowing how it ended changes nothing.
            if let Ok(info) = inspect(deployer.as_ref(), &row.container_id).await {
                if info.exit_code == Some(KILLED) {
                    killed.push(row.container_name.clone());
                }
            }
        }
        Ok(killed)
    }

    /// A handover the deployment before this one never settled is taken
    /// over, with the containers it had stopped.
    async fn record(
        &self,
        environment_id: i32,
        deployment_id: i32,
        previous: &[RunningContainer],
    ) -> Result<(), RolloutError> {
        let failed = db("recording a public port handover", environment_id);
        let txn = self.db.begin().await.map_err(&failed)?;
        let unsettled = handovers::Entity::find_by_id(environment_id)
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(&failed)?;
        let mut container_ids = unsettled
            .as_ref()
            .map(|handover| handover.container_ids.0.clone())
            .unwrap_or_default();
        for container in previous {
            if !container_ids.contains(&container.row.id) {
                container_ids.push(container.row.id);
            }
        }
        if container_ids.is_empty() {
            return Ok(());
        }
        let node_id = previous
            .first()
            .map(|container| container.row.node_id)
            .or(unsettled.as_ref().map(|handover| handover.node_id))
            .flatten();
        let row = handovers::ActiveModel {
            environment_id: Set(environment_id),
            deployment_id: Set(deployment_id),
            node_id: Set(node_id),
            container_ids: Set(StoppedContainers(container_ids)),
            started_at: Set(chrono::Utc::now()),
        };
        if unsettled.is_some() {
            row.update(&txn).await.map_err(&failed)?;
        } else {
            row.insert(&txn).await.map_err(&failed)?;
        }
        txn.commit().await.map_err(&failed)
    }

    /// Settles the ports of `deployment_id` after it ended, with `failure`
    /// when it did not succeed. Costs two reads for an environment without
    /// public ports. Never fails the deployment: what cannot be settled now
    /// is kept for the next recovery pass, and logged.
    pub async fn finish(&self, deployment_id: i32, failure: Option<String>) {
        if let Err(error) = self.settle(deployment_id, failure).await {
            error!(
                deployment_id,
                %error,
                "public ports: could not finish handing the environment's ports over; retrying \
                 in the background"
            );
        }
    }

    async fn settle(
        &self,
        deployment_id: i32,
        failure: Option<String>,
    ) -> Result<(), RolloutError> {
        let Some(environment_id) = deployments::Entity::find_by_id(deployment_id)
            .select_only()
            .column(deployments::Column::EnvironmentId)
            .into_tuple::<i32>()
            .one(self.db.as_ref())
            .await
            .map_err(db("reading a deployment", 0))?
        else {
            return Ok(());
        };
        let changing = self.changing(environment_id);
        let _changing = changing.lock().await;
        let handover = handovers::Entity::find_by_id(environment_id)
            .one(self.db.as_ref())
            .await
            .map_err(db("reading a public port handover", environment_id))?;
        match &handover {
            None if !self.stops_first(environment_id).await? => return Ok(()),
            // A later deployment took over, with what this one had stopped.
            // How that one ends settles everything.
            Some(handover) if handover.deployment_id > deployment_id => return Ok(()),
            _ => {}
        }
        // The environment's own pointer decides who serves: a step that
        // failed after the new version went live did not bring the old one
        // back.
        let (serving, deleted) = self.serving(environment_id).await?;
        if deleted {
            return self.release_deleted(environment_id).await;
        }
        let workload = workload(environment_id);
        let mine = handover.filter(|handover| handover.deployment_id == deployment_id);
        if serving == Some(deployment_id) {
            if mine.is_some() {
                self.forget(environment_id, deployment_id).await?;
            }
            self.ports
                .settle(workload, deployment_id, &Outcome::Published)
                .await?;
            return Ok(());
        }

        let reason =
            failure.unwrap_or_else(|| "The deployment that was to open it did not go live".into());
        let serving = match mine {
            Some(handover) => match self.give_back(&handover, serving).await {
                Ok(started) => {
                    self.forget(environment_id, deployment_id).await?;
                    started
                }
                // Kept as it is, so the next pass tries again.
                Err(error) => {
                    self.ports
                        .explain(
                            workload,
                            deployment_id,
                            &format!(
                                "Closed: {reason}. The version before it did not start again, \
                                 and Temps keeps trying: {error}"
                            ),
                        )
                        .await?;
                    return Err(error);
                }
            },
            None => self.still_there(environment_id, serving).await?,
        };
        self.ports
            .settle(
                workload,
                deployment_id,
                &Outcome::Failed { reason, serving },
            )
            .await?;
        Ok(())
    }

    /// The deployment traffic goes to, and whether the environment was
    /// deleted.
    async fn serving(&self, environment_id: i32) -> Result<(Option<i32>, bool), RolloutError> {
        Ok(environments::Entity::find_by_id(environment_id)
            .one(self.db.as_ref())
            .await
            .map_err(db("reading an environment", environment_id))?
            .map_or((None, true), |environment| {
                (
                    environment.current_deployment_id,
                    environment.deleted_at.is_some(),
                )
            }))
    }

    /// Frees the ports of a deleted environment once none of its containers
    /// is left that could still publish them. Called with the environment's
    /// turn.
    async fn release_deleted(&self, environment_id: i32) -> Result<(), RolloutError> {
        let left = deployment_containers::Entity::find()
            .select_only()
            .column(deployment_containers::Column::Id)
            .join(
                sea_orm::JoinType::InnerJoin,
                sea_orm::RelationTrait::def(&deployment_containers::Relation::Deployment),
            )
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(
                deployment_containers::Column::DeletedAt
                    .is_null()
                    // Hidden before it is removed, and kept so until it is.
                    .or(deployment_containers::Column::Status.eq("removing")),
            )
            .limit(1)
            .into_tuple::<i32>()
            .one(self.db.as_ref())
            .await
            .map_err(db(
                "looking for containers of a deleted environment",
                environment_id,
            ))?;
        if left.is_some() {
            return Ok(());
        }
        handovers::Entity::delete_by_id(environment_id)
            .exec(self.db.as_ref())
            .await
            .map_err(db("closing a public port handover", environment_id))?;
        Ok(self.ports.stopped(workload(environment_id)).await?)
    }

    /// `deployment_id`, when its containers are still there. Running or not:
    /// one that is paused or crashed publishes its ports as soon as it runs
    /// again, so they stay its own.
    async fn still_there(
        &self,
        environment_id: i32,
        deployment_id: Option<i32>,
    ) -> Result<Option<i32>, RolloutError> {
        let Some(deployment_id) = deployment_id else {
            return Ok(None);
        };
        let container = deployment_containers::Entity::find()
            .select_only()
            .column(deployment_containers::Column::Id)
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .limit(1)
            .into_tuple::<i32>()
            .one(self.db.as_ref())
            .await
            .map_err(db("reading what runs", environment_id))?;
        Ok(container.map(|_| deployment_id))
    }

    /// Starts what the handover stopped. Returns the deployment that runs
    /// again, if any does.
    async fn give_back(
        &self,
        handover: &handovers::Model,
        serving: Option<i32>,
    ) -> Result<Option<i32>, RolloutError> {
        let environment_id = handover.environment_id;
        // Only the version traffic is routed to: a leftover of an older one
        // must not come back.
        let Some(version) = serving else {
            return Ok(None);
        };
        let rows = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::Id.is_in(handover.container_ids.0.clone()))
            .filter(deployment_containers::Column::DeploymentId.eq(version))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .order_by_asc(deployment_containers::Column::Id)
            .all(self.db.as_ref())
            .await
            .map_err(db("reading the stopped containers", environment_id))?;
        if rows.is_empty() {
            return Ok(None);
        }
        // One of the failed version's that still runs holds the ports.
        for container in self.previous(environment_id, version).await? {
            let row = container.row;
            self.deployer(row.node_id)
                .await?
                .stop_container(&row.container_id)
                .await
                .map_err(|error| container_error("stop", &row, error))?;
        }
        let claimed: HashSet<i32> = claims::Entity::find()
            .select_only()
            .column(claims::Column::PublicPort)
            .filter(claims::Column::WorkloadKind.eq(workload(environment_id).kind.as_str()))
            .filter(claims::Column::WorkloadId.eq(workload(environment_id).id))
            .into_tuple::<i32>()
            .all(self.db.as_ref())
            .await
            .map_err(db("reading the environment's public ports", environment_id))?
            .into_iter()
            .collect();
        let grace = self.stop_grace(environment_id).await;
        for row in &rows {
            let deployer = self.deployer(row.node_id).await?;
            await_exit(deployer.as_ref(), row, grace).await?;
            tokio::time::timeout(CALL_TIMEOUT, deployer.start_container(&row.container_id))
                .await
                .unwrap_or_else(|_| Err(no_answer()))
                .map_err(|error| container_error("start", row, error))?;
            let info = inspect(deployer.as_ref(), &row.container_id)
                .await
                .map_err(|error| container_error("inspect", row, error))?;
            if info.status != ContainerStatus::Running {
                // Nothing serves, so it is not written down as if it did.
                let reason = match info.exit_code {
                    Some(code) => format!("it exited right away with code {code}"),
                    None => format!("it is {:?} right after it was started", info.status),
                };
                return Err(container_error("start", row, DeployerError::Other(reason)));
            }
            let mut running: deployment_containers::ActiveModel = row.clone().into();
            // Docker gives a container that lets it choose a new host port on
            // every start, and the proxy dials the recorded one.
            if let Some(container_port) = row.container_port {
                if let Some(mapping) = info.ports.iter().find(|mapping| {
                    i32::from(mapping.container_port) == container_port
                        && matches!(mapping.protocol, temps_deployer::Protocol::Tcp)
                        && !claimed.contains(&i32::from(mapping.host_port))
                }) {
                    running.host_port = Set(Some(i32::from(mapping.host_port)));
                }
            }
            running.status = Set(Some("running".to_string()));
            running.finished_at = Set(None);
            running
                .update(self.db.as_ref())
                .await
                .map_err(db("marking a container running", environment_id))?;
            info!(
                environment_id,
                deployment_id = version,
                container = %row.container_name,
                "public ports: started the previous version again"
            );
        }
        // The rows' status fires no trigger of its own.
        if let Err(error) = self
            .queue
            .send(temps_core::Job::ForceRouteReload(
                temps_core::ForceRouteReloadJob {
                    environment_id: Some(environment_id),
                    deployment_id: Some(version),
                    request_id: None,
                },
            ))
            .await
        {
            warn!(environment_id, %error, "public ports: could not ask for a route reload");
        }
        Ok(Some(version))
    }

    /// Conditional on the deployment: a later one may have taken it over.
    async fn forget(&self, environment_id: i32, deployment_id: i32) -> Result<(), RolloutError> {
        handovers::Entity::delete_many()
            .filter(handovers::Column::EnvironmentId.eq(environment_id))
            .filter(handovers::Column::DeploymentId.eq(deployment_id))
            .exec(self.db.as_ref())
            .await
            .map_err(db("closing a public port handover", environment_id))?;
        Ok(())
    }

    /// Deployments that ended before `ended_by` and left their ports
    /// unsettled, because the process running them died.
    pub async fn interrupted(
        &self,
        ended_by: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Interrupted>, RolloutError> {
        use sea_orm::FromQueryResult;
        Interrupted::find_by_statement(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            INTERRUPTED_SQL,
            [ended_by.into(), self.started_at.into()],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(db("looking for unfinished port handovers", 0))
    }

    /// Goes on with ports given up before `started_before` whose redeploy the
    /// process died before asking for. Never fails: what cannot be done now
    /// is logged, and tried again by the next recovery pass.
    pub async fn resume_removals(&self, started_before: chrono::DateTime<chrono::Utc>) {
        match self.ports.resume_removals(started_before).await {
            Ok(resumed) => {
                for removal in resumed {
                    let claim = removal.claim();
                    info!(
                        environment_id = claim.workload_id,
                        public_port = claim.public_port,
                        "public ports: went on closing a port"
                    );
                }
            }
            Err(error) => warn!(%error, "Could not go on closing public ports"),
        }
    }

    /// Containers of the environment were torn down. Its ports are closed
    /// when the serving version was among them. Never fails the teardown.
    pub async fn torn_down(&self, environment_id: i32) {
        let closed = async {
            if !self.stops_first(environment_id).await? {
                return Ok(());
            }
            let changing = self.changing(environment_id);
            let _changing = changing.lock().await;
            let (serving, deleted) = self.serving(environment_id).await?;
            if deleted {
                return self.release_deleted(environment_id).await;
            }
            if self.still_there(environment_id, serving).await?.is_some() {
                return Ok(());
            }
            handovers::Entity::delete_by_id(environment_id)
                .exec(self.db.as_ref())
                .await
                .map_err(db("closing a public port handover", environment_id))?;
            Ok::<_, RolloutError>(self.ports.stopped(workload(environment_id)).await?)
        };
        if let Err(error) = closed.await {
            error!(environment_id, %error, "public ports: could not mark ports closed");
        }
    }
}

fn no_answer() -> DeployerError {
    DeployerError::Other(format!("no answer after {}s", CALL_TIMEOUT.as_secs()))
}

/// Waits while `row`'s container, which was asked to stop, still runs: the
/// process that asked may be gone, and the runtime goes on stopping it. One
/// that runs beyond its time was never asked, or refused, and stays as it is.
async fn await_exit(
    deployer: &dyn ContainerDeployer,
    row: &deployment_containers::Model,
    grace: Duration,
) -> Result<(), RolloutError> {
    let Some(asked) = row
        .finished_at
        .filter(|_| row.status.as_deref() == Some("stopped"))
    else {
        return Ok(());
    };
    let limit = chrono::Duration::from_std(grace + STOP_MARGIN).unwrap_or_default();
    while chrono::Utc::now() < asked + limit {
        match inspect(deployer, &row.container_id).await {
            Ok(info) if info.status == ContainerStatus::Running => {}
            Ok(_) => return Ok(()),
            Err(error) => return Err(container_error("inspect", row, error)),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(())
}

async fn inspect(
    deployer: &dyn ContainerDeployer,
    container_id: &str,
) -> Result<temps_deployer::ContainerInfo, DeployerError> {
    tokio::time::timeout(CALL_TIMEOUT, deployer.get_container_info(container_id))
        .await
        .unwrap_or_else(|_| Err(no_answer()))
}

fn container_error(
    operation: &'static str,
    row: &deployment_containers::Model,
    error: DeployerError,
) -> RolloutError {
    RolloutError::Container {
        operation,
        container_id: row.container_id.clone(),
        server: server_id(row.node_id),
        reason: error.to_string(),
    }
}

/// What the container runtime is asked to publish for `port`.
pub(crate) fn port_mapping(port: &PublishedPort) -> temps_deployer::PortMapping {
    use temps_entities::workload_public_ports::PublicPortTransport;
    temps_deployer::PortMapping {
        host_port: port.public_port,
        container_port: port.container_port,
        protocol: match port.transport {
            PublicPortTransport::Tcp => temps_deployer::Protocol::Tcp,
            PublicPortTransport::Udp => temps_deployer::Protocol::Udp,
        },
        host_ip: Some(port.publish_address.to_string()),
    }
}
