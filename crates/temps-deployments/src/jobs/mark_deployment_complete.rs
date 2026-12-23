// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Mark Deployment Complete Job
//!
//! A synthetic job that marks the deployment as complete and updates the environment.
//! This job runs after all core deployment jobs (download, build, deploy) succeed.
//! Optional jobs (screenshots, crons) depend on this job, ensuring the deployment
//! is live before they run.

use crate::workflow::JobResult;
use crate::workflow::WorkflowContext;
use crate::workflow::WorkflowError;
use crate::workflow::WorkflowTask;
use async_trait::async_trait;
use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use temps_core::{Job, JobQueue, JobReceiver, UtcDateTime};
use temps_database::DbConnection;
use temps_deployment_logs::{LogLevel, LogService};
use temps_entities::{
    deployment_container_logs, deployment_containers, deployments, environments, nodes, projects,
};
use tracing::{debug, info, warn};

/// How long the completion gate waits for every worker's route and DNS ACK. A
/// timeout reverts the deployment, so it must outlast a worker recovering from a
/// transient failure. It returns as soon as every worker has ACKed, so only a
/// lagging worker ever waits this long.
const WORKER_APPLY_TIMEOUT_SECS: u64 = temps_core::worker_sync::WORKER_SYNC_RECOVERY_SECS + 5;

mod paused_sweep;
mod read_at_switch;
mod stop_grace;
mod temps_address_warning;
mod workflow_drain;
mod workflow_warning;
pub(crate) use paused_sweep::{
    deployment_still_swept, environment_lifecycle_lock, MAX_CONCURRENT_REPLICA_STOPS,
};
pub(crate) use stop_grace::{environment_stop_grace, stop_graces, teardown_budget};

/// Deployment states the previous-deployment teardown sweeps pick up. "deployed"
/// is what `resume_deployment` leaves behind, and a later deploy supersedes it
/// like "completed". "paused" is not here: it stays resumable, so its containers
/// are stopped rather than removed (see `paused_sweep`).
pub(crate) const TEARDOWN_SWEPT_STATES: [&str; 5] =
    ["pending", "running", "built", "completed", "deployed"];

/// Process-level locks keyed by environment_id to serialize mark_complete
/// operations for the same environment. This replaces PostgreSQL advisory
/// locks which don't work correctly with connection pools (Sea-ORM's
/// DatabaseConnection is pooled, so lock/unlock may hit different connections).
static ENVIRONMENT_LOCKS: std::sync::LazyLock<EnvironmentLocks> =
    std::sync::LazyLock::new(EnvironmentLocks::default);

/// Async mutexes keyed by environment, kept only while someone uses them.
///
/// The map holds `Weak` references: an environment's mutex lives exactly as
/// long as some caller holds its `Arc` (while waiting for the guard or holding
/// it). Dead entries are pruned whenever a new one is inserted, so the map
/// stays proportional to the environments being completed right now rather
/// than growing with every environment ever deployed.
///
/// A new mutex is only created when no live one exists, so two callers can
/// never end up serialising on different mutexes for the same environment.
#[derive(Default)]
struct EnvironmentLocks {
    locks: std::sync::Mutex<HashMap<i32, std::sync::Weak<tokio::sync::Mutex<()>>>>,
}

impl EnvironmentLocks {
    fn get(&self, environment_id: i32) -> Arc<tokio::sync::Mutex<()>> {
        // The critical section is a few map operations that cannot leave the
        // map half-updated, so a lock poisoned by an unrelated panic is safe
        // to recover — and must be: a poisoned registry would otherwise stop
        // every deployment completion in the process.
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(live) = locks
            .get(&environment_id)
            .and_then(std::sync::Weak::upgrade)
        {
            return live;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(environment_id, Arc::downgrade(&lock));
        lock
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// Safety bound on how many previous deployments a single teardown pass will
/// process. Under normal operation there is at most one previous active
/// deployment per environment (each is flipped to "stopped" once torn down),
/// so this only ever bites on backlog from before the state-flip fix or after
/// a crash mid-teardown. A bounded, newest-first sweep keeps the job from
/// stalling for minutes on environments with a large unprocessed history;
/// remaining stragglers are picked up by the next deployment's sweep.
const MAX_TEARDOWN_DEPLOYMENTS_PER_PASS: u64 = 25;

/// Per-container timeout for the stop+remove+mark-deleted teardown sequence.
/// Docker's graceful stop alone can take ~10s; without a ceiling a single hung
/// container would block the whole teardown loop indefinitely. On timeout we
/// log and move on — the container row is left for the next sweep to retry.
pub(crate) const CONTAINER_TEARDOWN_TIMEOUT_SECS: u64 = 30;

/// Output from MarkDeploymentCompleteJob
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkCompleteOutput {
    pub completed_at: UtcDateTime,
    pub environment_id: i32,
}

/// Job that marks a deployment as complete and updates the environment
pub struct MarkDeploymentCompleteJob {
    job_id: String,
    deployment_id: i32,
    db: Arc<DbConnection>,
    log_id: Option<String>,
    log_service: Option<Arc<LogService>>,
    container_deployer: Arc<dyn temps_deployer::ContainerDeployer>,
    queue: Arc<dyn JobQueue>,
    config_service: Option<Arc<temps_config::ConfigService>>,
    encryption_service: Arc<temps_core::EncryptionService>,
    /// The workload plane, when this process runs one: a replica an
    /// `enforce` deployment started through it is retired by deleting its
    /// workload, never by removing the container behind the plane's back.
    workload_plane: Option<Arc<temps_workload_plane::WorkloadPlane>>,
    /// ADR 068 D5: whether anyone can open what was deployed. Empty in a
    /// binary without the ingress plugin.
    environment_addresses: Option<Arc<temps_core::environment_address::EnvironmentAddressSlot>>,
    workflow_control: Option<Arc<dyn temps_core::WorkflowControl>>,
}

/// Longest the D5 reachability check may hold a finished deploy.
const REACHABILITY_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

impl std::fmt::Debug for MarkDeploymentCompleteJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MarkDeploymentCompleteJob")
            .field("job_id", &self.job_id)
            .field("deployment_id", &self.deployment_id)
            .finish()
    }
}

impl MarkDeploymentCompleteJob {
    pub fn new(
        job_id: String,
        deployment_id: i32,
        db: Arc<DbConnection>,
        container_deployer: Arc<dyn temps_deployer::ContainerDeployer>,
        queue: Arc<dyn JobQueue>,
        encryption_service: Arc<temps_core::EncryptionService>,
    ) -> Self {
        Self {
            job_id,
            deployment_id,
            db,
            log_id: None,
            log_service: None,
            container_deployer,
            queue,
            config_service: None,
            encryption_service,
            workload_plane: None,
            environment_addresses: None,
            workflow_control: None,
        }
    }

    pub fn with_environment_addresses(
        mut self,
        slot: Arc<temps_core::environment_address::EnvironmentAddressSlot>,
    ) -> Self {
        self.environment_addresses = Some(slot);
        self
    }

    /// ADR 068 D5: when nobody can open the environment, end the log with
    /// why and how to fix it. Never fails the deploy.
    async fn warn_when_unreachable(&self, project_id: i32, environment_id: i32) {
        let Some(addresses) = self.environment_addresses.as_ref().and_then(|s| s.get()) else {
            return;
        };
        let warning = match tokio::time::timeout(
            REACHABILITY_CHECK_TIMEOUT,
            addresses.deployment_completed(project_id, environment_id),
        )
        .await
        {
            Ok(warning) => warning,
            Err(_) => {
                warn!(
                    deployment_id = self.deployment_id,
                    environment_id, "reachability check of the deployed environment timed out"
                );
                None
            }
        };
        let Some(warning) = warning else {
            return;
        };
        info!(
            deployment_id = self.deployment_id,
            environment_id, "deployed environment has no reachable address"
        );
        if let (Some(log_id), Some(log_service)) = (&self.log_id, &self.log_service) {
            for line in warning.log_lines() {
                if let Err(error) = log_service
                    .append_structured_log(log_id, LogLevel::Warning, line)
                    .await
                {
                    warn!(
                        deployment_id = self.deployment_id,
                        %error,
                        "could not write the reachability warning to the deploy log"
                    );
                    return;
                }
            }
        }
    }

    pub fn with_config_service(mut self, config_service: Arc<temps_config::ConfigService>) -> Self {
        self.config_service = Some(config_service);
        self
    }

    /// Retire plane-started replicas through `plane` (ADR-055 `enforce`).
    pub fn with_workload_plane(mut self, plane: Arc<temps_workload_plane::WorkloadPlane>) -> Self {
        self.workload_plane = Some(plane);
        self
    }

    pub fn with_log_id(mut self, log_id: String) -> Self {
        self.log_id = Some(log_id);
        self
    }

    pub fn with_log_service(mut self, log_service: Arc<LogService>) -> Self {
        self.log_service = Some(log_service);
        self
    }

    /// Write log message to job-specific log file
    async fn log(&self, message: String) -> Result<(), WorkflowError> {
        // Detect log level from message content/emojis
        let level = Self::detect_log_level(&message);

        if let (Some(ref log_id), Some(ref log_service)) = (&self.log_id, &self.log_service) {
            log_service
                .append_structured_log(log_id, level, message.clone())
                .await
                .map_err(|e| WorkflowError::Other(format!("Failed to write log: {}", e)))?;
        }
        Ok(())
    }

    /// Restore the last known-good route and persist a contextual failure in a
    /// single transaction. The compare-and-swap predicate prevents a stale
    /// failing job from overwriting a newer deployment selected by another
    /// control-plane process while this job was probing readiness.
    async fn reject_unusable_deployment(
        &self,
        environment_id: i32,
        last_successful_deployment_id: Option<i32>,
        reason: &str,
        restore_sleeping: bool,
    ) -> Result<(), WorkflowError> {
        let transaction = self.db.begin().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to begin readiness rollback transaction for deployment {} in environment {}: {}",
                self.deployment_id, environment_id, error
            ))
        })?;
        let _environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::DeletedAt.is_null())
            .lock(sea_orm::sea_query::LockType::Update)
            .one(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to lock environment {environment_id} during readiness rollback for deployment {}: {error}",
                    self.deployment_id
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Environment {environment_id} disappeared during readiness rollback for deployment {}",
                    self.deployment_id
                ))
            })?;
        let deployment = deployments::Entity::find_by_id(self.deployment_id)
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .lock(sea_orm::sea_query::LockType::Update)
            .one(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to lock deployment {} during readiness rollback in environment {environment_id}: {error}",
                    self.deployment_id
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Deployment {} disappeared during readiness rollback in environment {environment_id}",
                    self.deployment_id
                ))
            })?;
        let now = chrono::Utc::now();
        // Cancellation and supersession can win while readiness is waiting.
        // Preserve the terminal state and its original reason observed under
        // the row lock; only a still-running candidate belongs to this gate.
        if deployment.state == "running" {
            let failed_deployment = deployments::ActiveModel {
                id: sea_orm::ActiveValue::Unchanged(deployment.id),
                state: Set("failed".to_string()),
                finished_at: Set(Some(now)),
                updated_at: Set(now),
                cancelled_reason: Set(Some(reason.to_string())),
                ..Default::default()
            };
            failed_deployment
                .update(&transaction)
                .await
                .map_err(|error| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to mark deployment {} unusable in environment {}: {}",
                        self.deployment_id, environment_id, error
                    ))
                })?;
        }

        let mut route_rollback = environments::Entity::update_many()
            .col_expr(
                environments::Column::CurrentDeploymentId,
                sea_orm::sea_query::Expr::value(last_successful_deployment_id),
            )
            .col_expr(
                environments::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(now),
            )
            .filter(environments::Column::Id.eq(environment_id))
            .filter(environments::Column::CurrentDeploymentId.eq(Some(self.deployment_id)));
        if restore_sleeping {
            route_rollback = route_rollback.col_expr(
                environments::Column::Sleeping,
                sea_orm::sea_query::Expr::value(true),
            );
        }
        let route_update = route_rollback.exec(&transaction).await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to restore the last usable route for deployment {} in environment {}: {}",
                self.deployment_id, environment_id, error
            ))
        })?;

        transaction.commit().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to commit readiness rollback for deployment {} in environment {}: {}",
                self.deployment_id, environment_id, error
            ))
        })?;

        if route_update.rows_affected == 0 {
            warn!(
                environment_id,
                deployment_id = self.deployment_id,
                "Readiness rollback did not change the route because this deployment had already been superseded"
            );
        }

        Ok(())
    }

    /// Detect log level from message content
    fn detect_log_level(message: &str) -> LogLevel {
        if message.contains("✅")
            || message.contains("🎉")
            || message.contains("Complete")
            || message.contains("success")
        {
            LogLevel::Success
        } else if message.contains("❌")
            || message.contains("⚠️")
            || message.contains("Failed")
            || message.contains("Error")
            || message.contains("error")
        {
            LogLevel::Error
        } else if message.contains("⏳")
            || message.contains("🔄")
            || message.contains("🛑")
            || message.contains("Waiting")
            || message.contains("warning")
            || message.contains("Checking")
            || message.contains("Cancelling")
        {
            LogLevel::Warning
        } else {
            LogLevel::Info
        }
    }

    /// Get or create a process-level mutex for the given environment.
    /// This serializes concurrent `mark_complete` operations for the same
    /// environment without relying on PostgreSQL advisory locks (which
    /// break with connection pools — lock and unlock can hit different
    /// pooled connections, leaving locks permanently held).
    fn get_environment_mutex(environment_id: i32) -> Arc<tokio::sync::Mutex<()>> {
        ENVIRONMENT_LOCKS.get(environment_id)
    }

    /// Mark deployment as complete and update environment
    /// Also updates deployment with workflow outputs (image info, container info)
    async fn mark_complete(
        &self,
        context: &WorkflowContext,
    ) -> Result<MarkCompleteOutput, WorkflowError> {
        self.log("Marking deployment as complete...".to_string())
            .await?;

        // Get deployment
        let deployment = deployments::Entity::find_by_id(self.deployment_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!("Failed to find deployment: {}", e))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Deployment {} not found",
                    self.deployment_id
                ))
            })?;

        let environment_id = deployment.environment_id;

        // ── Serialize per environment ────────────────────────────────────
        //
        // Acquire a process-level mutex keyed on environment_id. This blocks
        // until any other in-flight mark_complete for the SAME environment
        // finishes, preventing two deployments from racing on the same
        // environment's current_deployment_id and tearing down each
        // other's containers. Different environments proceed in parallel.
        let env_mutex = Self::get_environment_mutex(environment_id);
        let _guard = env_mutex.lock().await;
        info!(
            deployment_id = self.deployment_id,
            environment_id, "Acquired environment lock"
        );

        let drain = self
            .drain_workflow_invocations(deployment.project_id, environment_id)
            .await?;
        let result = self
            .mark_complete_inner(context, &deployment, environment_id, drain.as_ref())
            .await;
        if let Some(drain) = drain {
            drain.finish().await;
        }

        // Lock is released when `_guard` is dropped (on all exit paths)
        drop(_guard);
        info!(
            deployment_id = self.deployment_id,
            environment_id, "Released environment lock"
        );

        // ── Tear down previous deployments (outside the lock) ─────────
        // This runs after the lock is released so it doesn't block
        // subsequent deployments. Container teardown can be slow (10s
        // graceful stop per container) and doesn't need serialization —
        // the route table already points to the new deployment.
        if result.is_ok() {
            // This process's proxy confirmed the switch, but a separate
            // `temps proxy` process may not have reloaded yet: wait for it
            // before stopping the previous deployment's replicas it may still
            // route to. A timeout is logged (naming the lagging process) and
            // the teardown goes ahead with each container's grace period.
            crate::services::wait_for_separate_proxies(
                self.db.as_ref(),
                crate::services::PROXY_ROUTE_APPLY_TIMEOUT,
            )
            .await;
            self.cancel_previous_deployments(environment_id, deployment.created_at)
                .await;
        }

        result
    }

    /// Inner implementation of mark_complete, called with the advisory lock held.
    async fn mark_complete_inner(
        &self,
        context: &WorkflowContext,
        deployment: &deployments::Model,
        environment_id: i32,
        drain: Option<&workflow_drain::DrainGuard>,
    ) -> Result<MarkCompleteOutput, WorkflowError> {
        self.warn_about_active_workflows(deployment.project_id, environment_id)
            .await;

        // Update deployment with workflow outputs
        let mut active_deployment: deployments::ActiveModel = deployment.clone().into();

        // Extract image info from build job output
        if let Ok(Some(image_tag)) = context.get_output::<String>("build_image", "image_tag") {
            debug!("Setting deployment image_name to: {}", image_tag);
            active_deployment.image_name = Set(Some(image_tag));
        }

        // Extract static_dir_location from deploy_static or deploy_static_bundle job output
        let static_dir = context
            .get_output::<String>("deploy_static", "static_dir_location")
            .ok()
            .flatten()
            .or_else(|| {
                // Also check deploy_static_bundle for remote static deployments
                context
                    .get_output::<String>("deploy_static_bundle", "static_dir_location")
                    .ok()
                    .flatten()
            });

        if let Some(static_dir) = static_dir {
            debug!("Setting deployment static_dir_location to: {}", static_dir);
            self.log(format!("📁 Static files location: {}", static_dir))
                .await?;
            active_deployment.static_dir_location = Set(Some(static_dir));
        }

        // Extract container info from deploy job output and create deployment_container records
        // Try to get container_ids array first (for multi-replica deployments)
        let container_ids = match context.get_output::<Vec<String>>("deploy_container", "container_ids") {
            Ok(Some(ids)) => {
                info!("Got {} container_ids from deploy_container output", ids.len());
                Some(ids)
            }
            Ok(None) => {
                debug!("No container_ids array in deploy_container output, trying single container_id");
                None
            }
            Err(e) => {
                warn!("Failed to deserialize container_ids from deploy_container: {}. Trying single container_id fallback.", e);
                None
            }
        }
        .or_else(|| {
            // Fallback to single container_id for backward compatibility
            match context.get_output::<String>("deploy_container", "container_id") {
                Ok(Some(id)) => {
                    info!("Got single container_id from deploy_container output: {}", id);
                    Some(vec![id])
                }
                Ok(None) => {
                    warn!("No container_id found in deploy_container output either");
                    None
                }
                Err(e) => {
                    warn!("Failed to deserialize container_id from deploy_container: {}", e);
                    None
                }
            }
        });

        let host_ports = context
            .get_output::<Vec<u16>>("deploy_container", "host_ports")
            .ok()
            .flatten()
            .or_else(|| {
                // Fallback to single host_port for backward compatibility
                context
                    .get_output::<u16>("deploy_container", "host_port")
                    .ok()
                    .flatten()
                    .map(|port| vec![port])
            });

        if container_ids.is_none() {
            warn!(
                "No container_ids found in workflow context from deploy_container job. \
                 Container registration will be skipped. This means the Environments page \
                 will show 'No containers'. Check that deploy_container job set its outputs."
            );
            self.log(
                "WARNING: No container IDs found from deploy job — containers won't appear in UI"
                    .to_string(),
            )
            .await
            .ok();
        }

        let portless = context
            .get_output::<bool>("deploy_container", "portless")?
            .unwrap_or(false);
        let gate_health = context
            .get_output::<String>("deploy_container", "health_state")?
            .unwrap_or_else(|| "unknown".to_string());
        if let Some(container_ids) = container_ids {
            let now = chrono::Utc::now();
            let container_port = context
                .get_output::<i32>("deploy_container", "container_port")
                .ok()
                .flatten()
                .or(if portless { None } else { Some(8080) });

            // Compose-specific: per-container data arrays (set by DeployComposeJob)
            let service_names: Option<Vec<String>> = context
                .get_output("deploy_container", "service_names")
                .ok()
                .flatten();
            let container_names_list: Option<Vec<String>> = context
                .get_output("deploy_container", "container_names")
                .ok()
                .flatten();
            let container_ports_list: Option<Vec<i32>> = context
                .get_output("deploy_container", "container_ports")
                .ok()
                .flatten();
            let image_names_list: Option<Vec<String>> = context
                .get_output("deploy_container", "image_names")
                .ok()
                .flatten();
            let port_bindings_list: Option<Vec<deployment_containers::ContainerPortBindings>> =
                context
                    .get_output("deploy_container", "port_bindings")
                    .ok()
                    .flatten();

            // Create a deployment_container record for each container
            for (index, container_id) in container_ids.iter().enumerate() {
                // Use per-container name if available (compose), otherwise generate
                let container_name = container_names_list
                    .as_ref()
                    .and_then(|names| names.get(index).cloned())
                    .unwrap_or_else(|| {
                        if container_ids.len() > 1 {
                            context
                                .get_output::<String>("deploy_container", "container_name")
                                .ok()
                                .flatten()
                                .map(|name| format!("{}-{}", name, index + 1))
                                .unwrap_or_else(|| {
                                    format!("container-{}-{}", self.deployment_id, index + 1)
                                })
                        } else {
                            context
                                .get_output::<String>("deploy_container", "container_name")
                                .ok()
                                .flatten()
                                .unwrap_or_else(|| format!("container-{}", self.deployment_id))
                        }
                    });

                // Use per-container port if available (compose), otherwise use shared port
                let effective_port = container_ports_list
                    .as_ref()
                    .and_then(|ports| ports.get(index).copied())
                    .or(container_port);

                let host_port = host_ports
                    .as_ref()
                    .and_then(|ports| ports.get(index).map(|&p| p as i32));

                // Get node_id for this replica (from multi-node scheduler, if set)
                let node_ids = context
                    .get_output::<Vec<Option<i32>>>("deploy_container", "node_ids")
                    .ok()
                    .flatten();
                let node_id = node_ids
                    .as_ref()
                    .and_then(|ids| ids.get(index).cloned())
                    .flatten();

                // Get service_name for compose containers
                let service_name = service_names
                    .as_ref()
                    .and_then(|names| names.get(index).cloned());

                // Get per-container image name (compose) or fall back to deployment image
                let image_name = image_names_list
                    .as_ref()
                    .and_then(|names| names.get(index).cloned())
                    .or_else(|| match &active_deployment.image_name {
                        sea_orm::ActiveValue::Set(v) => v.clone(),
                        sea_orm::ActiveValue::Unchanged(v) => v.clone(),
                        _ => None,
                    });

                // Create deployment_container record
                let deployment_container = deployment_containers::ActiveModel {
                    deployment_id: Set(self.deployment_id),
                    container_id: Set(container_id.clone()),
                    container_name: Set(container_name.clone()),
                    container_port: Set(effective_port),
                    health_state: Set(gate_health.clone()),
                    health_checked_at: Set((gate_health != "unknown").then_some(now)),
                    health_detail: Set(None),
                    host_port: Set(if effective_port.is_some() {
                        host_port
                    } else {
                        None
                    }),
                    port_bindings: Set(port_bindings_list
                        .as_ref()
                        .and_then(|bindings| bindings.get(index).cloned())),
                    image_name: Set(image_name),
                    status: Set(Some("running".to_string())),
                    service_name: Set(service_name),
                    created_at: Set(now),
                    deployed_at: Set(now),
                    ready_at: Set(Some(now)),
                    deleted_at: Set(None),
                    node_id: Set(node_id),
                    ..Default::default()
                };

                deployment_container
                    .insert(self.db.as_ref())
                    .await
                    .map_err(|e| {
                        WorkflowError::JobExecutionFailed(format!(
                            "Failed to create deployment_container: {}",
                            e
                        ))
                    })?;

                info!(
                    "Created deployment_container record for container {} (replica {}/{})",
                    container_id,
                    index + 1,
                    container_ids.len()
                );
                self.log(format!(
                    "Container {} registered (replica {}/{})",
                    container_id,
                    index + 1,
                    container_ids.len()
                ))
                .await?;
            }
        }

        // Compose intentionally has no runtime-probe revision in this phase.
        if let Some(revision) = context
            .get_output::<crate::services::runtime_health::EffectiveProbeRevision>(
                "deploy_container",
                "runtime_health_revision",
            )?
        {
            crate::services::runtime_health::save_revision(
                self.db.as_ref(),
                deployment.project_id,
                environment_id,
                self.deployment_id,
                revision,
            )
            .await
            .map_err(|error| WorkflowError::JobExecutionFailed(error.to_string()))?;
        }

        // Hold the Compose snapshot until every completion gate has passed.
        // A cancelled, superseded, or publicly unusable deployment must never
        // overwrite the settings-page view of the last usable stack.
        let compose_services_snapshot = context
            .get_output::<Vec<temps_entities::preset::ComposeServiceSnapshot>>(
                "deploy_container",
                "compose_services",
            )
            .ok()
            .flatten();

        // ── Pre-flight: staleness check ──────────────────────────────────
        //
        // Before doing any work, verify this deployment hasn't been cancelled
        // (e.g. by cancel-on-supersede when a newer push arrived). This is a
        // safety net — the workflow executor also checks cancellation between
        // batches, but there is a window between the last batch completing and
        // mark_complete starting where a cancellation could have been set.
        let current_state = deployments::Entity::find_by_id(self.deployment_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to re-check deployment {} state: {}",
                    self.deployment_id, e
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Deployment {} disappeared during mark_complete",
                    self.deployment_id
                ))
            })?;

        if current_state.state == "cancelled" {
            info!(
                deployment_id = self.deployment_id,
                environment_id,
                reason = ?current_state.cancelled_reason,
                "Deployment was cancelled before mark_complete — aborting"
            );
            return Err(WorkflowError::JobExecutionFailed(format!(
                "Deployment {} was cancelled: {}",
                self.deployment_id,
                current_state
                    .cancelled_reason
                    .as_deref()
                    .unwrap_or("no reason")
            )));
        }

        // ── Phase 0: Persist routing inputs before flipping the route table ──
        //
        // load_routes() reads `deployments.static_dir_location` (and
        // `image_name`) to build the backend for an environment. Those fields
        // are otherwise only written in Phase 3's `active_deployment.update()`,
        // which runs AFTER current_deployment_id is flipped. For static
        // deployments that means the PG NOTIFY fires while static_dir_location
        // is still NULL, so the proxy builds a route with no static directory
        // and the folder isn't served until a later, unrelated route reload.
        //
        // Write the routing-relevant fields to the deployment row FIRST so the
        // route table sees a consistent record the moment the NOTIFY fires.
        self.persist_inputs_read_at_the_switch(&active_deployment)
            .await?;
        // What a registry image resolved to is read at the switch too: a
        // plugin's pin names it. Its tag may move later; this is the content
        // the deployment's containers were created from.
        if let Ok(Some(image_id)) = context.get_output::<String>("pull_external_image", "image_id")
        {
            self.record_pulled_image(&image_id).await?;
        }

        // ── Phase 1: Switch route table to the new deployment ────────────
        //
        // Subscribe to the queue BEFORE updating current_deployment_id so we
        // cannot miss the RouteTableUpdated notification that the PG trigger +
        // route listener will produce.
        let mut route_receiver = self.queue.subscribe();

        // Load environment (only if not soft-deleted)
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!("Failed to find environment: {}", e))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Environment {} not found or was deleted",
                    environment_id
                ))
            })?;

        // Resolve once and use the same path both for the completion gate and
        // the monitor update emitted after success. This keeps "completed"
        // aligned with what the dashboard will subsequently monitor.
        let health_check_path = deployment
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.health_check_path.clone())
            .or_else(|| {
                context.outputs.values().find_map(|job_outputs| {
                    job_outputs
                        .get("health_check_path")
                        .and_then(|value| serde_json::from_value::<String>(value.clone()).ok())
                })
            });

        // Find the last *successful* deployment for this environment so we can
        // roll back to it if the route-table update fails. We query for
        // "completed" or "deployed" state (both represent a deployment that was
        // fully live at some point), excluding the current deployment.
        let last_successful_deployment_id = Self::find_last_successful_deployment(
            self.db.as_ref(),
            environment_id,
            self.deployment_id,
        )
        .await;

        debug!(
            environment_id,
            current_deployment_id = ?environment.current_deployment_id,
            last_successful_deployment_id = ?last_successful_deployment_id,
            "Rollback target resolved for route-table timeout"
        );

        if let Some(drain) = drain {
            drain.check().await?;
        }
        if !self.promote_if_latest(self.deployment_id).await? {
            return Err(WorkflowError::JobExecutionFailed(format!(
                "Deployment {} was cancelled or superseded before route promotion",
                self.deployment_id
            )));
        }

        info!(
            "Environment {} current_deployment_id updated to {}",
            environment_id, self.deployment_id
        );

        // ── Phase 1.5: Request an in-process route reload ────────────────
        //
        // Publish ForceRouteReload on the shared broadcast queue so the
        // in-process RouteReloadSubscriber reloads the route table directly,
        // without depending on PostgreSQL LISTEN/NOTIFY. The NOTIFY path is
        // fire-and-forget: if the proxy's long-lived listener connection has
        // silently died (idle-timeout on a pooler, dropped socket, failover),
        // the trigger's notification is lost and the new route never goes live
        // until a manual reload. The broadcast queue has no DB connection in
        // its critical path, so this signal cannot be lost between deployments
        // in a single-node process. The DB UPDATE above still fires the PG
        // NOTIFY, which remains the propagation mechanism for remote worker
        // nodes that do not share this queue. We subscribed to the queue at the
        // top of `run` (before the UPDATE) so we cannot miss the resulting
        // RouteTableUpdated confirmation.
        if let Err(e) = self
            .queue
            .send(Job::ForceRouteReload(temps_core::ForceRouteReloadJob {
                environment_id: Some(environment_id),
                deployment_id: Some(self.deployment_id),
                request_id: None,
            }))
            .await
        {
            // Non-fatal: the PG NOTIFY path and the periodic fallback NOTIFY in
            // wait_for_route_ready can still drive the reload. Log and continue.
            warn!(
                "Failed to publish in-process ForceRouteReload for environment {} deployment {}: {} \
                 — falling back to PG NOTIFY",
                environment_id, self.deployment_id, e
            );
        }

        self.log(format!(
            "Environment {} now points to deployment {} — waiting for route table confirmation...",
            environment_id, self.deployment_id
        ))
        .await?;

        // ── Phase 2: Wait for route table confirmation ───────────────────
        //
        // The in-process ForceRouteReload (above) and/or the PG trigger on
        // environments.current_deployment_id drive a load_routes() in the
        // proxy, which on success publishes RouteTableUpdated to the queue with
        // environment_id + deployment_id. We wait here until we see the
        // matching event or timeout.
        const ROUTE_READY_TIMEOUT_SECS: u64 = 60;
        // A portless deployment still changes routing: the previous HTTP
        // routes must be withdrawn before any previous containers are stopped.
        // Successful reloads also confirm empty tables; no new route is required.
        let route_ready = Self::wait_for_route_ready(
            &mut route_receiver,
            self.db.as_ref(),
            environment_id,
            self.deployment_id,
            std::time::Duration::from_secs(ROUTE_READY_TIMEOUT_SECS),
        )
        .await;

        if let Err(ref reason) = route_ready {
            // ── Timeout / failure path ───────────────────────────────────
            //
            // The proxy did not confirm the route update in time. Revert
            // current_deployment_id so the proxy keeps serving the old
            // deployment. Do NOT tear down old containers. Mark this
            // deployment as failed.
            tracing::warn!(
                deployment_id = self.deployment_id,
                environment_id,
                "Route table confirmation timed out after {}s: {}",
                ROUTE_READY_TIMEOUT_SECS,
                reason
            );

            self.log(format!(
                "Route table confirmation timed out after {}s — reverting to last successful deployment ({:?})",
                ROUTE_READY_TIMEOUT_SECS,
                last_successful_deployment_id
            ))
            .await?;

            let failure_reason = format!("Route table confirmation failed: {reason}");
            self.reject_unusable_deployment(
                environment_id,
                last_successful_deployment_id,
                &failure_reason,
                false,
            )
            .await?;

            return Err(WorkflowError::JobExecutionFailed(format!(
                "Route table did not confirm new routes within {}s — deployment rolled back",
                ROUTE_READY_TIMEOUT_SECS
            )));
        }

        self.log(if portless {
            "Route table confirmed — previous HTTP routes withdrawn".to_string()
        } else {
            "Route table confirmed — new deployment is routable".to_string()
        })
        .await?;

        // ── Phase 2.5: Wait for every worker to apply the new generation ──
        //
        // The CP's local route table is updated, but the worker-side
        // proxy + DNS resolver each long-poll their own generation
        // counter from the CP. Until every active worker has ACKed
        // the new generation, a curl from a container *might* land on
        // a worker still proxying the previous backend set.
        //
        // We poll `node_route_state.applied_generation` and
        // `node_dns_state.applied_generation` until they catch up to the CP's
        // generations. A timeout is a failed completion gate: reporting green
        // while an active worker can still return a stale route/502 violates
        // the user-visible readiness contract.
        // Only gate on DNS-generation ACKs when cluster DNS is actually
        // enabled. When it's off (the default — see network_sync.rs's
        // ADR-024 comment), no node ever spawns a per-node resolver or its
        // sync client, so no node EVER writes a `node_dns_state` row. The
        // gate below requires exactly one row per active node, so without
        // this check it would wait for an ACK that can structurally never
        // arrive and revert every single deployment after the full timeout,
        // regardless of whether routing actually propagated fine.
        let cluster_dns_enabled = self
            .cluster_dns_enabled_or_reject(environment_id, last_successful_deployment_id)
            .await?;
        if !cluster_dns_enabled {
            self.log(
                "Cluster DNS is disabled — skipping the DNS-generation propagation check \
             (only route propagation is verified). Enable it under Settings > Nodes if \
             deployed containers need to resolve *.temps.local hostnames."
                    .to_string(),
            )
            .await
            .ok();
        }
        if let Err(reason) = Self::wait_for_worker_apply(
            self.db.as_ref(),
            std::time::Duration::from_secs(WORKER_APPLY_TIMEOUT_SECS),
            cluster_dns_enabled,
        )
        .await
        {
            tracing::error!(
                deployment_id = self.deployment_id,
                environment_id,
                "Worker propagation gate exceeded {WORKER_APPLY_TIMEOUT_SECS}s: {reason}"
            );
            self.log(format!(
            "Worker propagation incomplete after {WORKER_APPLY_TIMEOUT_SECS}s ({reason}) — reverting to the last usable deployment"
        ))
        .await?;
            let failure_reason = format!(
            "Worker route/DNS propagation did not complete within {WORKER_APPLY_TIMEOUT_SECS}s: {reason}"
        );
            self.reject_unusable_deployment(
                environment_id,
                last_successful_deployment_id,
                &failure_reason,
                false,
            )
            .await?;
            return Err(WorkflowError::JobExecutionFailed(format!(
                "{failure_reason} — deployment rolled back"
            )));
        } else {
            self.log("All workers acknowledged new route + DNS generations".to_string())
                .await?;
        }

        // ── Pre-completion staleness check ────────────────────────────────
        //
        // A concurrent rollback may have called stop_environment_containers
        // while we were waiting inside Phase 2 / Phase 2.5. That function
        // killed our containers AND atomically flipped our state to "stopped"
        // (CAS: only from "running") to signal supersession. If we let
        // Phase 3 write "completed" now, it would clobber that "stopped"
        // marker even though we were intentionally superseded. Detect that
        // here: re-read our state and abort cleanly when already "stopped".
        //
        // We do NOT call reject_unusable_deployment in this branch because
        // the rollback's own MarkDeploymentCompleteJob will set
        // env.current_deployment_id to the new rollback deployment once it
        // acquires this environment's lock (which we hold, and will release
        // momentarily when mark_complete_inner returns).
        let deployment_state_before_completion =
            deployments::Entity::find_by_id(self.deployment_id)
                .one(self.db.as_ref())
                .await
                .map_err(|e| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to re-check deployment {} state before completion: {}",
                        self.deployment_id, e
                    ))
                })?
                .ok_or_else(|| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Deployment {} disappeared before completion",
                        self.deployment_id
                    ))
                })?;

        if deployment_state_before_completion.state == "stopped" {
            // A concurrent rollback superseded this deployment while we were
            // propagating routes. The rollback already killed our containers
            // and marked us "stopped". Abort here — writing "completed" now
            // would wrongly clobber that marker. The rollback's own
            // MarkDeploymentCompleteJob will fix up env.current_deployment_id
            // once it acquires this lock.
            info!(
                deployment_id = self.deployment_id,
                environment_id,
                "Deployment was superseded by a concurrent rollback during route \
                 propagation — aborting completion cleanly (state: stopped)"
            );
            self.log(
                "Deployment superseded by a concurrent rollback — aborting \
                 completion; state already set to 'stopped'"
                    .to_string(),
            )
            .await
            .ok();
            return Err(WorkflowError::JobExecutionFailed(format!(
                "Deployment {} was superseded by a concurrent rollback \
                 (state: stopped) — completion aborted",
                self.deployment_id
            )));
        }

        // Wake sleeping environments and prove the resulting route generation
        // is live everywhere before committing this deployment as completed.
        // A sleeping-state update changes route membership, so the earlier
        // route/worker barrier is no longer sufficient after this write.
        let wake_time = chrono::Utc::now();
        let sleeping_reset = environments::Entity::update_many()
            .col_expr(
                environments::Column::Sleeping,
                sea_orm::sea_query::Expr::value(false),
            )
            .col_expr(
                environments::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(wake_time),
            )
            .filter(environments::Column::Id.eq(environment_id))
            .filter(environments::Column::Sleeping.eq(true))
            .exec(self.db.as_ref())
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to reset sleeping state for environment {environment_id}: {error}"
                ))
            })?;
        if sleeping_reset.rows_affected > 0 {
            let wake_result: Result<(), String> = async {
                self.queue
                    .send(Job::ForceRouteReload(temps_core::ForceRouteReloadJob {
                        environment_id: Some(environment_id),
                        deployment_id: Some(self.deployment_id),
                        request_id: None,
                    }))
                    .await
                    .map_err(|error| format!("requesting route reload: {error}"))?;
                Self::wait_for_route_ready(
                    &mut route_receiver,
                    self.db.as_ref(),
                    environment_id,
                    self.deployment_id,
                    std::time::Duration::from_secs(ROUTE_READY_TIMEOUT_SECS),
                )
                .await
                .map_err(|error| format!("confirming control-plane route: {error}"))?;
                Self::wait_for_worker_apply(
                    self.db.as_ref(),
                    std::time::Duration::from_secs(WORKER_APPLY_TIMEOUT_SECS),
                    cluster_dns_enabled,
                )
                .await
                .map_err(|error| format!("confirming worker routes: {error}"))?;
                Ok(())
            }
            .await;
            if let Err(error) = wake_result {
                let failure_reason = format!(
                    "Route propagation failed after waking environment {environment_id}: {error}"
                );
                self.reject_unusable_deployment(
                    environment_id,
                    last_successful_deployment_id,
                    &failure_reason,
                    true,
                )
                .await?;
                return Err(WorkflowError::JobExecutionFailed(failure_reason));
            }
            info!(
                "Reset sleeping state and confirmed routes for environment {}",
                environment_id
            );
        }

        // ── Phase 3: Mark deployment as completed ────────────────────────
        let now = chrono::Utc::now();
        if !self
            .finalize_if_current_and_latest(self.deployment_id, now)
            .await?
        {
            return Err(WorkflowError::JobExecutionFailed(format!(
                "Deployment {} was cancelled or superseded before completion",
                self.deployment_id
            )));
        }

        // Compose-specific: refresh the settings-page checklist only after the
        // deployment is completed. The atomic JSONB update changes only
        // composeServices and checks that this deployment is still selected,
        // so concurrent edits to ports/override/exclusions are preserved.
        if let Some(compose_services) = compose_services_snapshot {
            if let Err(error) = self
                .persist_compose_services(deployment.project_id, environment_id, compose_services)
                .await
            {
                warn!(
                    project_id = deployment.project_id,
                    deployment_id = self.deployment_id,
                    error = %error,
                    "Failed to persist compose service list onto project preset_config"
                );
            }
        }

        info!("Deployment {} marked as complete", self.deployment_id);
        self.log(format!(
            "Deployment {} status updated to Completed",
            self.deployment_id
        ))
        .await?;

        // Update project's last_deployment timestamp
        let project = projects::Entity::find_by_id(deployment.project_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| {
                WorkflowError::JobExecutionFailed(format!("Failed to find project: {}", e))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Project {} not found",
                    deployment.project_id
                ))
            })?;

        let mut active_project: projects::ActiveModel = project.into();
        active_project.last_deployment = Set(Some(now));

        active_project.update(self.db.as_ref()).await.map_err(|e| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to update project last_deployment: {}",
                e
            ))
        })?;

        info!(
            "Project {} last_deployment updated to {}",
            deployment.project_id, now
        );

        self.log("Deployment is now LIVE and ready for traffic!".to_string())
            .await?;
        if !portless {
            self.warn_when_unreachable(deployment.project_id, environment_id)
                .await;
        }
        if temps_address_warning::runs_a_container_here(context) {
            self.warn_when_temps_is_unreachable_from_the_app().await;
        }

        // ── Phase 4: Emit DeploymentSucceeded event ──────────────────────
        // Get deployment URL from environment: prefer custom host, fall back to preview domain.
        // Use the scheme from external_url so HTTP-only installs (sslip.io quick/local
        // modes) don't emit dead https:// links for custom-host environments.
        let url = if portless {
            None
        } else if !environment.host.is_empty() {
            let scheme = if let Some(ref cs) = self.config_service {
                cs.get_url_scheme()
                    .await
                    .unwrap_or_else(|_| "https".to_string())
            } else {
                "https".to_string()
            };
            Some(format!("{}://{}", scheme, environment.host))
        } else if !environment.subdomain.is_empty() {
            // No custom host set — construct URL from preview domain
            if let Some(ref config_service) = self.config_service {
                match config_service
                    .get_deployment_url_by_slug(&environment.subdomain)
                    .await
                {
                    Ok(preview_url) => Some(preview_url),
                    Err(e) => {
                        debug!(
                            "Failed to construct preview domain URL for environment {}: {}",
                            environment_id, e
                        );
                        None
                    }
                }
            } else {
                debug!(
                    "No config_service available to construct preview URL for environment {}",
                    environment_id
                );
                None
            }
        } else {
            None
        };

        let event = Job::DeploymentSucceeded(temps_core::DeploymentSucceededJob {
            deployment_id: self.deployment_id,
            project_id: deployment.project_id,
            environment_id,
            environment_name: environment.name.clone(),
            commit_sha: deployment.commit_sha.clone(),
            url,
            health_check_path,
        });

        if let Err(e) = self.queue.send(event).await {
            self.log(format!("Failed to send DeploymentSucceeded event: {}", e))
                .await?;
        } else {
            debug!(
                "Sent DeploymentSucceeded event for deployment {}",
                self.deployment_id
            );
        }

        Ok(MarkCompleteOutput {
            completed_at: now,
            environment_id,
        })
    }

    /// Overwrite `preset_config.composeServices` with the service list from
    /// the deploy that just completed. A no-op if the project isn't (or is
    /// no longer) a docker-compose project, or if the list is unchanged.
    async fn persist_compose_services(
        &self,
        project_id: i32,
        environment_id: i32,
        compose_services: Vec<temps_entities::preset::ComposeServiceSnapshot>,
    ) -> Result<(), WorkflowError> {
        let snapshot = serde_json::to_value(compose_services).map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to serialize compose service snapshot for project {project_id}: {error}"
            ))
        })?;

        let backend = self.db.as_ref().get_database_backend();
        self.db
            .as_ref()
            .execute(Statement::from_sql_and_values(
                backend,
                r#"
UPDATE projects AS project
SET preset_config = jsonb_set(project.preset_config, '{composeServices}', $1, true)
WHERE project.id = $2
  AND project.preset_config->>'preset' = 'docker-compose'
  AND EXISTS (
      SELECT 1
      FROM environments AS environment
      WHERE environment.id = $3
        AND environment.project_id = project.id
        AND environment.current_deployment_id = $4
  )
"#,
                [
                    snapshot.into(),
                    project_id.into(),
                    environment_id.into(),
                    self.deployment_id.into(),
                ],
            ))
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to atomically persist compose service snapshot for project {project_id}, environment {environment_id}, deployment {}: {error}",
                    self.deployment_id
                ))
            })?;
        Ok(())
    }

    /// Wait for the route table to reflect the new deployment.
    ///
    /// Uses a two-pronged approach:
    ///   1. Listen for `RouteTableUpdated` broadcast events matching our environment.
    ///      We match on environment_id only (not deployment_id) because with concurrent
    ///      deployments the NOTIFY payload may carry a different deployment_id than ours
    ///      even though load_routes() has already picked up our change.
    ///   2. Periodically send `ForceRouteReload` requests as a fallback in case the
    ///      PG LISTEN notification was lost (e.g. during the 5-second reconnection
    ///      window in ProjectChangeListener).
    ///
    /// IMPORTANT: We do NOT poll the database to confirm the route. The DB row
    /// `environments.current_deployment_id` was already written by us before this
    /// function is called, so checking it would always return true — a tautology
    /// that tells us nothing about whether the proxy's in-memory route table has
    /// actually loaded the new deployment. Only a `RouteTableUpdated` event from
    /// the route listener confirms the proxy is ready to serve traffic.
    ///
    /// After the event fires, we verify against the database that the environment
    /// still points to our deployment_id (it could have been superseded by a
    /// concurrent deployment).
    pub(crate) async fn wait_for_route_ready(
        receiver: &mut Box<dyn JobReceiver>,
        db: &DbConnection,
        environment_id: i32,
        deployment_id: i32,
        timeout: std::time::Duration,
    ) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + timeout;
        // Request a forced route reload every 5 seconds as a fallback for lost
        // NOTIFY messages. Unlike the old DB poll, this triggers an actual
        // load_routes() in the proxy, which will publish RouteTableUpdated if
        // our route is now present.
        const RELOAD_REQUEST_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
        let mut next_reload_request = tokio::time::Instant::now() + RELOAD_REQUEST_INTERVAL;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err("Timed out waiting for route table update".to_string());
            }

            // Periodically request a forced route reload as a fallback.
            // This handles the case where the PG NOTIFY was lost (e.g. during
            // listener reconnection). The reload will cause a RouteTableUpdated
            // event to be published, which we'll pick up in the recv() below.
            if tokio::time::Instant::now() >= next_reload_request {
                next_reload_request = tokio::time::Instant::now() + RELOAD_REQUEST_INTERVAL;
                debug!(
                    "Requesting forced route reload as fallback (environment={}, deployment={})",
                    environment_id, deployment_id
                );
                // Send a NOTIFY directly via the DB connection to trigger the
                // route listener, simulating the PG trigger that may have been missed.
                let notify_payload = serde_json::json!({
                    "action": "ENVIRONMENT_UPDATE",
                    "environment_id": environment_id,
                    "project_id": 0,
                    "deployment_id": deployment_id,
                    "timestamp": chrono::Utc::now().to_rfc3339()
                });
                // Use a bound parameter for the payload to avoid any risk of SQL
                // injection if a user-controlled field (e.g. project name, branch)
                // is ever added to notify_payload upstream. The channel name is a
                // hardcoded string literal and cannot be parameterised in libpq.
                if let Err(e) = db
                    .execute(sea_orm::Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Postgres,
                        "SELECT pg_notify('project_route_change', $1)",
                        [notify_payload.to_string().into()],
                    ))
                    .await
                {
                    warn!(
                        "Failed to send fallback NOTIFY for environment {}: {}",
                        environment_id, e
                    );
                }
            }

            let wait_until = deadline.min(next_reload_request);

            match tokio::time::timeout_at(wait_until, receiver.recv()).await {
                Ok(Ok(Job::RouteTableUpdated(ref update)))
                    if update.environment_id == Some(environment_id) =>
                {
                    debug!(
                        "Route table event for environment {} (event deployment_id={:?}, \
                         our deployment_id={}, {} routes) — verifying DB state",
                        environment_id, update.deployment_id, deployment_id, update.route_count
                    );
                    // Verify the environment actually points to our deployment
                    match Self::verify_environment_deployment(db, environment_id, deployment_id)
                        .await
                    {
                        Ok(true) => {
                            info!(
                                "Route confirmed via RouteTableUpdated event for environment {} deployment {}",
                                environment_id, deployment_id
                            );
                            return Ok(());
                        }
                        Ok(false) => {
                            // Environment was overwritten by a concurrent deployment.
                            return Err(format!(
                                "Environment {} no longer points to deployment {} \
                                 — superseded by another deployment",
                                environment_id, deployment_id
                            ));
                        }
                        Err(e) => {
                            // Do NOT optimistically confirm: a transient DB error
                            // here, combined with a concurrent superseding deploy,
                            // could mark this deployment complete (and tear down
                            // the previous containers) while the proxy actually
                            // serves a different deployment's routes. Keep waiting;
                            // the loop will retry verification on the next event or
                            // eventually time out and revert to the last good
                            // deployment — the safe outcome.
                            warn!(
                                "DB verification failed after route event for environment {} deployment {}: {} \
                                 — not confirming, will retry until next event or timeout",
                                environment_id, deployment_id, e
                            );
                            continue;
                        }
                    }
                }
                Ok(Ok(Job::RouteTableUpdated(ref update))) if update.environment_id.is_none() => {
                    // Periodic sync or generic route reload — environment_id is None.
                    // Still worth checking if our route is now live.
                    debug!(
                        "Generic RouteTableUpdated event ({} routes) — checking DB for environment {} deployment {}",
                        update.route_count, environment_id, deployment_id
                    );
                    match Self::verify_environment_deployment(db, environment_id, deployment_id)
                        .await
                    {
                        Ok(true) => {
                            info!(
                                "Route confirmed via periodic sync for environment {} deployment {}",
                                environment_id, deployment_id
                            );
                            return Ok(());
                        }
                        Ok(false) => {
                            // Not yet — keep waiting
                            continue;
                        }
                        Err(e) => {
                            warn!("DB verification failed after generic event: {} — continuing to wait", e);
                            continue;
                        }
                    }
                }
                Ok(Ok(_)) => {
                    // Different job type — keep waiting
                    continue;
                }
                Ok(Err(e)) => {
                    // Broadcast receiver lagged — messages were dropped but the channel
                    // is still alive. Log and continue; the periodic reload or fallback
                    // NOTIFY will produce a fresh event we can catch.
                    warn!(
                        "Queue receiver lagged while waiting for route confirmation (environment={}, deployment={}): {}",
                        environment_id, deployment_id, e
                    );
                    continue;
                }
                Err(_) => {
                    // timeout_at expired — loop back to check deadline and request reload
                }
            }
        }
    }

    /// Wait until every active worker node has applied both the
    /// CP's current route-table generation and the current DNS
    /// generation.
    ///
    /// This is the worker-side half of the consistency barrier — the
    /// CP-side half is `wait_for_route_ready` above (which only proves
    /// the CP's *own* route table reflects the change). Without this
    /// barrier, "completed" can fire while one or more workers still
    /// proxy to the previous backend set, producing transient 502s
    /// for clients that read "completed" and immediately curl the URL.
    ///
    /// The check is exact for both layers: we read the CP's durable
    /// `route_generation.current` and `dns_generation.current` and
    /// require every active node's
    /// `node_route_state.applied_generation` and
    /// `node_dns_state.applied_generation` to meet or exceed them.
    ///
    /// Only `nodes.status = 'active'` rows are gated — offline nodes
    /// aren't serving traffic so we don't block on them.
    pub(crate) async fn wait_for_worker_apply(
        db: &DbConnection,
        timeout: std::time::Duration,
        cluster_dns_enabled: bool,
    ) -> Result<(), String> {
        use sea_orm::{FromQueryResult, Statement};
        use temps_entities::{node_dns_state, node_route_state, nodes};

        #[derive(FromQueryResult)]
        struct Gen {
            current: Option<i64>,
        }
        // `table` is always a &'static str supplied by the two call-sites below
        // ("route_generation", "dns_generation") — never user-supplied input.
        // Statement::from_string is therefore safe here; no bound parameter is
        // needed because the identifier cannot be parameterised in PostgreSQL.
        let load_singleton = |table: &'static str| async move {
            let row = Gen::find_by_statement(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT current FROM {table} WHERE id = 1"),
            ))
            .one(db)
            .await
            .map_err(|error| format!("reading {table} generation: {error}"))?
            .ok_or_else(|| format!("missing {table} singleton row (id=1)"))?;
            row.current
                .ok_or_else(|| format!("missing {table}.current generation (id=1)"))
        };
        let route_gen: i64 = load_singleton("route_generation").await?;
        let dns_gen: i64 = if cluster_dns_enabled {
            load_singleton("dns_generation").await?
        } else {
            0
        };

        let active_nodes: Vec<i32> = nodes::Entity::find()
            .select_only()
            .column(nodes::Column::Id)
            .filter(nodes::Column::Status.eq("active"))
            .into_tuple::<i32>()
            .all(db)
            .await
            .map_err(|e| format!("listing active nodes: {e}"))?;

        if active_nodes.is_empty() {
            return Ok(());
        }

        // Only nodes whose last heartbeat reports a running, answering
        // resolver can ACK a DNS generation. A node without one (an old
        // agent, port 53 taken) serves its containers through Docker's
        // embedded DNS, so waiting on it would roll back every deployment
        // without making anything resolve.
        let dns_nodes: Vec<i32> = if cluster_dns_enabled {
            nodes::Entity::find()
                .select_only()
                .column(nodes::Column::Id)
                .filter(nodes::Column::Id.is_in(active_nodes.clone()))
                .filter(nodes::Column::DnsResolverRunning.eq(true))
                .into_tuple::<i32>()
                .all(db)
                .await
                .map_err(|e| format!("listing nodes with a running DNS resolver: {e}"))?
        } else {
            Vec::new()
        };
        if cluster_dns_enabled && dns_nodes.len() < active_nodes.len() {
            warn!(
                active_nodes = active_nodes.len(),
                resolver_nodes = dns_nodes.len(),
                "not waiting for DNS ACKs from active nodes whose resolver is not running; \
                 their containers use Docker's embedded DNS"
            );
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));

        loop {
            interval.tick().await;

            let route_states = node_route_state::Entity::find()
                .filter(node_route_state::Column::NodeId.is_in(active_nodes.clone()))
                .all(db)
                .await
                .map_err(|e| format!("reading node_route_state: {e}"))?;

            let route_ok = route_states.len() == active_nodes.len()
                && route_states
                    .iter()
                    .all(|s| s.applied_generation >= route_gen);
            // No node runs a DNS resolver/sync client when cluster DNS is
            // disabled, so no node ever ACKs a DNS generation — nothing to
            // wait for.
            let dns_states = if cluster_dns_enabled && !dns_nodes.is_empty() {
                node_dns_state::Entity::find()
                    .filter(node_dns_state::Column::NodeId.is_in(dns_nodes.clone()))
                    .all(db)
                    .await
                    .map_err(|e| format!("reading node_dns_state: {e}"))?
            } else {
                Vec::new()
            };
            let dns_ok = !cluster_dns_enabled
                || (dns_states.len() == dns_nodes.len()
                    && dns_states.iter().all(|s| s.applied_generation >= dns_gen));

            if route_ok && dns_ok {
                return Ok(());
            }

            if tokio::time::Instant::now() >= deadline {
                let mut reason = format!(
                    "timed out waiting for {} node(s) to ACK (target route_gen={route_gen}, dns_gen={dns_gen})",
                    active_nodes.len(),
                );
                if !route_ok {
                    let lagging = active_nodes.len() - route_states.len()
                        + route_states
                            .iter()
                            .filter(|s| s.applied_generation < route_gen)
                            .count();
                    reason.push_str(&format!(" — {lagging} node(s) behind on route_gen"));
                    // Name a bounded number of them; the rest are counted.
                    let (named, unnamed) =
                        lagging_route_node_ids(&active_nodes, &route_states, route_gen);
                    let names: Vec<(i32, String)> = nodes::Entity::find()
                        .select_only()
                        .column(nodes::Column::Id)
                        .column(nodes::Column::Name)
                        .filter(nodes::Column::Id.is_in(named))
                        .order_by_asc(nodes::Column::Id)
                        .into_tuple()
                        .all(db)
                        .await
                        .map_err(|e| format!("naming lagging nodes: {e}"))?;
                    let mut details = describe_lagging_route_nodes(
                        &names,
                        &route_states,
                        route_gen,
                        chrono::Utc::now(),
                    );
                    if unnamed > 0 {
                        details.push(format!("and {unnamed} more"));
                    }
                    if !details.is_empty() {
                        reason.push_str(&format!(
                            " ({}). Check that `temps agent` is running on each lagging node and \
                             can reach the control plane, then redeploy",
                            details.join("; ")
                        ));
                    }
                }
                if cluster_dns_enabled && !dns_ok {
                    let never_acked = dns_nodes.len() - dns_states.len();
                    if never_acked > 0 {
                        reason.push_str(&format!(
                            " — {never_acked} node(s) report a running DNS resolver but have \
                             never ACKed a DNS generation. Check that their resolver can reach \
                             the control plane's DNS sync endpoint (`temps agent` logs on each \
                             node), then redeploy."
                        ));
                    } else {
                        let lagging = dns_states
                            .iter()
                            .filter(|s| s.applied_generation < dns_gen)
                            .count();
                        reason.push_str(&format!(" — {lagging} node(s) behind on dns_gen"));
                    }
                }
                return Err(reason);
            }
        }
    }

    async fn cluster_dns_enabled(&self) -> Result<bool, WorkflowError> {
        let config_service = self.config_service.as_ref().ok_or_else(|| {
            WorkflowError::JobExecutionFailed(
                "Cannot verify worker DNS propagation because ConfigService is not configured"
                    .to_string(),
            )
        })?;
        config_service
            .get_settings()
            .await
            .map(|settings| settings.cluster_dns.enabled)
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to load cluster DNS settings before worker propagation gate: {error}"
                ))
            })
    }

    /// Load the DNS propagation policy after route promotion. A configuration
    /// error at this point is a failed readiness gate, so restore the previous
    /// usable route with the same compare-and-swap protection as worker ACK
    /// failures before returning the error to the workflow.
    async fn cluster_dns_enabled_or_reject(
        &self,
        environment_id: i32,
        last_successful_deployment_id: Option<i32>,
    ) -> Result<bool, WorkflowError> {
        match self.cluster_dns_enabled().await {
            Ok(enabled) => Ok(enabled),
            Err(error) => {
                let reason =
                    format!("Cluster DNS propagation gate could not be evaluated: {error}");
                self.reject_unusable_deployment(
                    environment_id,
                    last_successful_deployment_id,
                    &reason,
                    false,
                )
                .await?;
                Err(WorkflowError::JobExecutionFailed(format!(
                    "{reason} — deployment rolled back"
                )))
            }
        }
    }

    /// Check whether the environment's current_deployment_id matches what we expect.
    /// Returns true if the environment points to our deployment_id.
    async fn verify_environment_deployment(
        db: &DbConnection,
        environment_id: i32,
        expected_deployment_id: i32,
    ) -> Result<bool, sea_orm::DbErr> {
        let env = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::DeletedAt.is_null())
            .one(db)
            .await?;
        match env {
            Some(env) => Ok(env.current_deployment_id == Some(expected_deployment_id)),
            None => Ok(false),
        }
    }

    async fn newer_deployment_id(
        transaction: &sea_orm::DatabaseTransaction,
        deployment: &deployments::Model,
    ) -> Result<Option<i32>, sea_orm::DbErr> {
        deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(deployment.environment_id))
            .filter(
                Condition::any()
                    .add(deployments::Column::CreatedAt.gt(deployment.created_at))
                    .add(
                        Condition::all()
                            .add(deployments::Column::CreatedAt.eq(deployment.created_at))
                            .add(deployments::Column::Id.gt(deployment.id)),
                    ),
            )
            // A Git deployment that was refused, because only an instance
            // administrator may deploy the project or nobody approved it, is
            // recorded as a deployment marked refused. It never ran, so it
            // must not stop one that was allowed from taking the route. Any
            // other newer deployment, failed or not, still counts.
            .filter(sea_orm::sea_query::Expr::cust(
                crate::services::job_processor::not_refused_sql(),
            ))
            // Nor does a source upload kept as failed because it could not
            // be planned or queued: it never started either.
            .filter(sea_orm::sea_query::Expr::cust(
                crate::services::uploaded_source::not_never_started_sql(),
            ))
            .order_by_desc(deployments::Column::CreatedAt)
            .order_by_desc(deployments::Column::Id)
            .one(transaction)
            .await
            .map(|deployment| deployment.map(|deployment| deployment.id))
    }

    /// Atomically select this deployment for routing only if it is still the
    /// newest running generation. Creation paths lock the same environment row,
    /// so either the newer deployment commits first and wins, or it waits and
    /// cancels this generation immediately after this transaction commits.
    async fn promote_if_latest(&self, deployment_id: i32) -> Result<bool, WorkflowError> {
        let candidate = deployments::Entity::find_by_id(deployment_id)
            .one(self.db.as_ref())
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to load deployment {deployment_id} before promotion: {error}"
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Deployment {deployment_id} disappeared before promotion"
                ))
            })?;
        let transaction = self.db.begin().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to begin promotion transaction for deployment {deployment_id}: {error}"
            ))
        })?;
        let environment = environments::Entity::find_by_id(candidate.environment_id)
            .filter(environments::Column::DeletedAt.is_null())
            .lock(sea_orm::sea_query::LockType::Update)
            .one(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to lock environment {} for deployment {deployment_id} promotion: {error}",
                    candidate.environment_id
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Environment {} was deleted before deployment {deployment_id} promotion",
                    candidate.environment_id
                ))
            })?;
        let deployment = deployments::Entity::find_by_id(deployment_id)
            .lock(sea_orm::sea_query::LockType::Update)
            .one(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to lock deployment {deployment_id} for promotion: {error}"
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Deployment {deployment_id} disappeared before promotion"
                ))
            })?;
        let newer_deployment_id = Self::newer_deployment_id(&transaction, &deployment)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to check newer deployments before promoting deployment {deployment_id}: {error}"
                ))
            })?;

        if deployment.state != "running" || newer_deployment_id.is_some() {
            if deployment.state == "running" && newer_deployment_id.is_some() {
                deployments::Entity::update_many()
                    .col_expr(deployments::Column::State, Expr::value("stopped"))
                    .col_expr(
                        deployments::Column::CancelledReason,
                        Expr::value("Superseded by a newer deployment before route promotion"),
                    )
                    .col_expr(
                        deployments::Column::FinishedAt,
                        Expr::value(chrono::Utc::now()),
                    )
                    .col_expr(
                        deployments::Column::UpdatedAt,
                        Expr::value(chrono::Utc::now()),
                    )
                    .filter(deployments::Column::Id.eq(deployment_id))
                    .filter(deployments::Column::State.eq("running"))
                    .exec(&transaction)
                    .await
                    .map_err(|error| {
                        WorkflowError::JobExecutionFailed(format!(
                            "Failed to stop superseded deployment {deployment_id}: {error}"
                        ))
                    })?;
            }
            transaction.commit().await.map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to finish rejected promotion for deployment {deployment_id}: {error}"
                ))
            })?;
            info!(
                deployment_id,
                environment_id = deployment.environment_id,
                state = %deployment.state,
                newer_deployment_id = ?newer_deployment_id,
                "Deployment promotion rejected by generation fence"
            );
            return Ok(false);
        }

        let mut active_environment: environments::ActiveModel = environment.into();
        active_environment.current_deployment_id = Set(Some(deployment_id));
        active_environment
            .update(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to promote deployment {deployment_id} onto environment {}: {error}",
                    deployment.environment_id
                ))
            })?;
        transaction.commit().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to commit promotion for deployment {deployment_id}: {error}"
            ))
        })?;
        Ok(true)
    }

    /// Final completion compare-and-swap. The deployment must still be running
    /// and selected by the environment. A newer generation may be building in
    /// parallel and can promote itself once it is ready.
    async fn finalize_if_current_and_latest(
        &self,
        deployment_id: i32,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, WorkflowError> {
        let candidate = deployments::Entity::find_by_id(deployment_id)
            .one(self.db.as_ref())
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to load deployment {deployment_id} before completion: {error}"
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Deployment {deployment_id} disappeared before completion"
                ))
            })?;
        let transaction = self.db.begin().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to begin completion transaction for deployment {deployment_id}: {error}"
            ))
        })?;
        let environment = environments::Entity::find_by_id(candidate.environment_id)
            .filter(environments::Column::DeletedAt.is_null())
            .lock(sea_orm::sea_query::LockType::Update)
            .one(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to lock environment {} while completing deployment {deployment_id}: {error}",
                    candidate.environment_id
                ))
            })?;
        let deployment = deployments::Entity::find_by_id(deployment_id)
            .lock(sea_orm::sea_query::LockType::Update)
            .one(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to lock deployment {deployment_id} for completion: {error}"
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Deployment {deployment_id} disappeared before completion"
                ))
            })?;
        let current_deployment_id =
            environment.and_then(|environment| environment.current_deployment_id);
        if deployment.state != "running" || current_deployment_id != Some(deployment_id) {
            transaction.commit().await.map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to finish rejected completion for deployment {deployment_id}: {error}"
                ))
            })?;
            info!(
                deployment_id,
                environment_id = deployment.environment_id,
                state = %deployment.state,
                current_deployment_id = ?current_deployment_id,
                "Deployment completion rejected by compare-and-swap fence"
            );
            return Ok(false);
        }

        let updated = deployments::Entity::update_many()
            .col_expr(deployments::Column::State, Expr::value("completed"))
            .col_expr(deployments::Column::ReadyAt, Expr::value(now))
            .col_expr(deployments::Column::FinishedAt, Expr::value(now))
            .col_expr(deployments::Column::UpdatedAt, Expr::value(now))
            .filter(deployments::Column::Id.eq(deployment_id))
            .filter(deployments::Column::State.eq("running"))
            .exec(&transaction)
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to complete deployment {deployment_id} with compare-and-swap: {error}"
                ))
            })?;
        transaction.commit().await.map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Failed to commit completion for deployment {deployment_id}: {error}"
            ))
        })?;
        Ok(updated.rows_affected == 1)
    }

    /// Find the last deployment for the given environment that reached a
    /// successful state ("completed" or "deployed"), excluding the deployment
    /// we are currently trying to mark complete. Returns `None` if there is no
    /// previous successful deployment (e.g. first-ever deploy for this env).
    async fn find_last_successful_deployment(
        db: &DbConnection,
        environment_id: i32,
        exclude_deployment_id: i32,
    ) -> Option<i32> {
        match deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(deployments::Column::Id.ne(exclude_deployment_id))
            .filter(deployments::Column::State.is_in(vec!["completed", "deployed"]))
            .order_by_desc(deployments::Column::FinishedAt)
            .one(db)
            .await
        {
            Ok(Some(deployment)) => {
                debug!(
                    "Last successful deployment for environment {}: {} (state: {}, finished: {:?})",
                    environment_id, deployment.id, deployment.state, deployment.finished_at
                );
                Some(deployment.id)
            }
            Ok(None) => {
                debug!(
                    "No previous successful deployment found for environment {}",
                    environment_id
                );
                None
            }
            Err(e) => {
                tracing::error!(
                    "Failed to query last successful deployment for environment {}: {}",
                    environment_id,
                    e
                );
                // Fall back to None rather than crashing — this means the
                // environment will have no current_deployment_id, which is safer
                // than pointing at a broken deployment.
                None
            }
        }
    }

    /// Create a `RemoteNodeDeployer` for a given node_id by looking up the
    /// node's address and decrypting its token.
    async fn get_remote_deployer(
        &self,
        node_id: i32,
    ) -> Result<Arc<dyn temps_deployer::ContainerDeployer>, String> {
        let node = nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| format!("DB error looking up node {}: {}", node_id, e))?
            .ok_or_else(|| format!("Node {} not found in database", node_id))?;

        let encrypted_token = node.token_encrypted.clone().ok_or_else(|| {
            format!(
                "Node '{}' (id={}) has no encrypted token",
                node.name, node_id
            )
        })?;

        let decrypted_bytes = self
            .encryption_service
            .decrypt(&encrypted_token)
            .map_err(|e| format!("Failed to decrypt token for node '{}': {}", node.name, e))?;

        let token = String::from_utf8(decrypted_bytes).map_err(|e| {
            format!(
                "Decrypted token for node '{}' is not valid UTF-8: {}",
                node.name, e
            )
        })?;

        // Use mutual TLS for https:// nodes when the cluster CA deps are wired
        // (ADR-020 WS-2.1); otherwise plain HTTP.
        let remote: Arc<dyn temps_deployer::ContainerDeployer> =
            if let Some(ref cs) = self.config_service {
                Arc::new(
                    crate::cluster_ca::build_node_deployer(
                        &node,
                        token,
                        cs.as_ref(),
                        self.encryption_service.as_ref(),
                    )
                    .await
                    .map_err(|e| {
                        format!(
                            "Failed to create remote deployer for node '{}': {}",
                            node.name, e
                        )
                    })?,
                )
            } else {
                Arc::new(
                    temps_deployer::remote::RemoteNodeDeployer::new(
                        node.address.clone(),
                        token,
                        node.name.clone(),
                    )
                    .map(|remote| remote.with_sealing(node.request_sealing()))
                    .map_err(|e| {
                        format!(
                            "Failed to create remote deployer for node '{}': {}",
                            node.name, e
                        )
                    })?,
                )
            };

        Ok(remote)
    }

    /// Capture a container's logs to durable storage before it is torn down.
    ///
    /// Runtime logs are otherwise only available live from Docker; once the
    /// container is removed they are gone. We dump them to a plain-text file
    /// under the data dir (via `LogService`) and record a
    /// `deployment_container_logs` row so users can read the logs of a
    /// superseded container (e.g. "web-2") days later.
    ///
    /// Best-effort: any failure is logged and swallowed — capturing logs must
    /// never block or fail a deployment teardown.
    async fn capture_container_logs(
        &self,
        deployer: &Arc<dyn temps_deployer::ContainerDeployer>,
        container: &deployment_containers::Model,
        project_id: i32,
        environment_id: i32,
    ) {
        // Tail cap: a single dump is bounded so a runaway log can't fill the
        // disk. We keep the last MAX_BYTES and flag the row as truncated.
        const MAX_BYTES: usize = 8 * 1024 * 1024; // 8 MiB

        let Some(log_service) = self.log_service.as_ref() else {
            debug!(
                "No log service configured; skipping log capture for container {}",
                container.container_id
            );
            return;
        };

        // Pull the full logs from the (still-running) container.
        let mut logs = match deployer.get_container_logs(&container.container_id).await {
            Ok(logs) => logs,
            Err(e) => {
                // Not fatal — the container may have already exited/been pruned.
                self.log(format!(
                    "Could not capture logs for container {} before teardown: {}",
                    container.container_name, e
                ))
                .await
                .ok();
                return;
            }
        };

        // Truncate to the tail if oversized, on a char boundary to keep valid UTF-8.
        let truncated = logs.len() > MAX_BYTES;
        if truncated {
            let mut start = logs.len() - MAX_BYTES;
            while start < logs.len() && !logs.is_char_boundary(start) {
                start += 1;
            }
            let tail = logs.split_off(start);
            logs = format!(
                "[… earlier output truncated; showing last {} bytes …]\n{}",
                MAX_BYTES, tail
            );
        }

        // Server-generated relative path. Contains only the deployment id (i32),
        // the container's i32 row id, and a static suffix — no user-controlled
        // input — so it cannot be used for path traversal.
        let log_path = format!(
            "deployment-container-logs/{}/{}.log",
            container.deployment_id, container.id
        );
        let size_bytes = logs.len() as i64;
        if let Err(e) = log_service
            .write_completed_log(&log_path, logs.as_bytes())
            .await
        {
            self.log(format!(
                "Failed to durably write captured logs for container {}: {}",
                container.container_name, e
            ))
            .await
            .ok();
            return;
        }

        // Record the metadata row. If the row write fails the file is orphaned
        // (harmless — it's just disk), so we still don't fail teardown.
        let row = deployment_container_logs::ActiveModel {
            deployment_id: Set(container.deployment_id),
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            container_id: Set(container.container_id.clone()),
            container_name: Set(container.container_name.clone()),
            service_name: Set(container.service_name.clone()),
            node_id: Set(container.node_id),
            log_path: Set(log_path),
            size_bytes: Set(size_bytes),
            truncated: Set(truncated),
            ..Default::default()
        };

        if let Err(e) = row.insert(self.db.as_ref()).await {
            self.log(format!(
                "Failed to record captured logs for container {}: {}",
                container.container_name, e
            ))
            .await
            .ok();
            return;
        }

        self.log(format!(
            "Captured {} bytes of logs for container {} before teardown",
            size_bytes, container.container_name
        ))
        .await
        .ok();
    }

    /// Tear down a single container: capture its logs, stop it, remove it from
    /// Docker, and mark it deleted in the database. Log capture and stop are
    /// best-effort, but a failed remove or database update is returned so the
    /// caller does not silently consider a still-running container cleaned up.
    /// Resolves the correct (local vs remote) deployer from node_id.
    ///
    /// A replica an `enforce` deployment started through the workload plane
    /// is retired by deleting its plane workload: the plane stops and
    /// removes the instance (a container, or a microVM no deployer can
    /// see). Removing only the container would leave the workload running
    /// -- or restarted by the reconciler -- and a microVM's id is a 404 to
    /// Docker, which must not count as "already removed".
    async fn teardown_container(
        &self,
        container: deployment_containers::Model,
        project_id: i32,
        environment_id: i32,
        stop_grace: std::time::Duration,
    ) -> Result<(), String> {
        let container_id = container.container_id.clone();
        let plane_workload = crate::services::plane_deployer::deployment_replica_workload(
            self.db.as_ref(),
            container.deployment_id,
            &container_id,
        )
        .await
        .map_err(|e| e.to_string())?;

        // Determine which deployer to use based on node_id
        let deployer: Option<Arc<dyn temps_deployer::ContainerDeployer>> = if let Some(node_id) =
            container.node_id
        {
            match self.get_remote_deployer(node_id).await {
                Ok(remote) => Some(remote),
                // The plane retires its replica without this deployer; only
                // the log capture below is skipped.
                Err(e) if plane_workload.is_some() => {
                    warn!(
                        container_id = %container_id,
                        node_id,
                        error = %e,
                        "Cannot reach worker node to capture logs; retiring the replica through \
                         the workload plane"
                    );
                    None
                }
                Err(e) => {
                    // Never fall back to the local daemon: it does not own this
                    // container, and a matching ID there would be the wrong
                    // container. Leave the row live so the next sweep retries
                    // once the worker is reachable.
                    warn!(
                        container_id = %container_id,
                        node_id,
                        error = %e,
                        "Cannot reach worker node to tear down container; will retry on next sweep"
                    );
                    return Err(format!(
                        "Failed to connect to worker node {node_id} to remove container {container_id}: {e}"
                    ));
                }
            }
        } else {
            Some(self.container_deployer.clone())
        };

        // Capture the container's logs to durable storage BEFORE we stop and
        // remove it, so they survive teardown and can be viewed later.
        if let Some(deployer) = deployer.as_ref() {
            self.capture_container_logs(deployer, &container, project_id, environment_id)
                .await;
        }

        match (plane_workload, deployer) {
            (Some(workload), deployer) => {
                // The plane removes a retired replica without a graceful stop,
                // so give it the configured grace first. Without a reachable
                // deployer the replica is still retired, only without it.
                if let Some(deployer) = deployer.as_ref() {
                    crate::services::plane_deployer::stop_replica_before_retiring(
                        deployer.as_ref(),
                        &container_id,
                        workload,
                        stop_grace,
                    )
                    .await;
                }
                if let Err(e) = crate::services::plane_deployer::retire_replica_workload(
                    self.workload_plane.as_deref(),
                    container.deployment_id,
                    &container_id,
                    workload,
                )
                .await
                {
                    self.log(format!("Failed to retire container {container_id}: {e}"))
                        .await
                        .ok();
                    return Err(e.to_string());
                }
                self.log(format!(
                    "Retired container {} through the workload plane (workload {})",
                    container_id, workload.workload_id
                ))
                .await
                .ok();
            }
            (None, Some(deployer)) => {
                self.stop_and_remove_container(deployer.as_ref(), &container_id, stop_grace)
                    .await?;
            }
            (None, None) => {
                return Err(format!(
                    "No deployer resolved to remove container {container_id}"
                ));
            }
        }

        // Mark container as deleted in database
        let mut active_container: deployment_containers::ActiveModel = container.into();
        active_container.deleted_at = Set(Some(chrono::Utc::now()));
        active_container.status = Set(Some("removed".to_string()));
        active_container
            .update(self.db.as_ref())
            .await
            .map_err(|e| format!("Failed to mark container {container_id} removed: {e}"))?;

        Ok(())
    }

    /// Remove every container registered to the deployment that failed its
    /// completion gate. Failed deployments are excluded from the normal
    /// previous-deployment sweep, so cleanup must happen here rather than wait
    /// for a future deploy.
    async fn cleanup_rejected_deployment(&self) -> Result<(), WorkflowError> {
        let deployment = deployments::Entity::find_by_id(self.deployment_id)
            .one(self.db.as_ref())
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to load rejected deployment {} for cleanup: {}",
                    self.deployment_id, error
                ))
            })?
            .ok_or_else(|| {
                WorkflowError::JobExecutionFailed(format!(
                    "Rejected deployment {} disappeared before cleanup",
                    self.deployment_id
                ))
            })?;

        // A failure after Phase 3 (for example, emitting an optional event)
        // must not tear down a deployment that already passed readiness and is
        // serving. Cleanup is only for deployments rejected before completion.
        if matches!(deployment.state.as_str(), "completed" | "deployed") {
            return Ok(());
        }

        let containers = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.eq(self.deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await
            .map_err(|error| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to list containers for rejected deployment {}: {}",
                    self.deployment_id, error
                ))
            })?;

        if containers.is_empty() {
            // Backward-compatible fallback for deployments created before
            // deployment_containers registration existed.
            let _ = self
                .container_deployer
                .stop_container(&deployment.slug)
                .await;
            self.container_deployer
                .remove_container(&deployment.slug)
                .await
                .map_err(|error| {
                    WorkflowError::JobExecutionFailed(format!(
                        "Failed to remove rejected deployment {} container '{}': {}",
                        self.deployment_id, deployment.slug, error
                    ))
                })?;
            return Ok(());
        }

        let teardowns = containers.into_iter().map(|container| {
            let container_id = container.container_id.clone();
            async move {
                // A rejected deployment never went live, so it has no
                // traffic to drain: the default grace period.
                match tokio::time::timeout(
                    std::time::Duration::from_secs(CONTAINER_TEARDOWN_TIMEOUT_SECS),
                    self.teardown_container(
                        container,
                        deployment.project_id,
                        deployment.environment_id,
                        std::time::Duration::from_secs(
                            temps_config::deployment_config::resolve_stop_timeout_seconds(None),
                        ),
                    ),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err(format!(
                        "Timed out removing rejected container {container_id} after {CONTAINER_TEARDOWN_TIMEOUT_SECS}s"
                    )),
                }
            }
        });
        let failures: Vec<String> = futures::future::join_all(teardowns)
            .await
            .into_iter()
            .filter_map(Result::err)
            .collect();

        if failures.is_empty() {
            Ok(())
        } else {
            Err(WorkflowError::JobExecutionFailed(format!(
                "Rejected deployment {} cleanup was incomplete: {}",
                self.deployment_id,
                failures.join("; ")
            )))
        }
    }

    /// Deployments created before `current_created_at`; ID is the deterministic
    /// tie-breaker for equal timestamps.
    fn created_before_this_deployment(
        &self,
        current_created_at: chrono::DateTime<chrono::Utc>,
    ) -> Condition {
        Condition::any()
            .add(deployments::Column::CreatedAt.lt(current_created_at))
            .add(
                Condition::all()
                    .add(deployments::Column::CreatedAt.eq(current_created_at))
                    .add(deployments::Column::Id.lt(self.deployment_id)),
            )
    }

    /// Teardown all running/pending deployments for the same environment.
    /// This ensures only one active deployment per environment.
    ///
    /// After a deployment's recorded containers are torn down, the deployment's
    /// state is flipped to "stopped" so it is no longer re-scanned by subsequent
    /// teardown passes — bounding this work regardless of how much deployment
    /// history accumulates. Deployments without authoritative container records
    /// remain active for a future safe retry. The route table already points at
    /// the new deployment (via `environments.current_deployment_id`) before this
    /// runs.
    async fn cancel_previous_deployments(
        &self,
        environment_id: i32,
        current_created_at: chrono::DateTime<chrono::Utc>,
    ) {
        self.stop_paused_deployments(environment_id, current_created_at)
            .await;

        self.log("Checking for previous deployments to teardown...".to_string())
            .await
            .ok();

        // Find active deployments that are chronologically older than this one.
        //
        // "failed" is intentionally excluded to preserve error history. Once a
        // deployment is torn down here its state is flipped to "stopped" (see
        // below), so it drops out of this filter and is never re-scanned — that
        // is what keeps this query bounded as deployment history grows. We still
        // include "completed" and "deployed" (a resumed deployment) to catch a
        // previously-current deployment that this new deploy is superseding (and
        // any legacy rows left un-torn-down before the state-flip fix existed).
        //
        // The result is additionally capped (newest-first) so that even a large
        // backlog of un-processed rows can't make a single pass run for minutes;
        // anything beyond the cap is handled by the next deployment's sweep.
        // Filtering only `id != current` lets a slower older workflow tear down
        // a newer deployment that completed while the older job was waiting on
        // route propagation. Compare creation order explicitly; ID is the
        // deterministic tie-breaker for equal timestamps.
        let previous_deployments = match deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(self.created_before_this_deployment(current_created_at))
            .filter(deployments::Column::State.is_in(TEARDOWN_SWEPT_STATES))
            .order_by_desc(deployments::Column::CreatedAt)
            .limit(MAX_TEARDOWN_DEPLOYMENTS_PER_PASS)
            .all(self.db.as_ref())
            .await
        {
            Ok(deps) => deps,
            Err(e) => {
                self.log(format!("Failed to fetch previous deployments: {}", e))
                    .await
                    .ok();
                return;
            }
        };

        if previous_deployments.is_empty() {
            self.log("No previous deployments to teardown".to_string())
                .await
                .ok();
            return;
        }

        self.log(format!(
            "Found {} previous deployment(s) to teardown",
            previous_deployments.len()
        ))
        .await
        .ok();

        // The previous deployment drains its in-flight requests for the
        // project's stop timeout before it is killed (#1806).
        let stop_grace = environment_stop_grace(self.db.as_ref(), environment_id).await;
        let teardown_timeout = teardown_budget(
            std::time::Duration::from_secs(CONTAINER_TEARDOWN_TIMEOUT_SECS),
            stop_grace,
        );
        if !previous_deployments.is_empty() {
            self.log(format!(
                "Stopping previous containers with a {}s grace period",
                stop_grace.as_secs()
            ))
            .await
            .ok();
        }

        let mut incomplete_teardowns = 0usize;
        for deployment in previous_deployments {
            let deployment_id = deployment.id;
            let lifecycle_lock = environment_lifecycle_lock(environment_id);
            let _lifecycle_guard = lifecycle_lock.lock().await;
            let deployment = match deployment_still_swept(self.db.as_ref(), deployment_id).await {
                Ok(Some(deployment)) => deployment,
                Ok(None) => {
                    self.log(format!(
                        "Deployment {deployment_id} changed state before teardown; leaving it as is"
                    ))
                    .await
                    .ok();
                    continue;
                }
                Err(e) => {
                    self.log(format!(
                        "Failed to re-read deployment {deployment_id} before teardown: {e}"
                    ))
                    .await
                    .ok();
                    incomplete_teardowns += 1;
                    continue;
                }
            };
            self.log(format!(
                "Tearing down deployment {} (state: {})",
                deployment_id, deployment.state
            ))
            .await
            .ok();

            // Stop all containers for this deployment
            let containers = match deployment_containers::Entity::find()
                .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
                .filter(deployment_containers::Column::DeletedAt.is_null())
                .all(self.db.as_ref())
                .await
            {
                Ok(containers) => containers,
                Err(e) => {
                    self.log(format!(
                        "Failed to fetch containers for deployment {}: {}",
                        deployment_id, e
                    ))
                    .await
                    .ok();
                    continue;
                }
            };

            if containers.is_empty() {
                // Every recorded container was already retired (for example
                // by the workflow's own post-deploy sweep), so there is
                // nothing left to remove: finish the deployment off.
                match self.has_retired_containers(deployment_id).await {
                    Ok(true) => {
                        self.mark_deployment_stopped(deployment).await;
                        continue;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        self.log(format!(
                            "Failed to check retired containers for deployment {}: {}",
                            deployment_id, e
                        ))
                        .await
                        .ok();
                        continue;
                    }
                }
                // A slug is not proof of Docker-container ownership. Name
                // collisions could otherwise stop or remove an unrelated
                // container, so only recorded deployment containers are safe.
                self.log(format!(
                    "No container records for deployment {} — skipping container teardown because ownership cannot be verified",
                    deployment_id
                ))
                .await
                .ok();
                continue;
            }

            // Tear down every container concurrently. Each container's
            // stop+remove+mark-deleted sequence is wrapped in a timeout so a
            // single hung Docker daemon or container can't stall the whole loop;
            // running them concurrently keeps total teardown time bounded by the
            // slowest container rather than their sum.
            let teardowns = containers.into_iter().map(|container| {
                let project_id = deployment.project_id;
                let env_id = deployment.environment_id;
                async move {
                    let container_id = container.container_id.clone();
                    let result = tokio::time::timeout(
                        teardown_timeout,
                        self.teardown_container(container, project_id, env_id, stop_grace),
                    )
                    .await;
                    match result {
                        Ok(Ok(())) => true,
                        Ok(Err(error)) => {
                            self.log(format!("{error} — will retry on next sweep"))
                                .await
                                .ok();
                            false
                        }
                        Err(_) => {
                            self.log(format!(
                                "Timed out tearing down container {} after {}s — will retry on next sweep",
                                container_id,
                                teardown_timeout.as_secs()
                            ))
                            .await
                            .ok();
                            false
                        }
                    }
                }
            });
            let torn_down = futures::future::join_all(teardowns).await;

            // A container whose removal failed keeps its live row, so the
            // deployment must stay in a swept state for the next deploy to
            // retry it. Flipping it to "stopped" here would drop it out of
            // every sweep for good, leaving an orphaned container behind.
            if torn_down.contains(&false) {
                self.log(format!(
                    "Deployment {} still has containers that could not be removed; leaving it as '{}' so the next deployment retries its teardown",
                    deployment_id, deployment.state
                ))
                .await
                .ok();
                incomplete_teardowns += 1;
                continue;
            }

            self.mark_deployment_stopped(deployment).await;
        }

        let summary = if incomplete_teardowns == 0 {
            "All previous deployments torn down successfully".to_string()
        } else {
            format!(
                "{incomplete_teardowns} previous deployment(s) could not be fully torn down and will be retried by the next deployment"
            )
        };
        self.log(summary).await.ok();
    }

    /// Whether the deployment ever registered containers that have since been
    /// retired — proof of ownership once no live rows remain.
    async fn has_retired_containers(&self, deployment_id: i32) -> Result<bool, sea_orm::DbErr> {
        let retired = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_not_null())
            .count(self.db.as_ref())
            .await?;
        Ok(retired > 0)
    }

    /// Flip a fully torn-down deployment to a terminal "stopped" state so it
    /// is no longer matched by the teardown scan. This is what bounds the
    /// scan as deployment history grows — without it, every completed
    /// deployment would be re-scanned on every subsequent deploy forever. We
    /// never touch "failed" deployments (excluded by the scan), and the
    /// rollback target finder (`find_last_successful_deployment`) only needs
    /// the most-recent completed deployment, which is the new current one —
    /// never a deployment stopped here.
    async fn mark_deployment_stopped(&self, deployment: deployments::Model) {
        let deployment_id = deployment.id;
        // Guarded on the swept states so a concurrent transition (e.g. to
        // "failed") is never overwritten with "stopped".
        let result = deployments::Entity::update_many()
            .col_expr(deployments::Column::State, Expr::value("stopped"))
            .col_expr(
                deployments::Column::UpdatedAt,
                Expr::value(chrono::Utc::now()),
            )
            .filter(deployments::Column::Id.eq(deployment_id))
            .filter(deployments::Column::State.is_in(TEARDOWN_SWEPT_STATES))
            .exec(self.db.as_ref())
            .await;
        match result {
            Ok(outcome) if outcome.rows_affected == 0 => {
                self.log(format!(
                    "Deployment {} changed state during teardown; leaving it as is",
                    deployment_id
                ))
                .await
                .ok();
            }
            Ok(_) => {
                self.log(format!(
                    "Torn down deployment {} - containers stopped and removed",
                    deployment_id
                ))
                .await
                .ok();
            }
            Err(e) => {
                self.log(format!(
                    "Failed to mark deployment {} as stopped: {}",
                    deployment_id, e
                ))
                .await
                .ok();
            }
        }
    }

    async fn successful_job_result(
        &self,
        mut context: WorkflowContext,
        output: MarkCompleteOutput,
    ) -> JobResult {
        // The deployment is already completed, routed, and its success event
        // has been dispatched when mark_complete returns. Bookkeeping after
        // that point must never turn the workflow into an error: static reuse
        // reconciliation would otherwise repeat the success event and webhook
        // or plugin consumers could execute twice.
        if let Err(error) = context.set_output(
            &self.job_id,
            "completed_at",
            output.completed_at.timestamp(),
        ) {
            warn!(
                deployment_id = self.deployment_id,
                error = %error,
                "Failed to record completed_at output after successful deployment completion"
            );
        }
        if let Err(error) =
            context.set_output(&self.job_id, "environment_id", output.environment_id)
        {
            warn!(
                deployment_id = self.deployment_id,
                error = %error,
                "Failed to record environment_id output after successful deployment completion"
            );
        }
        if let Err(error) = context.set_output(&self.job_id, "deployment_id", self.deployment_id) {
            warn!(
                deployment_id = self.deployment_id,
                error = %error,
                "Failed to record deployment_id output after successful deployment completion"
            );
        }

        if let Err(error) = self
            .log("Deployment marked as complete successfully".to_string())
            .await
        {
            warn!(
                deployment_id = self.deployment_id,
                error = %error,
                "Failed to write final completion log after success event dispatch"
            );
        }

        JobResult::success(context)
    }
}

#[async_trait]
impl WorkflowTask for MarkDeploymentCompleteJob {
    fn job_id(&self) -> &str {
        &self.job_id
    }

    fn name(&self) -> &str {
        "Mark Deployment Complete"
    }

    fn description(&self) -> &str {
        "Marks the deployment as complete and updates environment routing"
    }

    fn depends_on(&self) -> Vec<String> {
        // This job depends on all core deployment jobs being complete
        // Dependencies are set by the workflow planner
        vec![]
    }

    async fn execute(&self, context: WorkflowContext) -> Result<JobResult, WorkflowError> {
        self.log(format!(
            "Marking deployment {} as complete",
            self.deployment_id
        ))
        .await?;

        let output = self.mark_complete(&context).await?;

        Ok(self.successful_job_result(context, output).await)
    }

    async fn validate_prerequisites(
        &self,
        _context: &WorkflowContext,
    ) -> Result<(), WorkflowError> {
        if self.job_id.is_empty() {
            return Err(WorkflowError::JobValidationFailed(
                "job_id cannot be empty".to_string(),
            ));
        }
        if self.deployment_id <= 0 {
            return Err(WorkflowError::JobValidationFailed(
                "deployment_id must be positive".to_string(),
            ));
        }
        Ok(())
    }

    async fn cleanup(&self, _context: &WorkflowContext) -> Result<(), WorkflowError> {
        self.cleanup_rejected_deployment().await
    }
}

/// Builder for MarkDeploymentCompleteJob
pub struct MarkDeploymentCompleteJobBuilder {
    job_id: Option<String>,
    deployment_id: Option<i32>,
    db: Option<Arc<DbConnection>>,
    log_id: Option<String>,
    log_service: Option<Arc<LogService>>,
    container_deployer: Option<Arc<dyn temps_deployer::ContainerDeployer>>,
    queue: Option<Arc<dyn JobQueue>>,
    config_service: Option<Arc<temps_config::ConfigService>>,
    encryption_service: Option<Arc<temps_core::EncryptionService>>,
    workload_plane: Option<Arc<temps_workload_plane::WorkloadPlane>>,
    environment_addresses: Option<Arc<temps_core::environment_address::EnvironmentAddressSlot>>,
    workflow_control: Option<Arc<dyn temps_core::WorkflowControl>>,
}

impl MarkDeploymentCompleteJobBuilder {
    pub fn new() -> Self {
        Self {
            job_id: None,
            deployment_id: None,
            db: None,
            log_id: None,
            log_service: None,
            container_deployer: None,
            queue: None,
            config_service: None,
            encryption_service: None,
            workload_plane: None,
            environment_addresses: None,
            workflow_control: None,
        }
    }

    /// The workload plane, when this process runs one (see
    /// [`MarkDeploymentCompleteJob::with_workload_plane`]).
    pub fn workload_plane(
        mut self,
        plane: Option<Arc<temps_workload_plane::WorkloadPlane>>,
    ) -> Self {
        self.workload_plane = plane;
        self
    }

    pub fn job_id(mut self, job_id: String) -> Self {
        self.job_id = Some(job_id);
        self
    }

    pub fn deployment_id(mut self, deployment_id: i32) -> Self {
        self.deployment_id = Some(deployment_id);
        self
    }

    pub fn db(mut self, db: Arc<DbConnection>) -> Self {
        self.db = Some(db);
        self
    }

    pub fn log_id(mut self, log_id: String) -> Self {
        self.log_id = Some(log_id);
        self
    }

    pub fn log_service(mut self, log_service: Arc<LogService>) -> Self {
        self.log_service = Some(log_service);
        self
    }

    pub fn container_deployer(
        mut self,
        container_deployer: Arc<dyn temps_deployer::ContainerDeployer>,
    ) -> Self {
        self.container_deployer = Some(container_deployer);
        self
    }

    pub fn queue(mut self, queue: Arc<dyn JobQueue>) -> Self {
        self.queue = Some(queue);
        self
    }

    pub fn config_service(mut self, config_service: Arc<temps_config::ConfigService>) -> Self {
        self.config_service = Some(config_service);
        self
    }

    pub fn encryption_service(mut self, service: Arc<temps_core::EncryptionService>) -> Self {
        self.encryption_service = Some(service);
        self
    }

    pub fn environment_addresses(
        mut self,
        slot: Option<Arc<temps_core::environment_address::EnvironmentAddressSlot>>,
    ) -> Self {
        self.environment_addresses = slot;
        self
    }

    pub fn workflow_control(
        mut self,
        control: Option<Arc<dyn temps_core::WorkflowControl>>,
    ) -> Self {
        self.workflow_control = control;
        self
    }

    pub fn build(self) -> Result<MarkDeploymentCompleteJob, WorkflowError> {
        let job_id = self
            .job_id
            .unwrap_or_else(|| "mark_deployment_complete".to_string());
        let deployment_id = self.deployment_id.ok_or_else(|| {
            WorkflowError::JobValidationFailed("deployment_id is required".to_string())
        })?;
        let db = self.db.ok_or_else(|| {
            WorkflowError::JobValidationFailed("db connection is required".to_string())
        })?;
        let container_deployer = self.container_deployer.ok_or_else(|| {
            WorkflowError::JobValidationFailed("container_deployer is required".to_string())
        })?;
        let queue = self
            .queue
            .ok_or_else(|| WorkflowError::JobValidationFailed("queue is required".to_string()))?;
        let config_service = self.config_service.ok_or_else(|| {
            WorkflowError::JobValidationFailed("config_service is required".to_string())
        })?;
        let encryption_service = self.encryption_service.ok_or_else(|| {
            WorkflowError::JobValidationFailed("encryption_service is required".to_string())
        })?;

        let mut job = MarkDeploymentCompleteJob::new(
            job_id,
            deployment_id,
            db,
            container_deployer,
            queue,
            encryption_service,
        );

        if let Some(log_id) = self.log_id {
            job = job.with_log_id(log_id);
        }
        if let Some(log_service) = self.log_service {
            job = job.with_log_service(log_service);
        }
        job = job.with_config_service(config_service);
        job.workflow_control = self.workflow_control;
        if let Some(plane) = self.workload_plane {
            job = job.with_workload_plane(plane);
        }
        if let Some(slot) = self.environment_addresses {
            job = job.with_environment_addresses(slot);
        }

        Ok(job)
    }
}

impl Default for MarkDeploymentCompleteJobBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Most lagging nodes a route-propagation timeout names; the rest are counted.
const MAX_NAMED_LAGGING_NODES: usize = 10;

/// The first [`MAX_NAMED_LAGGING_NODES`] active nodes that have not ACKed
/// `target` route generation, and how many more there are.
fn lagging_route_node_ids(
    active_nodes: &[i32],
    states: &[temps_entities::node_route_state::Model],
    target: i64,
) -> (Vec<i32>, usize) {
    let mut named = Vec::new();
    let mut unnamed = 0;
    for id in active_nodes {
        let lagging = states
            .iter()
            .find(|state| state.node_id == *id)
            .is_none_or(|state| state.applied_generation < target);
        if !lagging {
            continue;
        }
        if named.len() < MAX_NAMED_LAGGING_NODES {
            named.push(*id);
        } else {
            unnamed += 1;
        }
    }
    (named, unnamed)
}

/// One line per active node that has not ACKed `target` route generation:
/// its name and id, the generation it last ACKed and how long ago, so an
/// operator knows which agent to look at.
fn describe_lagging_route_nodes(
    nodes: &[(i32, String)],
    states: &[temps_entities::node_route_state::Model],
    target: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    nodes
        .iter()
        .filter_map(|(id, name)| {
            let state = states.iter().find(|state| state.node_id == *id);
            match state {
                None => Some(format!(
                    "node '{name}' (id {id}) has never ACKed a route generation"
                )),
                Some(state) if state.applied_generation < target => {
                    let age = state
                        .last_sync_at
                        .map(|at| format!(", last ACK {}s ago", (now - at).num_seconds().max(0)))
                        .unwrap_or_default();
                    Some(format!(
                        "node '{name}' (id {id}) at route_gen {}{age}",
                        state.applied_generation
                    ))
                }
                Some(_) => None,
            }
        })
        .collect()
}

#[cfg(test)]
mod lagging_node_tests {
    use super::*;

    #[test]
    fn worker_apply_gate_outlasts_a_sync_client_recovering_from_a_failure() {
        const {
            assert!(
                WORKER_APPLY_TIMEOUT_SECS > temps_core::worker_sync::WORKER_SYNC_RECOVERY_SECS,
                "a worker in retry backoff would revert a healthy deployment"
            )
        };
    }

    #[test]
    fn lagging_route_nodes_are_named_with_generation_and_ack_age() {
        let now = chrono::Utc::now();
        let state = |node_id: i32, applied_generation: i64, ago: Option<i64>| {
            temps_entities::node_route_state::Model {
                node_id,
                applied_generation,
                last_sync_at: ago.map(|seconds| now - chrono::Duration::seconds(seconds)),
                health: "healthy".to_string(),
            }
        };
        let nodes = vec![
            (1, "worker-a".to_string()),
            (2, "worker-b".to_string()),
            (3, "worker-c".to_string()),
        ];
        let details = describe_lagging_route_nodes(
            &nodes,
            &[state(1, 10, Some(1)), state(2, 9, Some(12))],
            10,
            now,
        );
        assert_eq!(
            details,
            vec![
                "node 'worker-b' (id 2) at route_gen 9, last ACK 12s ago".to_string(),
                "node 'worker-c' (id 3) has never ACKed a route generation".to_string(),
            ]
        );
    }

    /// However many nodes lag, only a bounded number are named.
    #[test]
    fn lagging_route_nodes_are_bounded() {
        let state =
            |node_id: i32, applied_generation: i64| temps_entities::node_route_state::Model {
                node_id,
                applied_generation,
                last_sync_at: None,
                health: "healthy".to_string(),
            };
        let active: Vec<i32> = (1..=40).collect();
        // Node 1 is current; every other node lags or never ACKed.
        let states = vec![state(1, 10), state(2, 9)];

        let (named, unnamed) = lagging_route_node_ids(&active, &states, 10);

        assert_eq!(
            named,
            (2..2 + MAX_NAMED_LAGGING_NODES as i32).collect::<Vec<_>>()
        );
        assert_eq!(unnamed, 39 - MAX_NAMED_LAGGING_NODES);
        assert_eq!(lagging_route_node_ids(&[1], &states, 10), (Vec::new(), 0));
    }
}

#[cfg(test)]
mod teardown_tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, DatabaseBackend, DbErr, MockDatabase, PaginatorTrait, Value};
    use std::collections::BTreeMap;
    use std::sync::Mutex as StdMutex;
    use temps_core::QueueError;
    use temps_deployer::{
        ContainerDeployer, ContainerInfo, ContainerStats, DeployRequest, DeployResult,
        DeployerError,
    };
    use temps_entities::preset::Preset;
    use temps_entities::upstream_config::UpstreamList;
    use temps_entities::{deployment_containers, environments, projects};
    use temps_test_utils::TestDatabase;

    struct RouteEvents(std::collections::VecDeque<Job>);

    #[async_trait]
    impl JobReceiver for RouteEvents {
        async fn recv(&mut self) -> Result<Job, QueueError> {
            if let Some(job) = self.0.pop_front() {
                return Ok(job);
            }
            std::future::pending().await
        }
    }

    fn portless_environment(current_deployment_id: i32) -> environments::Model {
        serde_json::from_value(serde_json::json!({
            "id":1, "project_id":1, "name":"production", "slug":"production", "subdomain":"worker-production",
            "host":"worker.example.com", "upstreams":[], "current_deployment_id":current_deployment_id,
            "created_at":chrono::Utc::now(), "updated_at":chrono::Utc::now(), "is_preview":false, "protected":false, "sleeping":false
        })).unwrap()
    }

    #[tokio::test]
    async fn health_probe_portless_completion_requires_a_successful_reload_even_with_zero_routes() {
        for event_environment in [Some(1), None] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![portless_environment(2)]])
                .into_connection();
            let mut events: Box<dyn JobReceiver> =
                Box::new(RouteEvents(std::collections::VecDeque::from([
                    Job::RouteTableUpdated(temps_core::RouteTableUpdatedJob {
                        environment_id: event_environment,
                        deployment_id: Some(2),
                        route_count: 0,
                        request_id: None,
                    }),
                ])));
            MarkDeploymentCompleteJob::wait_for_route_ready(
                &mut events,
                &db,
                1,
                2,
                std::time::Duration::from_millis(50),
            )
            .await
            .unwrap();
        }
        // A failed/missing reload must leave the completion gate closed. No
        // database pointer alone can prove stale in-memory routes were removed.
        let mut events: Box<dyn JobReceiver> = Box::new(RouteEvents(Default::default()));
        assert!(MarkDeploymentCompleteJob::wait_for_route_ready(
            &mut events,
            &DbConnection::Disconnected,
            1,
            2,
            std::time::Duration::from_millis(20)
        )
        .await
        .unwrap_err()
        .contains("Timed out"));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![portless_environment(3)]])
            .into_connection();
        let mut events: Box<dyn JobReceiver> =
            Box::new(RouteEvents(std::collections::VecDeque::from([
                Job::RouteTableUpdated(temps_core::RouteTableUpdatedJob {
                    environment_id: Some(1),
                    deployment_id: Some(2),
                    route_count: 0,
                    request_id: None,
                }),
            ])));
        assert!(MarkDeploymentCompleteJob::wait_for_route_ready(
            &mut events,
            &db,
            1,
            2,
            std::time::Duration::from_millis(50)
        )
        .await
        .unwrap_err()
        .contains("superseded"));
    }

    #[tokio::test]
    async fn health_probe_portless_withdrawal_requires_worker_route_and_enabled_dns_acknowledgements(
    ) {
        // (cluster DNS on, route ACK, DNS ACK, node runs a resolver, succeeds)
        for (dns_enabled, route_ack, dns_ack, resolver, success) in [
            (false, 7, 0, true, true),
            (false, 6, 0, true, false),
            (true, 7, 9, true, true),
            (true, 7, 8, true, false),
            // A node without a running resolver cannot ACK DNS, and its
            // containers use Docker's DNS: it must not hold the deploy back.
            (true, 7, 0, false, true),
        ] {
            let mut mock = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[BTreeMap::from([("current", Value::BigInt(Some(7)))])]]);
            if dns_enabled {
                mock = mock.append_query_results([[BTreeMap::from([(
                    "current",
                    Value::BigInt(Some(9)),
                )])]]);
            }
            mock = mock.append_query_results([[BTreeMap::from([("id", Value::Int(Some(1)))])]]);
            if dns_enabled {
                // Active nodes whose heartbeat reports a running resolver.
                let resolver_nodes: Vec<BTreeMap<&str, Value>> = if resolver {
                    vec![BTreeMap::from([("id", Value::Int(Some(1)))])]
                } else {
                    Vec::new()
                };
                mock = mock.append_query_results([resolver_nodes]);
            }
            mock = mock.append_query_results([vec![temps_entities::node_route_state::Model {
                node_id: 1,
                applied_generation: route_ack,
                last_sync_at: None,
                health: "healthy".into(),
            }]]);
            if dns_enabled && resolver {
                mock = mock.append_query_results([vec![temps_entities::node_dns_state::Model {
                    node_id: 1,
                    applied_generation: dns_ack,
                    last_sync_at: None,
                    health: "healthy".into(),
                }]]);
            }
            if route_ack < 7 {
                mock = mock.append_query_results([[BTreeMap::from([
                    ("id", Value::Int(Some(1))),
                    ("name", Value::String(Some(Box::new("worker-a".into())))),
                ])]]);
            }
            let result = MarkDeploymentCompleteJob::wait_for_worker_apply(
                &mock.into_connection(),
                std::time::Duration::ZERO,
                dns_enabled,
            )
            .await;
            assert_eq!(result.is_ok(), success, "{result:?}");
            if !success {
                assert!(result.unwrap_err().contains(if route_ack < 7 {
                    "behind on route_gen"
                } else {
                    "behind on dns_gen"
                }));
            }
        }
    }

    #[tokio::test]
    async fn test_worker_barrier_fails_closed_when_route_generation_cannot_be_loaded() {
        for (case, mock) in [
            (
                "database error",
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_errors([DbErr::Custom("route generation unavailable".into())]),
            ),
            (
                "missing row",
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([Vec::<BTreeMap<&str, Value>>::new()]),
            ),
            (
                "null current",
                MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![
                    BTreeMap::from([("current", Value::BigInt(None))]),
                ]]),
            ),
        ] {
            let error = MarkDeploymentCompleteJob::wait_for_worker_apply(
                &mock.into_connection(),
                std::time::Duration::from_millis(1),
                false,
            )
            .await
            .expect_err("route generation must be known before acknowledging workers");
            assert!(
                error.contains("route_generation"),
                "{case} lacked route generation context: {error}"
            );
        }
    }

    #[tokio::test]
    async fn test_worker_barrier_fails_closed_when_dns_generation_cannot_be_loaded() {
        let route_row = vec![BTreeMap::from([("current", Value::BigInt(Some(7)))])];
        for (case, mock) in [
            (
                "database error",
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([route_row.clone()])
                    .append_query_errors([DbErr::Custom("dns generation unavailable".into())]),
            ),
            (
                "missing row",
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([route_row.clone(), Vec::new()]),
            ),
            (
                "null current",
                MockDatabase::new(DatabaseBackend::Postgres).append_query_results([
                    route_row.clone(),
                    vec![BTreeMap::from([("current", Value::BigInt(None))])],
                ]),
            ),
        ] {
            let error = MarkDeploymentCompleteJob::wait_for_worker_apply(
                &mock.into_connection(),
                std::time::Duration::from_millis(1),
                true,
            )
            .await
            .expect_err("DNS generation must be known before acknowledging workers");
            assert!(
                error.contains("dns_generation"),
                "{case} lacked DNS generation context: {error}"
            );
        }
    }

    /// Minimal ContainerDeployer that records stop/remove calls and otherwise
    /// no-ops. Used to assert that teardown stopped the expected containers
    /// without needing a real Docker daemon.
    struct RecordingDeployer {
        stopped: Arc<StdMutex<Vec<String>>>,
        removed: Arc<StdMutex<Vec<String>>>,
        /// When set, `remove_container` fails like a busy/unreachable daemon.
        fail_remove: std::sync::atomic::AtomicBool,
        /// When set, `remove_container` reports the container as already gone.
        container_missing: std::sync::atomic::AtomicBool,
        /// When set, `stop_container` fails like an unreachable daemon.
        fail_stop: std::sync::atomic::AtomicBool,
        started: Arc<StdMutex<Vec<String>>>,
        /// Every operation in order, so a test can see which side of a race won.
        operations: Arc<StdMutex<Vec<String>>>,
        /// When set, `stop_container` waits here until the test releases it.
        stop_gate: StdMutex<Option<Arc<OperationGate>>>,
        /// When set, `start_container` waits here until the test releases it.
        start_gate: StdMutex<Option<Arc<OperationGate>>>,
        /// When set, every stop takes this long, so stops overlap.
        stop_delay: StdMutex<Option<std::time::Duration>>,
        stops_in_flight: std::sync::atomic::AtomicUsize,
        most_stops_in_flight: std::sync::atomic::AtomicUsize,
        /// The grace period of every graceful stop, by container.
        stop_graces: Arc<StdMutex<Vec<(String, std::time::Duration)>>>,
    }

    /// Holds a deployer operation open so a test can run something against it.
    #[derive(Default)]
    struct OperationGate {
        entered: tokio::sync::Notify,
        released: tokio::sync::Notify,
    }

    impl RecordingDeployer {
        fn new() -> Self {
            Self {
                stopped: Arc::new(StdMutex::new(Vec::new())),
                removed: Arc::new(StdMutex::new(Vec::new())),
                fail_remove: std::sync::atomic::AtomicBool::new(false),
                container_missing: std::sync::atomic::AtomicBool::new(false),
                fail_stop: std::sync::atomic::AtomicBool::new(false),
                started: Arc::new(StdMutex::new(Vec::new())),
                operations: Arc::new(StdMutex::new(Vec::new())),
                stop_gate: StdMutex::new(None),
                start_gate: StdMutex::new(None),
                stop_delay: StdMutex::new(None),
                stops_in_flight: std::sync::atomic::AtomicUsize::new(0),
                most_stops_in_flight: std::sync::atomic::AtomicUsize::new(0),
                stop_graces: Arc::new(StdMutex::new(Vec::new())),
            }
        }

        fn hold_stops(&self) -> Arc<OperationGate> {
            let gate = Arc::new(OperationGate::default());
            *self.stop_gate.lock().unwrap() = Some(gate.clone());
            gate
        }

        fn hold_starts(&self) -> Arc<OperationGate> {
            let gate = Arc::new(OperationGate::default());
            *self.start_gate.lock().unwrap() = Some(gate.clone());
            gate
        }
    }

    impl OperationGate {
        /// Wait for the operation to arrive. Bounded so a failure before it
        /// fails the test instead of hanging the whole run.
        async fn reached(&self) {
            tokio::time::timeout(std::time::Duration::from_secs(120), self.entered.notified())
                .await
                .expect("the held deployer operation was never reached");
        }
    }

    async fn pass_through(gate: Option<Arc<OperationGate>>) {
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.released.notified().await;
        }
    }

    #[async_trait]
    impl ContainerDeployer for RecordingDeployer {
        async fn exec_in_container(
            &self,
            container_id: &str,
            _command: Vec<String>,
            _timeout: std::time::Duration,
        ) -> Result<temps_deployer::ExecResult, temps_deployer::DeployerError> {
            Err(temps_deployer::DeployerError::ExecFailed {
                container_id: container_id.to_string(),
                reason: "exec is not scripted by this test deployer".to_string(),
            })
        }

        async fn deploy_container(
            &self,
            request: DeployRequest,
        ) -> Result<DeployResult, DeployerError> {
            Err(DeployerError::Other(format!(
                "deploy_container not used in teardown test: {}",
                request.container_name
            )))
        }
        async fn start_container(&self, id: &str) -> Result<(), DeployerError> {
            let gate = self.start_gate.lock().unwrap().clone();
            pass_through(gate).await;
            self.started.lock().unwrap().push(id.to_string());
            self.operations.lock().unwrap().push(format!("start {id}"));
            Ok(())
        }
        async fn stop_container(&self, id: &str) -> Result<(), DeployerError> {
            use std::sync::atomic::Ordering::SeqCst;
            let in_flight = self.stops_in_flight.fetch_add(1, SeqCst) + 1;
            self.most_stops_in_flight.fetch_max(in_flight, SeqCst);
            let delay = *self.stop_delay.lock().unwrap();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            let gate = self.stop_gate.lock().unwrap().clone();
            pass_through(gate).await;
            self.stops_in_flight.fetch_sub(1, SeqCst);
            if self.fail_stop.load(SeqCst) {
                return Err(DeployerError::Other(format!(
                    "stop of container {id} failed"
                )));
            }
            self.stopped.lock().unwrap().push(id.to_string());
            self.operations.lock().unwrap().push(format!("stop {id}"));
            Ok(())
        }
        async fn stop_container_with_grace(
            &self,
            id: &str,
            grace: std::time::Duration,
        ) -> Result<(), DeployerError> {
            self.stop_graces
                .lock()
                .unwrap()
                .push((id.to_string(), grace));
            self.stop_container(id).await
        }
        async fn pause_container(&self, _id: &str) -> Result<(), DeployerError> {
            Ok(())
        }
        async fn resume_container(&self, _id: &str) -> Result<(), DeployerError> {
            Ok(())
        }
        async fn remove_container(&self, id: &str) -> Result<(), DeployerError> {
            if self.fail_remove.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(DeployerError::Other(format!(
                    "removal of container {id} is already in progress"
                )));
            }
            if self
                .container_missing
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(DeployerError::ContainerNotFound(id.to_string()));
            }
            self.removed.lock().unwrap().push(id.to_string());
            Ok(())
        }
        async fn get_container_info(&self, _id: &str) -> Result<ContainerInfo, DeployerError> {
            Err(DeployerError::Other("not implemented".into()))
        }
        async fn get_container_stats(&self, _id: &str) -> Result<ContainerStats, DeployerError> {
            Err(DeployerError::Other("not implemented".into()))
        }
        async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DeployerError> {
            Ok(vec![])
        }
        async fn get_container_logs(&self, _id: &str) -> Result<String, DeployerError> {
            Ok(String::new())
        }
        async fn stream_container_logs(
            &self,
            _id: &str,
        ) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, DeployerError> {
            Err(DeployerError::Other("not implemented".into()))
        }
    }

    /// No-op JobQueue — teardown never enqueues anything.
    struct NoopQueue;

    #[async_trait]
    impl JobQueue for NoopQueue {
        async fn send(&self, _job: Job) -> Result<(), QueueError> {
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn JobReceiver> {
            panic!("subscribe not used in teardown test")
        }
    }

    async fn seed_project_env(db: &Arc<DbConnection>) -> (projects::Model, environments::Model) {
        let project = projects::ActiveModel {
            name: Set("Teardown Test".to_string()),
            slug: Set("teardown-test".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            is_deleted: Set(false),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await.unwrap();

        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("prod".to_string()),
            slug: Set("prod".to_string()),
            host: Set("app.example.com".to_string()),
            subdomain: Set("app.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            current_deployment_id: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        };
        let environment = environment.insert(db.as_ref()).await.unwrap();
        (project, environment)
    }

    async fn insert_deployment(
        db: &Arc<DbConnection>,
        project_id: i32,
        environment_id: i32,
        slug: &str,
        state: &str,
    ) -> deployments::Model {
        deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            slug: Set(slug.to_string()),
            state: Set(state.to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap()
    }

    async fn insert_container(
        db: &Arc<DbConnection>,
        deployment_id: i32,
        container_id: &str,
    ) -> deployment_containers::Model {
        deployment_containers::ActiveModel {
            deployment_id: Set(deployment_id),
            container_id: Set(container_id.to_string()),
            container_name: Set(container_id.to_string()),
            container_port: Set(Some(8080)),
            status: Set(Some("running".to_string())),
            created_at: Set(chrono::Utc::now()),
            deployed_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap()
    }

    fn make_job(
        db: Arc<DbConnection>,
        deployment_id: i32,
        deployer: Arc<RecordingDeployer>,
    ) -> MarkDeploymentCompleteJob {
        let server_config = Arc::new(
            temps_config::ServerConfig::new(
                "127.0.0.1:8080".to_string(),
                "postgresql://test:test@localhost/test".to_string(),
                None,
                None,
            )
            .expect("create test server config"),
        );
        let config_service = Arc::new(temps_config::ConfigService::new(server_config, db.clone()));
        MarkDeploymentCompleteJob::new(
            "mark-complete".to_string(),
            deployment_id,
            db,
            deployer,
            Arc::new(NoopQueue),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "test-password",
            )),
        )
        .with_config_service(config_service)
    }

    #[tokio::test]
    async fn cluster_dns_gate_rejects_missing_config_service() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let job = MarkDeploymentCompleteJob::new(
            "mark-complete".to_string(),
            42,
            db,
            Arc::new(RecordingDeployer::new()),
            Arc::new(NoopQueue),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "test-password",
            )),
        );

        let error = job
            .cluster_dns_enabled()
            .await
            .expect_err("missing ConfigService must fail closed");
        assert!(error
            .to_string()
            .contains("ConfigService is not configured"));
    }

    #[test]
    fn builder_requires_config_service() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let error = MarkDeploymentCompleteJobBuilder::new()
            .deployment_id(42)
            .db(db)
            .container_deployer(Arc::new(RecordingDeployer::new()))
            .queue(Arc::new(NoopQueue))
            .encryption_service(Arc::new(temps_core::EncryptionService::new_from_password(
                "test-password",
            )))
            .build()
            .expect_err("production builder must reject a missing ConfigService");
        assert!(error.to_string().contains("config_service is required"));
    }

    #[tokio::test]
    async fn cluster_dns_config_failure_restores_last_successful_route() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let previous = insert_deployment(&db, project.id, env.id, "previous", "completed").await;
        let candidate = insert_deployment(&db, project.id, env.id, "candidate", "running").await;

        let mut active_env: environments::ActiveModel = env.clone().into();
        active_env.current_deployment_id = Set(Some(candidate.id));
        active_env.update(db.as_ref()).await.unwrap();

        let job = MarkDeploymentCompleteJob::new(
            "mark-complete".to_string(),
            candidate.id,
            db.clone(),
            Arc::new(RecordingDeployer::new()),
            Arc::new(NoopQueue),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "test-password",
            )),
        );
        let error = job
            .cluster_dns_enabled_or_reject(env.id, Some(previous.id))
            .await
            .expect_err("missing configuration must reject the promoted deployment");
        assert!(error.to_string().contains("deployment rolled back"));

        let environment = environments::Entity::find_by_id(env.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(environment.current_deployment_id, Some(previous.id));
        let candidate = deployments::Entity::find_by_id(candidate.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(candidate.state, "failed");
        assert!(candidate
            .cancelled_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("ConfigService is not configured")));
    }

    #[tokio::test]
    async fn cluster_dns_config_failure_does_not_clobber_newer_route() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let previous = insert_deployment(&db, project.id, env.id, "previous", "completed").await;
        let candidate = insert_deployment(&db, project.id, env.id, "candidate", "running").await;
        let newer = insert_deployment(&db, project.id, env.id, "newer", "completed").await;

        let mut active_env: environments::ActiveModel = env.clone().into();
        active_env.current_deployment_id = Set(Some(newer.id));
        active_env.update(db.as_ref()).await.unwrap();

        let job = MarkDeploymentCompleteJob::new(
            "mark-complete".to_string(),
            candidate.id,
            db.clone(),
            Arc::new(RecordingDeployer::new()),
            Arc::new(NoopQueue),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "test-password",
            )),
        );
        job.cluster_dns_enabled_or_reject(env.id, Some(previous.id))
            .await
            .expect_err("missing configuration must reject the stale candidate");

        let environment = environments::Entity::find_by_id(env.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(environment.current_deployment_id, Some(newer.id));
        let candidate = deployments::Entity::find_by_id(candidate.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(candidate.state, "failed");
    }

    #[tokio::test]
    async fn post_success_log_failure_does_not_fail_completed_job() -> Result<(), WorkflowError> {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let job = make_job(db, 42, Arc::new(RecordingDeployer::new()))
            .with_log_id("post-success.log".to_string())
            .with_log_service(Arc::new(temps_deployment_logs::LogService::new(
                "/dev/null".into(),
            )));
        let context = crate::test_utils::create_test_context(
            "post-success-bookkeeping".to_string(),
            42,
            7,
            9,
        );
        let completed_at = chrono::Utc::now();

        let result = job
            .successful_job_result(
                context,
                MarkCompleteOutput {
                    completed_at,
                    environment_id: 9,
                },
            )
            .await;

        assert_eq!(result.status, crate::workflow::JobStatus::Success);
        assert_eq!(
            result
                .context
                .get_output::<i32>("mark-complete", "deployment_id")?,
            Some(42)
        );
        assert_eq!(
            result
                .context
                .get_output::<i32>("mark-complete", "environment_id")?,
            Some(9)
        );
        Ok(())
    }

    #[tokio::test]
    async fn persist_compose_snapshot_preserves_concurrent_configuration_fields() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, environment) = seed_project_env(&db).await;
        let deployment =
            insert_deployment(&db, project.id, environment.id, "current", "completed").await;

        let concurrent_config = serde_json::json!({
            "preset": "docker-compose",
            "composeOverride": "services:\n  web:\n    ports: [\"8080:80\"]\n",
            "publicPorts": [{"service": "web", "port": 80}],
            "excludedServices": ["worker"]
        });
        let mut active_project: projects::ActiveModel = project.clone().into();
        active_project.preset_config = Set(Some(
            serde_json::from_value(concurrent_config.clone()).unwrap(),
        ));
        active_project.update(db.as_ref()).await.unwrap();
        let mut active_environment: environments::ActiveModel = environment.clone().into();
        active_environment.current_deployment_id = Set(Some(deployment.id));
        active_environment.update(db.as_ref()).await.unwrap();

        let job = make_job(
            db.clone(),
            deployment.id,
            Arc::new(RecordingDeployer::new()),
        );
        job.persist_compose_services(
            project.id,
            environment.id,
            vec![temps_entities::preset::ComposeServiceSnapshot {
                name: "web".to_string(),
                image: Some("example/web:latest".to_string()),
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        let saved = serde_json::to_value(
            projects::Entity::find_by_id(project.id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .preset_config
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            saved["composeOverride"],
            concurrent_config["composeOverride"]
        );
        assert_eq!(saved["publicPorts"], concurrent_config["publicPorts"]);
        assert_eq!(
            saved["excludedServices"],
            concurrent_config["excludedServices"]
        );
        assert_eq!(saved["composeServices"][0]["name"], "web");
    }

    #[tokio::test]
    async fn persist_compose_snapshot_skips_a_superseded_deployment() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, environment) = seed_project_env(&db).await;
        let superseded =
            insert_deployment(&db, project.id, environment.id, "superseded", "completed").await;
        let current =
            insert_deployment(&db, project.id, environment.id, "current", "completed").await;
        let original_config = serde_json::json!({
            "preset": "docker-compose",
            "composeServices": [{"name": "current-service"}]
        });
        let mut active_project: projects::ActiveModel = project.clone().into();
        active_project.preset_config = Set(Some(
            serde_json::from_value(original_config.clone()).unwrap(),
        ));
        active_project.update(db.as_ref()).await.unwrap();
        let mut active_environment: environments::ActiveModel = environment.clone().into();
        active_environment.current_deployment_id = Set(Some(current.id));
        active_environment.update(db.as_ref()).await.unwrap();

        let job = make_job(
            db.clone(),
            superseded.id,
            Arc::new(RecordingDeployer::new()),
        );
        job.persist_compose_services(
            project.id,
            environment.id,
            vec![temps_entities::preset::ComposeServiceSnapshot {
                name: "stale-service".to_string(),
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        let saved = serde_json::to_value(
            projects::Entity::find_by_id(project.id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .preset_config
                .unwrap(),
        )
        .unwrap();
        assert_eq!(saved["composeServices"][0]["name"], "current-service");
        assert!(
            !saved.to_string().contains("stale-service"),
            "superseded snapshot must not overwrite the current one"
        );
    }

    #[tokio::test]
    async fn test_promote_if_latest_rejects_cancelled_and_superseded_generations() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, environment) = seed_project_env(&db).await;
        let serving =
            insert_deployment(&db, project.id, environment.id, "serving", "completed").await;
        let mut active_environment: environments::ActiveModel = environment.clone().into();
        active_environment.current_deployment_id = Set(Some(serving.id));
        active_environment.update(db.as_ref()).await.unwrap();

        // A deployment cancelled before completion cannot claim the route.
        let cancelled =
            insert_deployment(&db, project.id, environment.id, "cancelled", "cancelled").await;
        let cancelled_job = make_job(db.clone(), cancelled.id, Arc::new(RecordingDeployer::new()));
        assert!(!cancelled_job
            .promote_if_latest(cancelled.id)
            .await
            .expect("cancelled promotion check"));

        // An older running generation also loses once newer work exists.
        let superseded =
            insert_deployment(&db, project.id, environment.id, "superseded", "running").await;
        let newer = insert_deployment(&db, project.id, environment.id, "newer", "pending").await;
        let superseded_job = make_job(
            db.clone(),
            superseded.id,
            Arc::new(RecordingDeployer::new()),
        );
        assert!(!superseded_job
            .promote_if_latest(superseded.id)
            .await
            .expect("superseded promotion check"));

        let environment = environments::Entity::find_by_id(environment.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            environment.current_deployment_id,
            Some(serving.id),
            "cancelled or superseded work must not replace the serving route"
        );
        let superseded = deployments::Entity::find_by_id(superseded.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(superseded.state, "stopped");
        let newer = deployments::Entity::find_by_id(newer.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(newer.state, "pending");
    }

    /// Fixture database, skipping only where no container can be started for
    /// it: a database that cannot be set up is a failure, not a pass.
    async fn fixture_database_or_skip() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping");
                None
            }
            Err(error) => panic!("fixture database: {error}"),
        }
    }

    /// Mark `deployment_id` as a Git push refused for want of an instance
    /// administrator, as the job processor records it.
    async fn mark_refused_for_instance_admin(db: &Arc<DbConnection>, deployment_id: i32) {
        let mut marker = serde_json::Map::new();
        marker.insert(
            crate::services::job_processor::REFUSED_DEPLOYMENT_CONTEXT_KEY.to_string(),
            serde_json::Value::String(
                crate::services::job_processor::REFUSED_INSTANCE_ADMIN_REQUIRED.to_string(),
            ),
        );
        deployments::Entity::update_many()
            .col_expr(
                deployments::Column::ContextVars,
                sea_orm::sea_query::Expr::value(serde_json::Value::Object(marker)),
            )
            .filter(deployments::Column::Id.eq(deployment_id))
            .exec(db.as_ref())
            .await
            .expect("mark the deployment refused");
    }

    /// A newer deployment marked as a refused Git push to a project only an
    /// instance administrator may deploy never ran and must not stop a
    /// running deployment from taking the route.
    #[tokio::test]
    async fn test_promote_if_latest_ignores_a_newer_refused_git_deployment() {
        let Some(test_db) = fixture_database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = seed_project_env(&db).await;
        let running =
            insert_deployment(&db, project.id, environment.id, "admin-deploy", "running").await;
        let refused =
            insert_deployment(&db, project.id, environment.id, "refused-push", "failed").await;
        mark_refused_for_instance_admin(&db, refused.id).await;
        let job = make_job(db.clone(), running.id, Arc::new(RecordingDeployer::new()));

        assert!(job
            .promote_if_latest(running.id)
            .await
            .expect("promotion check"));

        let environment = environments::Entity::find_by_id(environment.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            environment.current_deployment_id,
            Some(running.id),
            "the running deployment takes the route despite the refused push {}",
            refused.id
        );
        let running = deployments::Entity::find_by_id(running.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(running.state, "running");
    }

    /// A source upload kept as failed because it could not be planned or
    /// queued never started. It must not stop an earlier deployment, still
    /// building when the upload came in, from taking the route once it
    /// finishes.
    #[tokio::test]
    async fn test_promote_if_latest_ignores_a_newer_source_upload_that_never_started() {
        let Some(test_db) = fixture_database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = seed_project_env(&db).await;
        let building =
            insert_deployment(&db, project.id, environment.id, "still-building", "running").await;
        let upload =
            insert_deployment(&db, project.id, environment.id, "kept-upload", "pending").await;
        let mut kept: deployments::ActiveModel = upload.into();
        kept.upload_request_id = Set(Some("upload-attempt-1".to_string()));
        let upload = kept
            .update(db.as_ref())
            .await
            .expect("set upload_request_id");
        let temp_dir = std::env::temp_dir().join(format!("kept_upload_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");
        let (queue, _receiver) = temps_queue::BroadcastQueueService::create_broadcast_channel(100);
        let executor = crate::services::workflow_execution_service::tests::service_publishing_to(
            db.clone(),
            Arc::new(queue) as Arc<dyn temps_core::JobQueue>,
        )
        .await
        .expect("workflow executor");
        crate::services::uploaded_source::abandon_uploaded_source(
            &db,
            &Arc::new(temps_deployment_logs::LogService::new(temp_dir.clone())),
            &executor,
            &upload,
            0,
            &temp_dir.join("never-written.zip"),
            "Queueing the deployment failed: queue closed".to_string(),
        )
        .await;
        std::fs::remove_dir_all(&temp_dir).ok();
        let upload = deployments::Entity::find_by_id(upload.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("the upload is kept");
        assert_eq!(upload.state, "failed");

        let job = make_job(db.clone(), building.id, Arc::new(RecordingDeployer::new()));
        assert!(
            job.promote_if_latest(building.id)
                .await
                .expect("promotion check"),
            "the kept upload {} never started and supersedes nothing",
            upload.id
        );
        let environment = environments::Entity::find_by_id(environment.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(environment.current_deployment_id, Some(building.id));
    }

    /// Only the refusal marker exempts a newer deployment. A newer failed
    /// deployment without it (a rollback or promotion that failed before
    /// planning jobs) still supersedes a running one, and newer pending work
    /// still wins over a running deployment even when a refusal sits between
    /// them.
    #[tokio::test]
    async fn test_promote_if_latest_still_yields_to_newer_unmarked_or_pending_work() {
        let Some(test_db) = fixture_database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment) = seed_project_env(&db).await;

        // An unmarked failed deployment with no jobs supersedes.
        let first =
            insert_deployment(&db, project.id, environment.id, "first-running", "running").await;
        let unmarked =
            insert_deployment(&db, project.id, environment.id, "failed-rollback", "failed").await;
        let first_job = make_job(db.clone(), first.id, Arc::new(RecordingDeployer::new()));
        assert!(
            !first_job
                .promote_if_latest(first.id)
                .await
                .expect("promotion check behind an unmarked failure"),
            "a newer unmarked failed deployment {} must still supersede",
            unmarked.id
        );

        // Newer pending work wins even with a refusal before it.
        let second =
            insert_deployment(&db, project.id, environment.id, "second-running", "running").await;
        let refused =
            insert_deployment(&db, project.id, environment.id, "refused-push", "failed").await;
        mark_refused_for_instance_admin(&db, refused.id).await;
        let pending =
            insert_deployment(&db, project.id, environment.id, "newer-pending", "pending").await;
        let second_job = make_job(db.clone(), second.id, Arc::new(RecordingDeployer::new()));
        assert!(
            !second_job
                .promote_if_latest(second.id)
                .await
                .expect("promotion check behind pending work"),
            "newer pending deployment {} must still win",
            pending.id
        );

        let environment = environments::Entity::find_by_id(environment.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(environment.current_deployment_id, None);
        for superseded in [first.id, second.id] {
            let row = deployments::Entity::find_by_id(superseded)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.state, "stopped", "deployment {superseded}");
        }
    }

    #[tokio::test]
    async fn the_content_an_image_resolved_to_is_stored_before_the_deployment_is_current() {
        // Skipped only where no container can be started for the database:
        // a database that cannot be set up is a failure, not a pass.
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping");
                return;
            }
            Err(error) => panic!("fixture database: {error}"),
        };
        let db = test_db.connection_arc();
        let (project, environment) = seed_project_env(&db).await;
        let deployment =
            insert_deployment(&db, project.id, environment.id, "from-image", "running").await;
        let mut named: deployments::ActiveModel = deployment.clone().into();
        named.metadata = Set(Some(deployments::DeploymentMetadata {
            external_image_ref: Some("registry.example.com/acme/app:1.0.0".to_string()),
            ..Default::default()
        }));
        named.update(db.as_ref()).await.unwrap();
        let job = make_job(
            db.clone(),
            deployment.id,
            Arc::new(RecordingDeployer::new()),
        );
        let stored = || async {
            deployments::Entity::find_by_id(deployment.id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
        };
        let image_id = format!("sha256:{}", "c".repeat(64));

        // A pull that reports no content (a worker node pulled the image
        // itself) records nothing.
        job.record_pulled_image("").await.expect("nothing to store");
        job.record_pulled_image("external-7")
            .await
            .expect("nothing to store");
        assert_eq!(
            stored()
                .await
                .metadata
                .and_then(|metadata| metadata.pulled_image_id),
            None
        );

        // Something else changes the metadata after this job read the row.
        use sea_orm::ConnectionTrait as _;
        db.execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "UPDATE deployments SET metadata = (metadata::jsonb || \
                 jsonb_build_object('healthCheckPath', '/health'))::json WHERE id = $1",
            [deployment.id.into()],
        ))
        .await
        .unwrap();

        job.record_pulled_image(&image_id).await.expect("stored");
        // Recording it again, as a retried job does, changes nothing.
        job.record_pulled_image(&image_id).await.expect("stored");

        let after = stored().await;
        let metadata = after.metadata.expect("metadata");
        assert_eq!(
            metadata.pulled_image_id.as_deref(),
            Some(image_id.as_str()),
            "a reader acting on the switch must already find the content"
        );
        assert_eq!(
            metadata.external_image_ref.as_deref(),
            Some("registry.example.com/acme/app:1.0.0"),
            "what the row already said is kept"
        );
        assert_eq!(
            metadata.health_check_path.as_deref(),
            Some("/health"),
            "a change made after the job read the row is not overwritten"
        );
        assert_eq!(after.state, "running", "nothing else is written");
        let environment = environments::Entity::find_by_id(environment.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            environment.current_deployment_id,
            Some(deployment.id),
            "the deployment is not current yet"
        );
    }

    #[tokio::test]
    async fn test_finalize_current_routed_generation_with_newer_work_in_flight() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, environment) = seed_project_env(&db).await;
        let routed = insert_deployment(&db, project.id, environment.id, "routed", "running").await;
        let mut active_environment: environments::ActiveModel = environment.clone().into();
        active_environment.current_deployment_id = Set(Some(routed.id));
        active_environment.update(db.as_ref()).await.unwrap();

        // Both states represent newer work that may build in parallel while
        // the currently routed deployment finishes its completion bookkeeping.
        let newer_pending =
            insert_deployment(&db, project.id, environment.id, "newer-pending", "pending").await;
        let newer_running =
            insert_deployment(&db, project.id, environment.id, "newer-running", "running").await;

        let job = make_job(db.clone(), routed.id, Arc::new(RecordingDeployer::new()));

        // Act
        let finalized = job
            .finalize_if_current_and_latest(routed.id, chrono::Utc::now())
            .await
            .expect("finalize routed generation");

        // Assert
        assert!(finalized);
        let routed = deployments::Entity::find_by_id(routed.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(routed.state, "completed");
        assert!(routed.finished_at.is_some());
        assert_eq!(routed.ready_at, routed.finished_at);
        let environment = environments::Entity::find_by_id(environment.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(environment.current_deployment_id, Some(routed.id));
        let newer_pending = deployments::Entity::find_by_id(newer_pending.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        let newer_running = deployments::Entity::find_by_id(newer_running.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(newer_pending.state, "pending");
        assert_eq!(newer_running.state, "running");
    }

    #[tokio::test]
    async fn test_reject_unusable_deployment_restores_last_successful_route() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let previous = insert_deployment(&db, project.id, env.id, "previous", "completed").await;
        let current = insert_deployment(&db, project.id, env.id, "current", "running").await;

        let mut active_env: environments::ActiveModel = env.clone().into();
        active_env.current_deployment_id = Set(Some(current.id));
        active_env.update(db.as_ref()).await.unwrap();

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), current.id, deployer);
        job.reject_unusable_deployment(
            env.id,
            Some(previous.id),
            "Public URL returned HTTP 503",
            true,
        )
        .await
        .unwrap();

        let environment = environments::Entity::find_by_id(env.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(environment.current_deployment_id, Some(previous.id));
        assert!(environment.sleeping);

        let deployment = deployments::Entity::find_by_id(current.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(deployment.state, "failed");
        assert_eq!(
            deployment.cancelled_reason.as_deref(),
            Some("Public URL returned HTTP 503")
        );
        assert!(deployment.finished_at.is_some());
    }

    #[tokio::test]
    async fn test_reject_unusable_deployment_does_not_clobber_newer_route() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let previous = insert_deployment(&db, project.id, env.id, "previous", "completed").await;
        let rejected = insert_deployment(&db, project.id, env.id, "rejected", "running").await;
        let newer = insert_deployment(&db, project.id, env.id, "newer", "completed").await;

        let mut active_env: environments::ActiveModel = env.clone().into();
        active_env.current_deployment_id = Set(Some(newer.id));
        active_env.update(db.as_ref()).await.unwrap();

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), rejected.id, deployer);
        job.reject_unusable_deployment(env.id, Some(previous.id), "HTTP 503", true)
            .await
            .unwrap();

        let environment = environments::Entity::find_by_id(env.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(environment.current_deployment_id, Some(newer.id));
        assert!(!environment.sleeping);

        let rejected = deployments::Entity::find_by_id(rejected.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rejected.state, "failed");
    }

    #[tokio::test]
    async fn test_reject_unusable_deployment_preserves_concurrent_cancellation() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let previous = insert_deployment(&db, project.id, env.id, "previous", "completed").await;
        let candidate = insert_deployment(&db, project.id, env.id, "candidate", "cancelled").await;
        let cancellation_reason = "Cancelled because a newer push arrived";

        let mut active_candidate: deployments::ActiveModel = candidate.clone().into();
        active_candidate.cancelled_reason = Set(Some(cancellation_reason.to_string()));
        active_candidate.update(db.as_ref()).await.unwrap();
        let mut active_env: environments::ActiveModel = env.clone().into();
        active_env.current_deployment_id = Set(Some(candidate.id));
        active_env.update(db.as_ref()).await.unwrap();

        let job = make_job(db.clone(), candidate.id, Arc::new(RecordingDeployer::new()));
        job.reject_unusable_deployment(env.id, Some(previous.id), "Late readiness failure", false)
            .await
            .unwrap();

        let environment = environments::Entity::find_by_id(env.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(environment.current_deployment_id, Some(previous.id));
        let candidate = deployments::Entity::find_by_id(candidate.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(candidate.state, "cancelled");
        assert_eq!(
            candidate.cancelled_reason.as_deref(),
            Some(cancellation_reason)
        );
    }

    #[tokio::test]
    async fn test_reject_unusable_deployment_preserves_concurrent_supersession() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let previous = insert_deployment(&db, project.id, env.id, "previous", "completed").await;
        let candidate = insert_deployment(&db, project.id, env.id, "candidate", "stopped").await;
        let supersession_reason = "Superseded by rollback deployment";

        let mut active_candidate: deployments::ActiveModel = candidate.clone().into();
        active_candidate.cancelled_reason = Set(Some(supersession_reason.to_string()));
        active_candidate.update(db.as_ref()).await.unwrap();
        let mut active_env: environments::ActiveModel = env.clone().into();
        active_env.current_deployment_id = Set(Some(candidate.id));
        active_env.update(db.as_ref()).await.unwrap();

        let job = make_job(db.clone(), candidate.id, Arc::new(RecordingDeployer::new()));
        job.reject_unusable_deployment(env.id, Some(previous.id), "Late readiness failure", false)
            .await
            .unwrap();

        let environment = environments::Entity::find_by_id(env.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(environment.current_deployment_id, Some(previous.id));
        let candidate = deployments::Entity::find_by_id(candidate.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(candidate.state, "stopped");
        assert_eq!(
            candidate.cancelled_reason.as_deref(),
            Some(supersession_reason)
        );
    }

    #[tokio::test]
    async fn test_cleanup_rejected_deployment_removes_all_registered_containers() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let rejected = insert_deployment(&db, project.id, env.id, "rejected", "failed").await;
        insert_container(&db, rejected.id, "rejected-web").await;
        insert_container(&db, rejected.id, "rejected-db").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), rejected.id, deployer.clone());
        job.cleanup_rejected_deployment().await.unwrap();

        let mut stopped = deployer.stopped.lock().unwrap().clone();
        stopped.sort();
        assert_eq!(stopped, ["rejected-db", "rejected-web"]);
        let mut removed = deployer.removed.lock().unwrap().clone();
        removed.sort();
        assert_eq!(removed, ["rejected-db", "rejected-web"]);

        let active_containers = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.eq(rejected.id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .count(db.as_ref())
            .await
            .unwrap();
        assert_eq!(active_containers, 0);
    }

    /// The core scalability fix: a previous "completed" deployment is torn down
    /// AND flipped to "stopped", so it no longer matches the teardown scan on
    /// subsequent passes. Without the flip it would be re-scanned forever.
    #[tokio::test]
    async fn test_teardown_flips_previous_completed_to_stopped() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();

        let (project, env) = seed_project_env(&db).await;

        // Previous completed deployment + its container.
        let prev = insert_deployment(&db, project.id, env.id, "prev-deploy", "completed").await;
        insert_container(&db, prev.id, "prev-container").await;
        let _ = project;

        // The new (current) deployment — already marked completed by the time
        // teardown runs.
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), new.id, deployer.clone());

        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        // The previous deployment is now "stopped" and won't be re-scanned.
        let prev_after = deployments::Entity::find_by_id(prev.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prev_after.state, "stopped");

        // The new/current deployment is untouched (still completed).
        let new_after = deployments::Entity::find_by_id(new.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(new_after.state, "completed");

        // Its container was stopped and removed.
        assert_eq!(
            deployer.stopped.lock().unwrap().as_slice(),
            ["prev-container"]
        );
        assert_eq!(
            deployer.removed.lock().unwrap().as_slice(),
            ["prev-container"]
        );

        // A second teardown pass finds nothing to do — proving the scan is
        // bounded and "stopped" deployments are not re-processed.
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;
        assert_eq!(
            deployer.stopped.lock().unwrap().len(),
            1,
            "stopped deployment must not be re-torn-down on the next pass"
        );
    }

    /// #1806: a superseded deployment's containers drain for the stop timeout
    /// the environment sets, else the project's, else the default 10 s.
    #[tokio::test]
    async fn test_teardown_stops_previous_containers_with_the_configured_grace() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;

        async fn graces_after_a_deploy(
            db: &Arc<DbConnection>,
            project_id: i32,
            environment_id: i32,
            round: &str,
        ) -> Vec<(String, std::time::Duration)> {
            let prev = insert_deployment(
                db,
                project_id,
                environment_id,
                &format!("prev-{round}"),
                "completed",
            )
            .await;
            insert_container(db, prev.id, &format!("prev-container-{round}")).await;
            let new = insert_deployment(
                db,
                project_id,
                environment_id,
                &format!("new-{round}"),
                "completed",
            )
            .await;
            let deployer = Arc::new(RecordingDeployer::new());
            let job = make_job(db.clone(), new.id, deployer.clone());
            job.cancel_previous_deployments(environment_id, new.created_at)
                .await;
            let graces = deployer.stop_graces.lock().unwrap().clone();
            // Leave only `new` live, so the next round starts clean.
            deployments::Entity::update_many()
                .col_expr(
                    deployments::Column::State,
                    sea_orm::sea_query::Expr::value("stopped"),
                )
                .filter(deployments::Column::EnvironmentId.eq(environment_id))
                .exec(db.as_ref())
                .await
                .unwrap();
            graces
        }

        // Nothing configured: the 10 s Temps has always used.
        assert_eq!(
            graces_after_a_deploy(&db, project.id, env.id, "default").await,
            [(
                "prev-container-default".to_string(),
                std::time::Duration::from_secs(10)
            )]
        );

        // The project's stop timeout.
        let mut active: projects::ActiveModel = project.clone().into();
        active.deployment_config = Set(Some(temps_entities::deployment_config::DeploymentConfig {
            stop_timeout_seconds: Some(120),
            ..Default::default()
        }));
        active.update(db.as_ref()).await.unwrap();
        assert_eq!(
            graces_after_a_deploy(&db, project.id, env.id, "project").await,
            [(
                "prev-container-project".to_string(),
                std::time::Duration::from_secs(120)
            )]
        );

        // An environment override wins over the project.
        let mut active: environments::ActiveModel = env.clone().into();
        active.deployment_config = Set(Some(temps_entities::deployment_config::DeploymentConfig {
            stop_timeout_seconds: Some(30),
            ..Default::default()
        }));
        active.update(db.as_ref()).await.unwrap();
        assert_eq!(
            graces_after_a_deploy(&db, project.id, env.id, "environment").await,
            [(
                "prev-container-environment".to_string(),
                std::time::Duration::from_secs(30)
            )]
        );
    }

    /// Regression: a previous deployment whose container could not be removed
    /// used to be flipped to "stopped" anyway. "stopped" deployments are never
    /// swept again, so the container row stayed live forever and the health
    /// monitor reported the leftover exited container as a crash on every
    /// poll. The deployment must stay sweepable until teardown succeeds.
    /// The stop-and-remove helper tears down every superseded container, not
    /// only a rejected deployment's, so its failure must not call the
    /// container rejected: the sweep logs it as the teardown failure.
    #[tokio::test]
    async fn a_failed_container_removal_does_not_call_the_container_rejected() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let deployer = Arc::new(RecordingDeployer::new());
        deployer
            .fail_remove
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let job = make_job(db, 42, deployer.clone());

        let error = job
            .stop_and_remove_container(
                deployer.as_ref(),
                "prev-container",
                std::time::Duration::from_secs(10),
            )
            .await
            .expect_err("a refused removal is an error");

        assert_eq!(
            error,
            "Failed to remove container prev-container: Other error: removal of container \
             prev-container is already in progress"
        );
    }

    #[tokio::test]
    async fn test_failed_teardown_keeps_previous_deployment_sweepable() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let prev = insert_deployment(&db, project.id, env.id, "prev-deploy", "completed").await;
        let prev_container = insert_container(&db, prev.id, "prev-container").await;
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        deployer
            .fail_remove
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let job = make_job(db.clone(), new.id, deployer.clone());

        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        let prev_after = deployments::Entity::find_by_id(prev.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            prev_after.state, "completed",
            "a deployment with an unremoved container must stay in the teardown sweep"
        );
        let row = deployment_containers::Entity::find_by_id(prev_container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert!(row.deleted_at.is_none(), "the container still exists");

        // The next deployment's sweep retries and, once removal succeeds,
        // retires both the container row and the deployment.
        deployer
            .fail_remove
            .store(false, std::sync::atomic::Ordering::SeqCst);
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        assert_eq!(
            deployer.removed.lock().unwrap().as_slice(),
            ["prev-container"]
        );
        let row = deployment_containers::Entity::find_by_id(prev_container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert!(row.deleted_at.is_some());
        let prev_after = deployments::Entity::find_by_id(prev.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prev_after.state, "stopped");
    }

    /// A deploy must leave nothing of an older paused deployment running, even
    /// a container whose row claims it stopped (a pause used to record that
    /// without having reached the container). It stays resumable: stopped,
    /// never removed, and the deployment stays paused. A paused deployment
    /// newer than the one finishing is not this deploy's to touch.
    #[tokio::test]
    async fn test_sweep_stops_but_keeps_containers_of_older_paused_deployments() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let paused = insert_deployment(&db, project.id, env.id, "paused-deploy", "paused").await;
        let still_running = insert_container(&db, paused.id, "paused-running").await;
        let claims_stopped = insert_container(&db, paused.id, "paused-claims-stopped").await;
        let mut active: deployment_containers::ActiveModel = claims_stopped.clone().into();
        active.status = Set(Some("stopped".to_string()));
        active.update(db.as_ref()).await.unwrap();
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;
        let newer = insert_deployment(&db, project.id, env.id, "newer-deploy", "paused").await;
        insert_container(&db, newer.id, "newer-paused").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), new.id, deployer.clone());
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        let mut stopped = deployer.stopped.lock().unwrap().clone();
        stopped.sort();
        assert_eq!(stopped, ["paused-claims-stopped", "paused-running"]);
        assert!(
            deployer.removed.lock().unwrap().is_empty(),
            "a paused deployment must stay resumable"
        );
        let paused_after = deployments::Entity::find_by_id(paused.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(paused_after.state, "paused");
        let row = deployment_containers::Entity::find_by_id(still_running.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status.as_deref(), Some("stopped"));
        assert!(row.finished_at.is_some());
        assert!(row.deleted_at.is_none());
    }

    /// A microVM paused before pause refused them has no stopped state: the
    /// only way to leave it not running next to the new deployment is to
    /// retire it through the plane, and Docker is never asked about it.
    #[tokio::test]
    async fn test_sweep_retires_a_micro_vm_replica_of_a_paused_deployment() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let paused = insert_deployment(&db, project.id, env.id, "paused-deploy", "paused").await;
        let container = insert_container(&db, paused.id, "paused-vm").await;
        let plane =
            crate::services::services::tests::plane_with_micro_vm_replica(&db, &paused, &container)
                .await
                .unwrap();
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), new.id, deployer.clone()).with_workload_plane(plane);
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        assert!(deployer.stopped.lock().unwrap().is_empty());
        let workload = crate::services::plane_deployer::deployment_replica_workload(
            db.as_ref(),
            paused.id,
            "paused-vm",
        )
        .await
        .unwrap()
        .expect("the replica's workload");
        assert!(workload.retired, "the plane retired the microVM");
        let row = deployment_containers::Entity::find_by_id(container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert!(row.deleted_at.is_some());
    }

    /// A stop that fails leaves the row saying what is true, so the next
    /// deploy tries again.
    #[tokio::test]
    async fn test_sweep_keeps_paused_container_running_when_its_stop_fails() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let paused = insert_deployment(&db, project.id, env.id, "paused-deploy", "paused").await;
        let container = insert_container(&db, paused.id, "paused-running").await;
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        deployer
            .fail_stop
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let job = make_job(db.clone(), new.id, deployer.clone());
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        let row = deployment_containers::Entity::find_by_id(container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status.as_deref(), Some("running"));
        assert!(row.finished_at.is_none());

        deployer
            .fail_stop
            .store(false, std::sync::atomic::Ordering::SeqCst);
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;
        assert_eq!(
            deployer.stopped.lock().unwrap().as_slice(),
            ["paused-running"]
        );
        let row = deployment_containers::Entity::find_by_id(container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status.as_deref(), Some("stopped"));
    }

    /// Without a plane nothing here can retire a microVM, and Docker would
    /// answer 404 for it. The row must keep saying the replica runs, so the next
    /// deployment asks again, rather than the 404 reading as stopped.
    #[tokio::test]
    async fn test_sweep_without_a_plane_keeps_a_micro_vm_replica_for_a_later_retry() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let paused = insert_deployment(&db, project.id, env.id, "paused-deploy", "paused").await;
        let container = insert_container(&db, paused.id, "paused-vm").await;
        crate::services::services::tests::plane_with_micro_vm_replica(&db, &paused, &container)
            .await
            .unwrap();
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), new.id, deployer.clone());
        job.stop_paused_deployments(env.id, new.created_at).await;

        assert!(deployer.stopped.lock().unwrap().is_empty());
        let row = deployment_containers::Entity::find_by_id(container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status.as_deref(), Some("running"));
        assert!(row.deleted_at.is_none());
        let workload = crate::services::plane_deployer::deployment_replica_workload(
            db.as_ref(),
            paused.id,
            "paused-vm",
        )
        .await
        .unwrap()
        .expect("the replica's workload");
        assert!(!workload.retired);
    }

    /// A state something else moved the deployment to during an incomplete
    /// pause is neither overwritten nor misreported, and no retry is advised
    /// that a pause would refuse.
    #[tokio::test]
    async fn test_incomplete_pause_reports_the_state_a_concurrent_change_left() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let live = insert_deployment(&db, project.id, env.id, "live-deploy", "deployed").await;
        insert_container(&db, live.id, "cannot-stop").await;

        let deployer = Arc::new(RecordingDeployer::new());
        deployer
            .fail_stop
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let stops = deployer.hold_stops();
        let service = crate::services::services::tests::create_cleanup_service_for_test(
            db.clone(),
            deployer.clone(),
        );
        let (project_id, live_id) = (project.id, live.id);
        let pause =
            tokio::spawn(async move { service.pause_deployment(project_id, live_id).await });
        stops.reached().await;

        deployments::Entity::update_many()
            .col_expr(deployments::Column::State, Expr::value("stopped"))
            .filter(deployments::Column::Id.eq(live.id))
            .exec(db.as_ref())
            .await
            .unwrap();
        stops.released.notify_one();

        let error = pause.await.unwrap().expect_err("the stop failed");
        let message = error.to_string();
        assert!(message.contains("'stopped'"), "{message}");
        assert!(!message.contains("pause it again"), "{message}");
        let after = deployments::Entity::find_by_id(live.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, "stopped");
    }

    /// A resume leaves a deployment "deployed", and a later deploy supersedes it
    /// like any other: nothing else would ever stop its containers.
    #[tokio::test]
    async fn test_teardown_includes_an_older_resumed_deployment() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let resumed =
            insert_deployment(&db, project.id, env.id, "resumed-deploy", "deployed").await;
        let container = insert_container(&db, resumed.id, "resumed-container").await;
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), new.id, deployer.clone());
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        assert_eq!(*deployer.removed.lock().unwrap(), ["resumed-container"]);
        let after = deployments::Entity::find_by_id(resumed.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, "stopped");
        let row = deployment_containers::Entity::find_by_id(container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert!(row.deleted_at.is_some());
    }

    /// A deployment paused after a sweep selected it must keep its containers,
    /// or a resume has nothing to start. So the sweep holds the lifecycle lock
    /// while it removes containers, and reads the state again under it.
    #[tokio::test]
    async fn test_teardown_keeps_a_deployment_paused_after_it_was_selected() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let older = insert_deployment(&db, project.id, env.id, "older-deploy", "deployed").await;
        let older_container = insert_container(&db, older.id, "older-container").await;
        let newer = insert_deployment(&db, project.id, env.id, "newer-deploy", "deployed").await;
        insert_container(&db, newer.id, "newer-container").await;
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        // Newest first, so holding this stop leaves `older` selected but not
        // yet torn down, which is where a pause can land.
        let deployer = Arc::new(RecordingDeployer::new());
        let stops = deployer.hold_stops();
        let job = make_job(db.clone(), new.id, deployer.clone());
        let (env_id, new_created_at) = (env.id, new.created_at);
        let sweep = tokio::spawn(async move {
            job.cancel_previous_deployments(env_id, new_created_at)
                .await;
        });
        stops.reached().await;
        assert!(
            environment_lifecycle_lock(env.id).try_lock().is_err(),
            "removing containers must hold the lock a pause takes"
        );

        deployments::Entity::update_many()
            .col_expr(deployments::Column::State, Expr::value("paused"))
            .filter(deployments::Column::Id.eq(older.id))
            .exec(db.as_ref())
            .await
            .unwrap();
        *deployer.stop_gate.lock().unwrap() = None;
        stops.released.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(120), sweep)
            .await
            .expect("the sweep finishes")
            .unwrap();

        assert_eq!(*deployer.removed.lock().unwrap(), ["newer-container"]);
        let older_row = deployment_containers::Entity::find_by_id(older_container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert!(older_row.deleted_at.is_none());
        let older_after = deployments::Entity::find_by_id(older.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(older_after.state, "paused");
    }

    /// A sweep that read "paused" must finish before a resume starts anything:
    /// otherwise its stop lands on the container the resume just started, and
    /// a "deployed" deployment has nothing running.
    #[tokio::test]
    async fn test_resume_waits_for_a_sweep_stopping_the_same_deployment() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let paused = insert_deployment(&db, project.id, env.id, "paused-deploy", "paused").await;
        let container = insert_container(&db, paused.id, "raced").await;
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let stops = deployer.hold_stops();
        let job = make_job(db.clone(), new.id, deployer.clone());
        let new_created_at = new.created_at;
        let env_id = env.id;
        let sweep = tokio::spawn(async move {
            job.stop_paused_deployments(env_id, new_created_at).await;
        });
        stops.reached().await;

        let service = crate::services::services::tests::create_cleanup_service_for_test(
            db.clone(),
            deployer.clone(),
        );
        let (project_id, paused_id) = (project.id, paused.id);
        let resume =
            tokio::spawn(async move { service.resume_deployment(project_id, paused_id).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            deployer.started.lock().unwrap().is_empty(),
            "a resume must not start a container a sweep is stopping"
        );

        stops.released.notify_one();
        sweep.await.unwrap();
        resume.await.unwrap().unwrap();

        assert_eq!(
            *deployer.operations.lock().unwrap(),
            ["stop raced", "start raced"]
        );
        let row = deployment_containers::Entity::find_by_id(container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status.as_deref(), Some("running"));
        let deployment = deployments::Entity::find_by_id(paused.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(deployment.state, "deployed");
    }

    /// A sweep arriving during a resume reads the state only once the resume
    /// is done, so it finds nothing paused to stop.
    #[tokio::test]
    async fn test_sweep_leaves_alone_a_deployment_being_resumed() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let paused = insert_deployment(&db, project.id, env.id, "paused-deploy", "paused").await;
        insert_container(&db, paused.id, "resumed").await;
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let starts = deployer.hold_starts();
        let service = crate::services::services::tests::create_cleanup_service_for_test(
            db.clone(),
            deployer.clone(),
        );
        let (project_id, paused_id) = (project.id, paused.id);
        let resume =
            tokio::spawn(async move { service.resume_deployment(project_id, paused_id).await });
        starts.reached().await;

        let job = make_job(db.clone(), new.id, deployer.clone());
        let new_created_at = new.created_at;
        let env_id = env.id;
        let sweep = tokio::spawn(async move {
            job.stop_paused_deployments(env_id, new_created_at).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        starts.released.notify_one();
        resume.await.unwrap().unwrap();
        sweep.await.unwrap();

        assert_eq!(*deployer.operations.lock().unwrap(), ["start resumed"]);
    }

    /// A resume arriving while a pause is stopping waits for it, so the pause's
    /// stop cannot land after the resume's start.
    #[tokio::test]
    async fn test_resume_waits_for_a_pause_in_progress() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let live = insert_deployment(&db, project.id, env.id, "live-deploy", "deployed").await;
        insert_container(&db, live.id, "paused-then-resumed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let stops = deployer.hold_stops();
        let service = Arc::new(
            crate::services::services::tests::create_cleanup_service_for_test(
                db.clone(),
                deployer.clone(),
            ),
        );
        let (project_id, live_id) = (project.id, live.id);
        let pausing = service.clone();
        let pause =
            tokio::spawn(async move { pausing.pause_deployment(project_id, live_id).await });
        stops.reached().await;

        let resuming = service.clone();
        let resume =
            tokio::spawn(async move { resuming.resume_deployment(project_id, live_id).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            deployer.started.lock().unwrap().is_empty(),
            "a resume must not start a container a pause is stopping"
        );

        stops.released.notify_one();
        pause.await.unwrap().unwrap();
        resume.await.unwrap().unwrap();
        assert_eq!(
            *deployer.operations.lock().unwrap(),
            ["stop paused-then-resumed", "start paused-then-resumed"]
        );
    }

    /// A deployment with many replicas does not hit its runtime with all of
    /// the stops at once, but they do still overlap.
    #[tokio::test]
    async fn test_pause_and_sweep_bound_how_many_replicas_they_stop_at_once() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let replicas = MAX_CONCURRENT_REPLICA_STOPS * 3;
        let assert_bounded = |deployer: &RecordingDeployer, operation: &str| {
            assert_eq!(deployer.stopped.lock().unwrap().len(), replicas);
            let most = deployer
                .most_stops_in_flight
                .load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(
                most, MAX_CONCURRENT_REPLICA_STOPS,
                "{operation} stopped {most} replicas at once"
            );
        };
        let slow_deployer = || {
            let deployer = RecordingDeployer::new();
            *deployer.stop_delay.lock().unwrap() = Some(std::time::Duration::from_millis(20));
            Arc::new(deployer)
        };

        let live = insert_deployment(&db, project.id, env.id, "live-deploy", "deployed").await;
        for replica in 0..replicas {
            insert_container(&db, live.id, &format!("live-{replica}")).await;
        }
        let deployer = slow_deployer();
        let service = crate::services::services::tests::create_cleanup_service_for_test(
            db.clone(),
            deployer.clone(),
        );
        service.pause_deployment(project.id, live.id).await.unwrap();
        assert_bounded(&deployer, "a pause");

        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;
        let deployer = slow_deployer();
        let job = make_job(db.clone(), new.id, deployer.clone());
        job.stop_paused_deployments(env.id, new.created_at).await;
        assert_bounded(&deployer, "a sweep");
    }

    /// A worker's container is never looked for on this host: if the worker
    /// cannot be reached, nothing is stopped and nothing is recorded.
    #[tokio::test]
    async fn test_sweep_never_stops_a_worker_container_on_the_local_runtime() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let paused = insert_deployment(&db, project.id, env.id, "paused-deploy", "paused").await;
        let container = insert_container(&db, paused.id, "paused-on-worker").await;
        // No agent token, so this worker can never be dialled.
        let node = nodes::ActiveModel {
            name: Set("worker-unreachable".to_string()),
            token_hash: Set("unused".to_string()),
            token_encrypted: Set(None),
            address: Set("https://127.0.0.1:1".to_string()),
            private_address: Set("127.0.0.1".to_string()),
            role: Set("worker".to_string()),
            status: Set("offline".to_string()),
            labels: Set(serde_json::json!({})),
            capacity: Set(serde_json::json!({})),
            dns_resolver_consecutive_failures: Set(0),
            build_limits: Set(None),
            public_ingress_enabled: Set(false),
            public_ingress_unsupported_reasons: Set(serde_json::json!([])),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let mut active: deployment_containers::ActiveModel = container.clone().into();
        active.node_id = Set(Some(node.id));
        active.update(db.as_ref()).await.unwrap();
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), new.id, deployer.clone());
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        assert!(deployer.stopped.lock().unwrap().is_empty());
        let row = deployment_containers::Entity::find_by_id(container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status.as_deref(), Some("running"));
    }

    /// A container that is already gone from Docker (pruned, removed by hand)
    /// can never be removed, so treating that as a failure would keep its
    /// deployment in the sweep forever. It counts as torn down.
    #[tokio::test]
    async fn test_teardown_of_already_removed_container_completes() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let prev = insert_deployment(&db, project.id, env.id, "prev-deploy", "completed").await;
        let prev_container = insert_container(&db, prev.id, "gone-container").await;
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        deployer
            .container_missing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let job = make_job(db.clone(), new.id, deployer.clone());
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        let row = deployment_containers::Entity::find_by_id(prev_container.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert!(row.deleted_at.is_some());
        let prev_after = deployments::Entity::find_by_id(prev.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prev_after.state, "stopped");
    }

    /// When another sweep (the workflow's post-deploy teardown) retires every
    /// container row between passes, the deployment has nothing left to
    /// remove. It must still be flipped to "stopped" rather than being skipped
    /// as "ownership cannot be verified" and re-scanned forever.
    #[tokio::test]
    async fn test_deployment_with_only_retired_containers_is_stopped() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (project, env) = seed_project_env(&db).await;
        let prev = insert_deployment(&db, project.id, env.id, "prev-deploy", "completed").await;
        let prev_container = insert_container(&db, prev.id, "prev-container").await;
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        deployer
            .fail_remove
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let job = make_job(db.clone(), new.id, deployer.clone());
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;
        assert_eq!(
            deployments::Entity::find_by_id(prev.id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .state,
            "completed"
        );

        // Another sweep retires the row in the meantime.
        let mut retired: deployment_containers::ActiveModel =
            deployment_containers::Entity::find_by_id(prev_container.id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .into();
        retired.deleted_at = Set(Some(chrono::Utc::now()));
        retired.status = Set(Some("removed".to_string()));
        retired.update(db.as_ref()).await.unwrap();

        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        let prev_after = deployments::Entity::find_by_id(prev.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prev_after.state, "stopped");
        assert!(
            deployer.removed.lock().unwrap().is_empty(),
            "nothing is left to remove once every row is retired"
        );
    }

    /// "failed" deployments are never torn down — error history is preserved.
    #[tokio::test]
    async fn test_teardown_preserves_failed_deployments() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();

        let (project, env) = seed_project_env(&db).await;
        let failed = insert_deployment(&db, project.id, env.id, "failed-deploy", "failed").await;
        let new = insert_deployment(&db, project.id, env.id, "new-deploy", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), new.id, deployer.clone());
        job.cancel_previous_deployments(env.id, new.created_at)
            .await;

        let failed_after = deployments::Entity::find_by_id(failed.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            failed_after.state, "failed",
            "failed deployments must be left untouched"
        );
        assert!(deployer.stopped.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_teardown_without_container_records_never_uses_deployment_slug() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();

        let (project, env) = seed_project_env(&db).await;
        let previous =
            insert_deployment(&db, project.id, env.id, "collision-name", "completed").await;
        let current = insert_deployment(&db, project.id, env.id, "current", "completed").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let job = make_job(db.clone(), current.id, deployer.clone());
        job.cancel_previous_deployments(env.id, current.created_at)
            .await;

        assert!(deployer.stopped.lock().unwrap().is_empty());
        assert!(deployer.removed.lock().unwrap().is_empty());
        let previous_after = deployments::Entity::find_by_id(previous.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            previous_after.state, "completed",
            "deployment must remain retryable when container ownership cannot be verified"
        );
    }

    /// A slow older completion must never tear down a newer deployment that
    /// became healthy while the old job was waiting for route propagation.
    #[tokio::test]
    async fn test_teardown_from_older_job_preserves_newer_deployment() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Postgres not available, skipping");
                return;
            }
        };
        let db = test_db.connection_arc();

        let (project, env) = seed_project_env(&db).await;
        let old = insert_deployment(&db, project.id, env.id, "old-deploy", "completed").await;
        insert_container(&db, old.id, "old-container").await;
        let newer = insert_deployment(&db, project.id, env.id, "newer-deploy", "completed").await;
        insert_container(&db, newer.id, "newer-container").await;

        let deployer = Arc::new(RecordingDeployer::new());
        let stale_job = make_job(db.clone(), old.id, deployer.clone());
        stale_job
            .cancel_previous_deployments(env.id, old.created_at)
            .await;

        let newer_after = deployments::Entity::find_by_id(newer.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(newer_after.state, "completed");
        assert!(deployer.stopped.lock().unwrap().is_empty());
        assert!(deployer.removed.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod environment_lock_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn same_environment_shares_one_mutex_while_in_use() {
        let locks = EnvironmentLocks::default();
        let first = locks.get(7);
        let second = locks.get(7);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &locks.get(8)));
    }

    #[test]
    fn unused_entries_are_evicted() {
        let locks = EnvironmentLocks::default();
        for environment_id in 0..1_000 {
            drop(locks.get(environment_id));
        }
        // Each insert prunes the dead entries before it: only the last
        // environment's (now dead) entry remains.
        assert_eq!(locks.len(), 1);

        let held = locks.get(5_000);
        drop(locks.get(5_001));
        assert_eq!(locks.len(), 2);
        drop(held);
        drop(locks.get(5_002));
        assert_eq!(locks.len(), 1);
    }

    #[test]
    fn poisoned_registry_still_hands_out_locks() {
        let locks = Arc::new(EnvironmentLocks::default());
        let poisoner = Arc::clone(&locks);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.locks.lock().unwrap();
            panic!("poison the registry");
        })
        .join();
        assert!(locks.locks.is_poisoned());

        let first = locks.get(1);
        assert!(Arc::ptr_eq(&first, &locks.get(1)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn same_environment_is_serialised() {
        let locks = Arc::new(EnvironmentLocks::default());
        let inside = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let overlaps = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let locks = Arc::clone(&locks);
                let inside = Arc::clone(&inside);
                let overlaps = Arc::clone(&overlaps);
                tokio::spawn(async move {
                    let mutex = locks.get(42);
                    let _guard = mutex.lock().await;
                    if inside.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                        overlaps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    inside.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }

        assert_eq!(overlaps.load(std::sync::atomic::Ordering::SeqCst), 0);
        // Everyone is done: the next insert prunes the entry.
        drop(locks.get(43));
        assert_eq!(locks.len(), 1);
    }
}
