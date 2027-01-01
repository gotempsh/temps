// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Container health monitoring loop
//!
//! Periodically inspects all active deployment containers to detect:
//! - Restart count increases (crash loops)
//! - OOM kills
//! - High CPU/memory usage
//! - Containers that exited unexpectedly

use crate::alarm_service::{
    AlarmService, AlarmSeverity, AlarmType, ClearedCondition, FireAlarmRequest,
    CONTAINER_LIFECYCLE_ALARM_TYPES,
};
use futures::{stream, StreamExt};
use sea_orm::{
    sea_query::Expr, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseBackend,
    DatabaseConnection, DbErr, EntityTrait, QueryFilter, Statement, TransactionTrait,
};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use temps_core::log_transitions::{FailureLatch, FailureLog, KeyedFailureLatch};
use temps_deployer::ContainerDeployer;
use temps_entities::{deployment_containers, deployments};
use temps_metrics::store::{MetricKind, MetricPoint, MetricsStore, SourceKind};
use thiserror::Error;
use tracing::{debug, error, info, warn};

/// Resolves the runtime for a persisted placement: None is local, Some is a worker.
///
/// Implementations live outside this crate so monitoring does not depend on
/// deployment orchestration or worker credential storage.
#[async_trait::async_trait]
pub trait ContainerRuntimeResolver: Send + Sync {
    async fn resolve_runtime(
        &self,
        node_id: Option<i32>,
    ) -> Result<Arc<dyn ContainerDeployer>, ContainerRuntimeResolutionError>;
}

/// Context retained when a local or worker runtime cannot be constructed.
#[derive(Debug, Clone, Error)]
#[error("Failed to resolve container runtime for placement {node_id:?}: {reason}")]
pub struct ContainerRuntimeResolutionError {
    pub node_id: Option<i32>,
    pub reason: String,
}

/// Bytes since the previous sample of a cumulative counter. A counter that
/// went backwards was reset (the container restarted), so the new value is
/// all that has accumulated since.
fn counter_delta(previous: u64, current: u64) -> u64 {
    if current >= previous {
        current - previous
    } else {
        current
    }
}

/// Cached state for a container between health checks
#[derive(Debug, Clone, Default)]
struct ContainerState {
    /// Last known restart count from Docker
    restart_count: i64,
    /// Last observed network bytes received (for rate computation)
    last_net_rx_bytes: u64,
    /// Last observed network bytes transmitted (for rate computation)
    last_net_tx_bytes: u64,
    /// When this monitor first saw the container running in its current
    /// stretch (no restart or exit since). Stands in for Docker's
    /// `started_at` on runtimes that do not report it.
    observed_running_since: Option<chrono::DateTime<chrono::Utc>>,
    /// Whether this running stretch's restart/OOM/crash alarms have already
    /// been resolved, so a stable container costs one query per stretch,
    /// not one per poll.
    lifecycle_alarms_cleared: bool,
}

/// Consecutive below-threshold checks of one resource alarm type, and whether
/// its open alarms were already resolved for the current healthy stretch.
#[derive(Debug, Clone, Copy, Default)]
struct ResourceClearState {
    healthy_checks: u32,
    cleared: bool,
}

/// Which of a container's alarm conditions a poll found cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClearKind {
    /// Restart, OOM and crash: stable for the whole window.
    Lifecycle,
    /// CPU or memory: back under threshold for enough checks.
    Resource(AlarmType),
}

/// A cleared condition with the reason recorded on the alarms it resolves.
/// Collected over one poll and resolved in one call, so a container whose
/// CPU and memory (or lifecycle) recover together gets one notification.
#[derive(Debug)]
struct PendingClear {
    kind: ClearKind,
    detail: String,
}

type RuntimeCache =
    HashMap<Option<i32>, Result<Arc<dyn ContainerDeployer>, ContainerRuntimeResolutionError>>;

/// A per-container write the poll loop retries every cycle while it fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ContainerOp {
    PersistRuntimeInfo,
    PersistExitInfo,
    ClearStopMarker,
    RestoreRunningStatus,
    FireStatusAlarm,
    FireResourceAlarm,
    ResolveClearedAlarms,
}

impl ContainerOp {
    fn describe(self) -> &'static str {
        match self {
            Self::PersistRuntimeInfo => "persist container runtime information and refresh routes",
            Self::PersistExitInfo => "persist container exit information",
            Self::ClearStopMarker => "clear the stopped marker of a running container",
            Self::RestoreRunningStatus => {
                "mark a restarted container as running again and refresh routes"
            }
            Self::FireStatusAlarm => "fire the container status alarm",
            Self::FireResourceAlarm => "fire the container resource alarm",
            Self::ResolveClearedAlarms => "resolve container alarms whose condition cleared",
        }
    }
}

/// Log-on-transition state for conditions the poll loop re-observes every
/// [`ContainerHealthConfig::poll_interval_secs`] (see
/// [`temps_core::log_transitions`]). A crashed user container, a write that
/// keeps failing or an unreachable worker used to log the same line for
/// every container on every poll, which made this monitor one of the
/// noisiest modules on a fleet with a single broken app.
#[derive(Default)]
struct HealthLogState {
    /// Loading the container set failed (database unreachable).
    cycle: FailureLatch,
    /// Per-container write failures, keyed by `(deployment_container.id, op)`.
    container_ops: KeyedFailureLatch<(i32, ContainerOp)>,
    /// Containers currently observed exited/dead, keyed by
    /// `deployment_container.id`. The exit is the user's workload, not a
    /// Temps fault: WARN when it is first seen, quiet while it stays down.
    exited: KeyedFailureLatch<i32>,
    /// Worker nodes whose runtime could not be resolved, keyed by node ID.
    unresolved_nodes: KeyedFailureLatch<Option<i32>>,
    /// Writing container metrics to the metrics store.
    metrics_writes: FailureLatch,
}

impl HealthLogState {
    /// Forget containers that are no longer live so the latches stay bounded.
    fn retain_containers(&self, active_ids: &std::collections::HashSet<i32>) {
        self.container_ops.retain(|(id, _)| active_ids.contains(id));
        self.exited.retain(|id| active_ids.contains(id));
    }

    /// Report a failed per-container write. These are database or alarm
    /// pipeline failures — Temps faults — so ERROR, but once per failing
    /// container/op (plus an hourly reminder) rather than every poll.
    fn report_op_failure(
        &self,
        container: &deployment_containers::Model,
        op: ContainerOp,
        error: &dyn std::fmt::Display,
    ) -> FailureLog {
        let outcome = self.container_ops.record_failure((container.id, op));
        match outcome {
            FailureLog::Started => error!(
                container_id = container.id,
                deployment_id = container.deployment_id,
                container_name = %container.container_name,
                %error,
                "Failed to {}",
                op.describe()
            ),
            FailureLog::Reminder { consecutive } => error!(
                container_id = container.id,
                deployment_id = container.deployment_id,
                container_name = %container.container_name,
                consecutive_failures = consecutive,
                %error,
                "Still failing to {}",
                op.describe()
            ),
            FailureLog::Suppressed { consecutive } => debug!(
                container_id = container.id,
                consecutive_failures = consecutive,
                %error,
                "Failed to {}",
                op.describe()
            ),
        }
        outcome
    }

    /// Report a successful per-container write, logging a recovery.
    fn report_op_success(&self, container: &deployment_containers::Model, op: ContainerOp) {
        if let Some(failures) = self.container_ops.record_success(&(container.id, op)) {
            info!(
                container_id = container.id,
                previous_failures = failures,
                "Recovered: able to {} again",
                op.describe()
            );
        }
    }
}

struct ContainerCheckJob {
    container: deployment_containers::Model,
    deployment: deployments::Model,
    deployer: Arc<dyn ContainerDeployer>,
    is_remote: bool,
    public_ports: Arc<PublicTcpPorts>,
}

/// The TCP ports projects claimed (ADR-143), by server, port clients dial
/// and container port.
#[derive(Default)]
struct PublicTcpPorts(std::collections::HashSet<(Option<i32>, i32, i32)>);

impl PublicTcpPorts {
    async fn load(db: &DatabaseConnection) -> Result<Self, DbErr> {
        use sea_orm::QuerySelect;
        use temps_entities::workload_public_ports::{Column, Entity, PublicPortTransport};
        Ok(Self(
            Entity::find()
                .select_only()
                .column(Column::NodeId)
                .column(Column::PublicPort)
                .column(Column::ContainerPort)
                .filter(Column::Transport.eq(PublicPortTransport::Tcp))
                .into_tuple::<(Option<i32>, i32, i32)>()
                .all(db)
                .await?
                .into_iter()
                .collect(),
        ))
    }

    /// Takes them out of what a container on `node_id` publishes, whatever
    /// kind of address they are on: what is left is for the proxy, and a
    /// route must not go through a public port. The same number on loopback
    /// is the app's own.
    fn strip_from(&self, node_id: Option<i32>, ports: &mut Vec<temps_deployer::PortMapping>) {
        ports.retain(|port| {
            let own_address = port
                .host_ip
                .as_deref()
                .and_then(|ip| ip.parse::<std::net::IpAddr>().ok())
                .is_none_or(|ip| ip.is_loopback() || ip.is_unspecified());
            own_address
                || !matches!(port.protocol, temps_deployer::Protocol::Tcp)
                || !self.0.contains(&(
                    node_id,
                    i32::from(port.host_port),
                    i32::from(port.container_port),
                ))
        });
    }
}

const MAX_CONCURRENT_CONTAINER_CHECKS: usize = 16;

fn fair_order_jobs(jobs: Vec<ContainerCheckJob>) -> Vec<ContainerCheckJob> {
    let mut buckets: Vec<(Option<i32>, VecDeque<ContainerCheckJob>)> = Vec::new();
    for job in jobs {
        if let Some((_, bucket)) = buckets
            .iter_mut()
            .find(|(node_id, _)| *node_id == job.container.node_id)
        {
            bucket.push_back(job);
        } else {
            buckets.push((job.container.node_id, VecDeque::from([job])));
        }
    }

    let mut ordered = Vec::new();
    loop {
        let mut added = false;
        for (_, bucket) in &mut buckets {
            if let Some(job) = bucket.pop_front() {
                ordered.push(job);
                added = true;
            }
        }
        if !added {
            return ordered;
        }
    }
}

fn published_tcp_host_port(
    container_port: i32,
    ports: &[temps_deployer::PortMapping],
) -> Option<i32> {
    ports
        .iter()
        .filter(|port| {
            i32::from(port.container_port) == container_port
                && matches!(port.protocol, temps_deployer::Protocol::Tcp)
                && port.host_port != 0
        })
        .min_by_key(|port| {
            let host_ip = port.host_ip.as_deref().unwrap_or("");
            let interface_rank = match host_ip {
                "" | "0.0.0.0" | "::" => 0,
                _ => 1,
            };
            (interface_rank, host_ip, port.host_port)
        })
        .map(|port| i32::from(port.host_port))
}

/// Every published TCP port in a live inspection, one binding per container
/// port, using the same host-interface preference as
/// [`published_tcp_host_port`].
fn published_tcp_port_bindings(
    ports: &[temps_deployer::PortMapping],
) -> deployment_containers::ContainerPortBindings {
    let mut container_ports: Vec<i32> = ports
        .iter()
        .map(|port| i32::from(port.container_port))
        .collect();
    container_ports.sort_unstable();
    container_ports.dedup();
    deployment_containers::ContainerPortBindings(
        container_ports
            .into_iter()
            .filter_map(|container_port| {
                published_tcp_host_port(container_port, ports).map(|host_port| {
                    deployment_containers::ContainerPortBinding {
                        container_port,
                        host_port,
                    }
                })
            })
            .collect(),
    )
}

/// Whether a `deployment_containers.status` records that the container was
/// stopped on purpose: by the user (`"stopped"`) or retained after a failed
/// deployment for log inspection (`"retained:*"`).
fn is_intentionally_stopped(status: Option<&str>) -> bool {
    status.is_some_and(|status| status == "stopped" || status.starts_with("retained:"))
}

/// Statuses the poll loop itself writes when Docker reports a container
/// down without anyone having stopped it on purpose (see `persist_exit_info`).
/// The route table only routes NULL/`"running"` rows, so one of these left
/// behind after the container runs again keeps its app off the network.
const UNINTENDED_EXIT_STATUSES: [&str; 2] = ["exited", "dead"];

/// Truncate a timestamp to the microsecond precision Postgres stores.
/// Docker reports nanoseconds, so comparing a live Docker timestamp with its
/// own stored copy would otherwise see the copy as older (or different) by
/// the discarded sub-microsecond part.
fn at_db_precision(
    timestamp: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::SubsecRound;
    timestamp.map(|timestamp| timestamp.trunc_subsecs(6))
}

/// Whether the container's exit is still covered by its intentional-stop
/// marker. A user-stopped (`"stopped"`) container that Docker reports as
/// started after the stop ran again since — by hand or through a restart
/// policy — so a new exit is a real crash even if the restart and the crash
/// both fell between two polls. The stop time is the row's `finished_at`,
/// written by the stop itself; rows stopped before that was recorded fall
/// back to the last start the monitor saw.
fn exit_is_intentional(
    container: &deployment_containers::Model,
    info: &temps_deployer::ContainerInfo,
) -> bool {
    if !is_intentionally_stopped(container.status.as_deref()) {
        return false;
    }
    let stopped_at = at_db_precision(container.finished_at.or(container.started_at));
    let restarted_since_stop = container.status.as_deref() == Some("stopped")
        && matches!(
            (stopped_at, at_db_precision(info.started_at)),
            (Some(stopped_at), Some(started_at)) if started_at > stopped_at
        );
    !restarted_since_stop
}

/// Configuration for resource usage thresholds
#[derive(Debug, Clone)]
pub struct ContainerHealthConfig {
    /// How often to poll containers (seconds)
    pub poll_interval_secs: u64,
    /// CPU usage percent threshold to trigger alarm
    pub cpu_threshold_percent: f64,
    /// Memory usage percent threshold to trigger alarm
    pub memory_threshold_percent: f64,
    /// Number of consecutive checks above threshold before firing alarm
    pub consecutive_threshold_checks: u32,
    /// Maximum time one worker container may occupy a monitoring slot.
    pub worker_check_timeout_ms: u64,
    /// How long a container must run without restarting or exiting before
    /// its restart, OOM and crash alarms are resolved as cleared (seconds).
    pub stable_window_secs: u64,
    /// How often open alarms of removed containers are resolved (seconds).
    pub removed_container_sweep_secs: u64,
}

impl Default for ContainerHealthConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: 30,
            cpu_threshold_percent: 90.0,
            memory_threshold_percent: 90.0,
            consecutive_threshold_checks: 3,
            worker_check_timeout_ms: 15_000,
            stable_window_secs: 600,
            removed_container_sweep_secs: 300,
        }
    }
}

/// Container health monitoring service.
/// Polls Docker for container state and fires alarms via AlarmService.
pub struct ContainerHealthMonitor {
    db: Arc<DatabaseConnection>,
    alarm_service: Arc<AlarmService>,
    config: ContainerHealthConfig,
    /// Optional metrics store. When set, container resource metrics are written
    /// after each poll cycle in addition to the alarm-firing logic.
    metrics_store: Option<Arc<dyn MetricsStore>>,
    /// Placement-aware lookup is required even when this process has no Docker.
    /// Failed worker resolution must never fall back to a local runtime.
    runtime_resolver: Arc<dyn ContainerRuntimeResolver>,
    /// Cached restart counts and network stats keyed by deployment_container.id
    container_states: tokio::sync::RwLock<HashMap<i32, ContainerState>>,
    /// Last observed cumulative block I/O (read, written) keyed by
    /// deployment_container.id, for the delta gauges. Kept apart from
    /// `container_states` because not every runtime reports it.
    block_io_baselines: tokio::sync::RwLock<HashMap<i32, (u64, u64)>>,
    /// Consecutive high-resource checks keyed by (container_db_id, alarm_type_str)
    resource_counters: tokio::sync::RwLock<HashMap<(i32, &'static str), u32>>,
    /// Below-threshold streaks keyed like `resource_counters`, driving the
    /// automatic resolution of CPU/memory alarms.
    resource_clear_states: tokio::sync::RwLock<HashMap<(i32, &'static str), ResourceClearState>>,
    /// When the removed-container alarm sweep last ran; `None` runs it on
    /// the first cycle.
    last_removed_container_sweep: tokio::sync::Mutex<Option<tokio::time::Instant>>,
    /// Log-on-transition state for conditions re-observed every poll.
    log_state: HealthLogState,
}

impl ContainerHealthMonitor {
    pub fn new(
        db: Arc<DatabaseConnection>,
        runtime_resolver: Arc<dyn ContainerRuntimeResolver>,
        alarm_service: Arc<AlarmService>,
        config: ContainerHealthConfig,
    ) -> Self {
        Self {
            db,
            alarm_service,
            config,
            metrics_store: None,
            runtime_resolver,
            container_states: tokio::sync::RwLock::new(HashMap::new()),
            block_io_baselines: tokio::sync::RwLock::new(HashMap::new()),
            resource_counters: tokio::sync::RwLock::new(HashMap::new()),
            resource_clear_states: tokio::sync::RwLock::new(HashMap::new()),
            last_removed_container_sweep: tokio::sync::Mutex::new(None),
            log_state: HealthLogState::default(),
        }
    }

    /// Attach a metrics store. When set, container resource metrics
    /// (CPU, memory, network I/O) are written after each poll cycle.
    /// Monitoring works correctly without a metrics store — this field
    /// is intentionally `Option` so the monitor starts even when metrics
    /// collection is disabled.
    pub fn with_metrics_store(mut self, store: Arc<dyn MetricsStore>) -> Self {
        self.metrics_store = Some(store);
        self
    }

    async fn runtime_for_node(
        &self,
        node_id: Option<i32>,
        runtimes: &mut RuntimeCache,
    ) -> Result<Arc<dyn ContainerDeployer>, ContainerRuntimeResolutionError> {
        if let Some(cached) = runtimes.get(&node_id) {
            return cached.clone();
        }
        let resolved = self.runtime_resolver.resolve_runtime(node_id).await;
        runtimes.insert(node_id, resolved.clone());
        resolved
    }

    /// Start the health monitoring loop. Runs forever.
    pub async fn start(self: Arc<Self>) {
        info!(
            "Starting container health monitor (poll interval: {}s, cpu threshold: {}%, memory threshold: {}%)",
            self.config.poll_interval_secs,
            self.config.cpu_threshold_percent,
            self.config.memory_threshold_percent,
        );

        loop {
            match self.check_all_containers().await {
                Ok(()) => {
                    if let Some(failures) = self.log_state.cycle.record_success() {
                        info!(
                            previous_failures = failures,
                            "Container health check cycles recovered"
                        );
                    }
                }
                Err(e) => match self.log_state.cycle.record_failure() {
                    FailureLog::Started => error!("Container health check cycle failed: {}", e),
                    FailureLog::Reminder { consecutive } => error!(
                        consecutive_failures = consecutive,
                        "Container health check cycles are still failing: {}", e
                    ),
                    FailureLog::Suppressed { consecutive } => debug!(
                        consecutive_failures = consecutive,
                        "Container health check cycle failed: {}", e
                    ),
                },
            }

            tokio::time::sleep(tokio::time::Duration::from_secs(
                self.config.poll_interval_secs,
            ))
            .await;
        }
    }

    /// Run one check cycle over all active containers
    async fn check_all_containers(&self) -> Result<(), String> {
        self.sweep_removed_container_alarms().await;

        // Find all non-deleted deployment containers
        let containers = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await
            .map_err(|e| format!("Failed to query deployment_containers: {}", e))?;

        let active_nodes: std::collections::HashSet<Option<i32>> = containers
            .iter()
            .map(|container| container.node_id)
            .collect();
        self.log_state
            .unresolved_nodes
            .retain(|id| active_nodes.contains(id));
        if containers.is_empty() {
            self.log_state
                .retain_containers(&std::collections::HashSet::new());
            debug!("No active containers to monitor");
            return Ok(());
        }

        // Prune cached state for containers that no longer exist
        let active_ids: std::collections::HashSet<i32> = containers.iter().map(|c| c.id).collect();
        {
            let mut states = self.container_states.write().await;
            states.retain(|id, _| active_ids.contains(id));
        }
        {
            let mut baselines = self.block_io_baselines.write().await;
            baselines.retain(|id, _| active_ids.contains(id));
        }
        {
            let mut counters = self.resource_counters.write().await;
            counters.retain(|(id, _), _| active_ids.contains(id));
        }
        {
            let mut clear_states = self.resource_clear_states.write().await;
            clear_states.retain(|(id, _), _| active_ids.contains(id));
        }
        self.log_state.retain_containers(&active_ids);

        debug!("Checking {} active containers", containers.len());

        // Batch-load all deployments referenced by the active container set in a
        // single query to avoid N+1 per-container SELECT.
        let deployment_ids: Vec<i32> = containers
            .iter()
            .map(|c| c.deployment_id)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();

        let deployments_map: HashMap<i32, deployments::Model> = deployments::Entity::find()
            .filter(deployments::Column::Id.is_in(deployment_ids))
            .all(self.db.as_ref())
            .await
            .map_err(|e| format!("Failed to batch-query deployments: {e}"))?
            .into_iter()
            .map(|d| (d.id, d))
            .collect();

        let public_ports = Arc::new(
            PublicTcpPorts::load(self.db.as_ref())
                .await
                .map_err(|error| format!("Failed to query the claimed public ports: {error}"))?,
        );

        // Cache each worker runtime only for this cycle. This bounds node and
        // credential lookups while ensuring token/CA rotation is observed on
        // the next poll.
        let mut remote_runtimes = RuntimeCache::new();

        let mut jobs = Vec::with_capacity(containers.len());
        for container in &containers {
            match deployments_map.get(&container.deployment_id) {
                None => {
                    debug!(
                        "Deployment {} not found for container {} ({}), skipping",
                        container.deployment_id, container.id, container.container_name
                    );
                }
                Some(deployment) => {
                    let deployer = match self
                        .runtime_for_node(container.node_id, &mut remote_runtimes)
                        .await
                    {
                        Ok(deployer) => {
                            if let Some(failures) = self
                                .log_state
                                .unresolved_nodes
                                .record_success(&container.node_id)
                            {
                                info!(
                                    node_id = container.node_id,
                                    previous_failures = failures,
                                    "Container runtime resolves again; resuming its health checks"
                                );
                            }
                            deployer
                        }
                        Err(resolution_error) => {
                            // One unreachable worker skips every container on
                            // it, every poll: report it once per node.
                            let outcome = self
                                .log_state
                                .unresolved_nodes
                                .record_failure(resolution_error.node_id);
                            if outcome.should_log() {
                                warn!(
                                    node_id = container.node_id,
                                    container_id = container.id,
                                    container_runtime_id = %container.container_id,
                                    deployment_id = container.deployment_id,
                                    consecutive_failures = outcome.consecutive(),
                                    error = %resolution_error,
                                    "Skipping container health checks because the node's runtime could not be resolved"
                                );
                            } else {
                                debug!(
                                    node_id = container.node_id,
                                    container_id = container.id,
                                    error = %resolution_error,
                                    "Skipping container health check because its runtime could not be resolved"
                                );
                            }
                            continue;
                        }
                    };
                    jobs.push(ContainerCheckJob {
                        container: container.clone(),
                        deployment: deployment.clone(),
                        deployer,
                        is_remote: container.node_id.is_some(),
                        public_ports: public_ports.clone(),
                    });
                }
            }
        }

        self.check_container_jobs(jobs).await;

        Ok(())
    }

    async fn check_container_jobs(&self, jobs: Vec<ContainerCheckJob>) {
        stream::iter(fair_order_jobs(jobs))
            .for_each_concurrent(MAX_CONCURRENT_CONTAINER_CHECKS, |job| async move {
                let result = if job.is_remote {
                    self.check_remote_container(
                        &job.container,
                        &job.deployment,
                        job.deployer.as_ref(),
                        &job.public_ports,
                    )
                    .await
                } else {
                    self.check_container(
                        &job.container,
                        &job.deployment,
                        job.deployer.as_ref(),
                        &job.public_ports,
                    )
                    .await
                };
                if let Err(error) = result {
                    debug!(
                        container_id = job.container.id,
                        container_name = %job.container.container_name,
                        %error,
                        "Failed to check container"
                    );
                }
            })
            .await;
    }

    /// Check a single container for health issues
    async fn check_container(
        &self,
        container: &deployment_containers::Model,
        deployment: &deployments::Model,
        deployer: &dyn ContainerDeployer,
        public_ports: &PublicTcpPorts,
    ) -> Result<(), String> {
        // Get container info from Docker
        let mut info = deployer
            .get_container_info(&container.container_id)
            .await
            .map_err(|e| {
                format!(
                    "Failed to get info for container {} ({}): {}",
                    container.container_id, container.container_name, e
                )
            })?;
        public_ports.strip_from(container.node_id, &mut info.ports);

        let mut cleared: Vec<PendingClear> = self
            .process_container_info(container, deployment, &info)
            .await
            .into_iter()
            .collect();
        cleared.extend(
            self.check_resource_usage(container, deployment, deployer)
                .await,
        );
        self.resolve_cleared_alarms(container, cleared).await;

        Ok(())
    }

    async fn check_remote_container(
        &self,
        container: &deployment_containers::Model,
        deployment: &deployments::Model,
        deployer: &dyn ContainerDeployer,
        public_ports: &PublicTcpPorts,
    ) -> Result<(), String> {
        let timeout = tokio::time::Duration::from_millis(self.config.worker_check_timeout_ms);
        let deadline = tokio::time::Instant::now() + timeout;
        let mut info = tokio::time::timeout(
            timeout,
            deployer.get_container_info(&container.container_id),
        )
        .await
        .map_err(|_| {
            format!(
                "Worker container info timed out after {}ms for {} ({})",
                self.config.worker_check_timeout_ms,
                container.container_id,
                container.container_name
            )
        })?
        .map_err(|error| {
            format!(
                "Failed to get info for container {} ({}): {error}",
                container.container_id, container.container_name
            )
        })?;
        public_ports.strip_from(container.node_id, &mut info.ports);

        if matches!(
            info.status,
            temps_deployer::ContainerStatus::Exited | temps_deployer::ContainerStatus::Dead
        ) {
            let cleared = self
                .process_container_info(container, deployment, &info)
                .await;
            self.resolve_cleared_alarms(container, cleared.into_iter().collect())
                .await;
            return Ok(());
        }

        let (lifecycle, stats) = tokio::join!(
            self.process_container_info(container, deployment, &info),
            async {
                match tokio::time::timeout_at(
                    deadline,
                    deployer.get_container_stats(&container.container_id),
                )
                .await
                {
                    Ok(Ok(stats)) => Some(stats),
                    Ok(Err(error)) => {
                        debug!(container_id = container.id, %error, "Failed to get worker container stats");
                        None
                    }
                    Err(_) => {
                        warn!(
                            container_id = container.id,
                            node_id = container.node_id,
                            timeout_ms = self.config.worker_check_timeout_ms,
                            "Worker container runtime deadline expired while fetching stats"
                        );
                        None
                    }
                }
            },
        );

        let mut cleared: Vec<PendingClear> = lifecycle.into_iter().collect();
        if let Some(stats) = stats {
            cleared.extend(
                self.check_resource_stats(container, deployment, &stats)
                    .await,
            );
        }
        self.resolve_cleared_alarms(container, cleared).await;
        Ok(())
    }

    /// Returns the lifecycle condition found cleared, for the caller to
    /// resolve together with any resource conditions of the same poll.
    async fn process_container_info(
        &self,
        container: &deployment_containers::Model,
        deployment: &deployments::Model,
        info: &temps_deployer::ContainerInfo,
    ) -> Option<PendingClear> {
        // Check restart count
        let restarted = self.check_restart_count(container, deployment, info).await;

        // Persist runtime metadata (started_at, cpu_limit_cores) once they're
        // observed. These don't change while a container is running, so the
        // diff check in persist_runtime_info skips writes after the first hit.
        let runtime_persisted = match self.persist_runtime_info(container, info).await {
            Ok(()) => {
                self.log_state
                    .report_op_success(container, ContainerOp::PersistRuntimeInfo);
                true
            }
            Err(error) => {
                self.log_state.report_op_failure(
                    container,
                    ContainerOp::PersistRuntimeInfo,
                    &error,
                );
                false
            }
        };

        // A crashed (or `docker stop`ped) container that runs again must be
        // made routable again, otherwise the route table keeps excluding it
        // and its app stays down for good. Only once its current published
        // port is recorded: restoring it after a failed runtime write would
        // reload routes onto the stale port. The next poll retries both.
        if runtime_persisted && Self::needs_running_status_restore(container, info) {
            match self.restore_running_status(container).await {
                Ok(_) => self
                    .log_state
                    .report_op_success(container, ContainerOp::RestoreRunningStatus),
                Err(error) => {
                    self.log_state.report_op_failure(
                        container,
                        ContainerOp::RestoreRunningStatus,
                        &error,
                    );
                }
            }
        }

        // Check container status (exited, dead, OOM)
        self.check_container_status(container, deployment, info)
            .await;

        // Restart/OOM/crash alarms clear once the container has stayed up.
        self.lifecycle_clear_due(container, info, restarted).await
    }

    /// Reconcile runtime metadata and published ports after container restarts.
    /// Persist the port and route notification atomically so a failed notification
    /// leaves the old port in place and the next health check retries both.
    async fn persist_runtime_info(
        &self,
        container: &deployment_containers::Model,
        info: &temps_deployer::ContainerInfo,
    ) -> Result<(), DbErr> {
        let Some(container_port) = container.container_port else {
            if at_db_precision(container.started_at) != at_db_precision(info.started_at)
                || container.cpu_limit_cores != info.cpu_limit_cores
            {
                deployment_containers::Entity::update(deployment_containers::ActiveModel {
                    id: Set(container.id),
                    started_at: Set(info.started_at),
                    cpu_limit_cores: Set(info.cpu_limit_cores),
                    ..Default::default()
                })
                .exec(self.db.as_ref())
                .await?;
            }
            return Ok(());
        };
        // A successful runtime inspection is authoritative. If the expected
        // TCP binding is absent, clear the recorded host port so the proxy
        // cannot keep dialing a port that Docker may have reassigned.
        let host_port = published_tcp_host_port(container_port, &info.ports);
        // Every published port, from the same inspection as `host_port`.
        // This also backfills rows written before `port_bindings` existed, so
        // a public route added to an already-running Compose service gets a
        // backend without waiting for a redeploy.
        let port_bindings = Some(published_tcp_port_bindings(&info.ports));
        let port_changed =
            host_port != container.host_port || port_bindings != container.port_bindings;
        if !port_changed
            && at_db_precision(container.started_at) == at_db_precision(info.started_at)
            && container.cpu_limit_cores == info.cpu_limit_cores
        {
            return Ok(());
        }
        let txn = self.db.begin().await?;
        let active = deployment_containers::ActiveModel {
            id: Set(container.id),
            host_port: Set(host_port),
            port_bindings: Set(port_bindings),
            started_at: Set(info.started_at),
            cpu_limit_cores: Set(info.cpu_limit_cores),
            ..Default::default()
        };
        deployment_containers::Entity::update(active)
            .exec(&txn)
            .await?;
        if port_changed {
            txn.execute(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT pg_notify('route_table_changes', '')".to_string(),
            ))
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// Detect restart count increases and fire alarms. Returns whether the
    /// container restarted since the previous poll.
    async fn check_restart_count(
        &self,
        container: &deployment_containers::Model,
        deployment: &deployments::Model,
        info: &temps_deployer::ContainerInfo,
    ) -> bool {
        let current_restart_count = info.restart_count.unwrap_or(0);

        let mut states = self.container_states.write().await;
        let previous = states.get(&container.id).cloned();

        // Update cached state, preserving everything but the restart count.
        let mut next = previous.clone().unwrap_or_default();
        next.restart_count = current_restart_count;
        states.insert(container.id, next);

        drop(states);

        // On first check, just record the baseline
        let Some(prev) = previous else {
            debug!(
                "Container {} ({}) baseline restart_count={}",
                container.id, container.container_name, current_restart_count
            );
            return false;
        };

        let delta = current_restart_count - prev.restart_count;
        if delta <= 0 {
            return false;
        }

        warn!(
            "Container {} ({}) restarted {} time(s) (total: {})",
            container.id, container.container_name, delta, current_restart_count
        );

        let severity = if current_restart_count >= 10 {
            AlarmSeverity::Critical
        } else if current_restart_count >= 3 {
            AlarmSeverity::Warning
        } else {
            AlarmSeverity::Info
        };

        let request = FireAlarmRequest {
            project_id: Some(deployment.project_id),
            environment_id: Some(deployment.environment_id),
            deployment_id: Some(deployment.id),
            container_id: Some(container.id),
            service_id: None,
            alarm_type: AlarmType::ContainerRestart,
            severity,
            title: format!(
                "Container '{}' restarted {} time(s)",
                container.container_name, delta
            ),
            message: format!(
                "Container '{}' has restarted. Total restart count: {}. \
                 This may indicate a crash loop or OOM kill.",
                container.container_name, current_restart_count
            ),
            metadata: Some(serde_json::json!({
                "container_name": container.container_name,
                "container_id": container.container_id,
                "restart_count": current_restart_count,
                "restart_delta": delta,
                "previous_restart_count": prev.restart_count,
            })),
        };

        if let Err(e) = self.alarm_service.fire_alarm(request).await {
            error!(
                "Failed to fire restart alarm for container {}: {}",
                container.id, e
            );
        }
        true
    }

    /// Whether a container's restart, OOM and crash alarms are due to clear:
    /// it has run for [`ContainerHealthConfig::stable_window_secs`] without
    /// restarting or exiting.
    ///
    /// The stretch starts at Docker's `started_at` (a restart or a new start
    /// moves it), or, on runtimes that do not report it, when this monitor
    /// first saw the container running. Any restart or non-running poll
    /// starts a new stretch. Each stretch resolves at most once, so a stable
    /// fleet costs one query per container per stretch, not one per poll.
    async fn lifecycle_clear_due(
        &self,
        container: &deployment_containers::Model,
        info: &temps_deployer::ContainerInfo,
        restarted: bool,
    ) -> Option<PendingClear> {
        let now = chrono::Utc::now();
        let running = matches!(info.status, temps_deployer::ContainerStatus::Running);
        let stable_for = {
            let mut states = self.container_states.write().await;
            let state = states.get_mut(&container.id)?;
            if !running || restarted {
                state.observed_running_since = None;
                state.lifecycle_alarms_cleared = false;
                return None;
            }
            let observed = *state.observed_running_since.get_or_insert(now);
            if state.lifecycle_alarms_cleared {
                return None;
            }
            now - info.started_at.unwrap_or(observed)
        };
        let window_secs = i64::try_from(self.config.stable_window_secs).unwrap_or(i64::MAX);
        if stable_for < chrono::Duration::seconds(window_secs) {
            return None;
        }

        Some(PendingClear {
            kind: ClearKind::Lifecycle,
            detail: format!(
                "Container '{}' has been running for {} minute(s) without restarting or exiting.",
                container.container_name,
                stable_for.num_minutes()
            ),
        })
    }

    /// Resolve every condition this poll found cleared for `container` in
    /// one call, so the container gets one recovery notification however
    /// many of its conditions (lifecycle, CPU, memory) cleared together.
    /// Each cleared stretch is marked only once the resolve succeeded, so a
    /// failed write is retried on the next poll.
    async fn resolve_cleared_alarms(
        &self,
        container: &deployment_containers::Model,
        pending: Vec<PendingClear>,
    ) {
        if pending.is_empty() {
            return;
        }
        let cleared: Vec<ClearedCondition<'_>> = pending
            .iter()
            .map(|clear| ClearedCondition {
                alarm_types: match &clear.kind {
                    ClearKind::Lifecycle => &CONTAINER_LIFECYCLE_ALARM_TYPES[..],
                    ClearKind::Resource(alarm_type) => std::slice::from_ref(alarm_type),
                },
                detail: &clear.detail,
            })
            .collect();
        match self
            .alarm_service
            .resolve_cleared_container_alarms(container.id, &cleared)
            .await
        {
            Ok(_) => {
                for clear in &pending {
                    match clear.kind {
                        ClearKind::Lifecycle => {
                            if let Some(state) =
                                self.container_states.write().await.get_mut(&container.id)
                            {
                                state.lifecycle_alarms_cleared = true;
                            }
                        }
                        ClearKind::Resource(alarm_type) => {
                            if let Some(state) = self
                                .resource_clear_states
                                .write()
                                .await
                                .get_mut(&(container.id, alarm_type.as_str()))
                            {
                                state.cleared = true;
                            }
                        }
                    }
                }
                self.log_state
                    .report_op_success(container, ContainerOp::ResolveClearedAlarms);
            }
            Err(error) => {
                self.log_state.report_op_failure(
                    container,
                    ContainerOp::ResolveClearedAlarms,
                    &error,
                );
            }
        }
    }

    /// Resolve open alarms of containers that no longer exist, at most every
    /// [`ContainerHealthConfig::removed_container_sweep_secs`].
    async fn sweep_removed_container_alarms(&self) {
        let interval = tokio::time::Duration::from_secs(self.config.removed_container_sweep_secs);
        {
            let mut last = self.last_removed_container_sweep.lock().await;
            let now = tokio::time::Instant::now();
            if last.is_some_and(|last| now.duration_since(last) < interval) {
                return;
            }
            *last = Some(now);
        }
        if let Err(error) = self
            .alarm_service
            .resolve_alarms_of_removed_containers()
            .await
        {
            warn!(%error, "Failed to resolve open alarms of removed containers; retrying next sweep");
        }
    }

    /// Detect containers that have exited or died
    async fn check_container_status(
        &self,
        container: &deployment_containers::Model,
        deployment: &deployments::Model,
        info: &temps_deployer::ContainerInfo,
    ) {
        let status_str = info.status.to_string();

        match &info.status {
            temps_deployer::ContainerStatus::Exited | temps_deployer::ContainerStatus::Dead => {
                // Persist the exit metadata first so the UI/API can surface
                // *why* even if the alarm path is skipped (e.g. on-demand
                // sleep).
                let intentional = exit_is_intentional(container, info);
                self.persist_exit_info(container, info, intentional).await;

                // A user-initiated stop (`stop_container`)
                // and a failed deployment retained for log inspection are both
                // stopped on purpose — an exit there is expected, not a crash.
                if intentional {
                    debug!(
                        "Container {} ({}) is {} but was intentionally stopped (status: {:?}), skipping alarm",
                        container.id, container.container_name, status_str, container.status
                    );
                    return;
                }

                // Only the deployment currently serving the environment is
                // expected to be running. A container row left live under a
                // superseded deployment (e.g. its teardown failed) is an
                // orphan awaiting cleanup by the next deployment's sweep;
                // alarming on it every poll cycle would page forever about a
                // container nobody routes to. It also covers on-demand
                // environments that were intentionally put to sleep.
                if let Some(reason) = self.exit_not_alarmable_reason(deployment).await {
                    debug!(
                        "Container {} ({}) is {} but {}, skipping alarm",
                        container.id, container.container_name, status_str, reason
                    );
                    return;
                }

                // Skip alarm if the deployment was intentionally paused by the
                // user — `pause_deployment` stops containers on purpose, so
                // this exit is expected, not a crash. Re-read the deployment
                // live rather than trusting `deployment.state`: that value is
                // a snapshot batch-loaded once at the start of the current
                // poll cycle (see `check_all_containers`), so a pause that
                // commits mid-cycle — after the snapshot was taken but before
                // this container is reached — would otherwise still look
                // unpaused here.
                if self.is_deployment_paused(deployment.id).await {
                    debug!(
                        "Container {} ({}) is {} but deployment {} is paused, skipping alarm",
                        container.id, container.container_name, status_str, deployment.id
                    );
                    return;
                }

                // The user's workload exited: WARN when first observed, quiet
                // on later polls while it stays down (the alarm carries the
                // details and has its own cooldown).
                let exit_outcome = self.log_state.exited.record_failure(container.id);
                if exit_outcome.should_log() {
                    warn!(
                        container_id = container.id,
                        deployment_id = deployment.id,
                        consecutive_polls = exit_outcome.consecutive(),
                        "Container {} ({}) is in '{}' state (reason: {})",
                        container.id,
                        container.container_name,
                        status_str,
                        info.exit_reason.as_deref().unwrap_or("unknown")
                    );
                } else {
                    debug!(
                        "Container {} ({}) is still in '{}' state",
                        container.id, container.container_name, status_str
                    );
                }

                // Pick OOM alarm only when Docker actually flagged OOMKilled;
                // a plain non-zero exit is a different signal.
                let alarm_type = if info.oom_killed == Some(true) {
                    AlarmType::ContainerOomKilled
                } else {
                    AlarmType::ContainerCrash
                };
                let severity = AlarmSeverity::Critical;

                let exit_reason_str = info
                    .exit_reason
                    .clone()
                    .unwrap_or_else(|| status_str.clone());

                let request = FireAlarmRequest {
                    project_id: Some(deployment.project_id),
                    environment_id: Some(deployment.environment_id),
                    deployment_id: Some(deployment.id),
                    container_id: Some(container.id),
                    service_id: None,
                    alarm_type,
                    severity,
                    title: format!(
                        "Container '{}' is {}: {}",
                        container.container_name, status_str, exit_reason_str
                    ),
                    message: format!(
                        "Container '{}' has exited or died unexpectedly. Status: {}. Reason: {}",
                        container.container_name, status_str, exit_reason_str
                    ),
                    metadata: Some(serde_json::json!({
                        "container_name": container.container_name,
                        "container_id": container.container_id,
                        "status": status_str,
                        "exit_code": info.exit_code,
                        "exit_reason": info.exit_reason,
                        "oom_killed": info.oom_killed,
                        "error_message": info.error_message,
                        "finished_at": info.finished_at.map(|d| d.to_rfc3339()),
                    })),
                };

                match self.alarm_service.fire_alarm(request).await {
                    Ok(_) => self
                        .log_state
                        .report_op_success(container, ContainerOp::FireStatusAlarm),
                    Err(e) => {
                        self.log_state.report_op_failure(
                            container,
                            ContainerOp::FireStatusAlarm,
                            &e,
                        );
                    }
                }
            }
            temps_deployer::ContainerStatus::Running
                if container.status.as_deref() == Some("stopped") =>
            {
                self.note_container_up(container);
                // A user-stopped container is running again (started by
                // hand, or by Docker's restart policy). Drop the stale
                // marker, otherwise its next crash would be mistaken for
                // the earlier intentional stop and never alarm.
                self.clear_user_stop_marker(container).await;
            }
            temps_deployer::ContainerStatus::Running => self.note_container_up(container),
            _ => {}
        }
    }

    /// Whether Docker reports `container` running while its row still holds
    /// a non-intentional exit status (`"exited"`/`"dead"`).
    fn needs_running_status_restore(
        container: &deployment_containers::Model,
        info: &temps_deployer::ContainerInfo,
    ) -> bool {
        matches!(info.status, temps_deployer::ContainerStatus::Running)
            && container
                .status
                .as_deref()
                .is_some_and(|status| UNINTENDED_EXIT_STATUSES.contains(&status))
    }

    /// Replace an `"exited"`/`"dead"` status with `"running"` and reload the
    /// route table in the same transaction, so a failed notification leaves
    /// the old status in place and the next poll retries both. Conditional on
    /// the old status still being there, so a concurrent stop or pause
    /// (`"stopped"`, `"retained:*"`) is never overwritten. Returns whether
    /// the row changed.
    async fn restore_running_status(
        &self,
        container: &deployment_containers::Model,
    ) -> Result<bool, DbErr> {
        let txn = self.db.begin().await?;
        let updated = deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::Status,
                Expr::value("running"),
            )
            .filter(deployment_containers::Column::Id.eq(container.id))
            .filter(deployment_containers::Column::Status.is_in(UNINTENDED_EXIT_STATUSES))
            .exec(&txn)
            .await?;
        if updated.rows_affected == 0 {
            // Someone else changed the status since this poll read it.
            txn.rollback().await?;
            return Ok(false);
        }
        if container.container_port.is_some() {
            txn.execute(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT pg_notify('route_table_changes', '')".to_string(),
            ))
            .await?;
        }
        txn.commit().await?;
        info!(
            container_id = container.id,
            deployment_id = container.deployment_id,
            previous_status = container.status.as_deref().unwrap_or_default(),
            "Container {} ({}) is running again; restored its route",
            container.id,
            container.container_name
        );
        Ok(true)
    }

    /// Log once when a container previously reported as exited is up again.
    fn note_container_up(&self, container: &deployment_containers::Model) {
        if self
            .log_state
            .exited
            .record_success(&container.id)
            .is_some()
        {
            info!(
                container_id = container.id,
                deployment_id = container.deployment_id,
                "Container {} ({}) is no longer exited",
                container.id,
                container.container_name
            );
        }
    }

    /// Replace a `"stopped"` marker with `"running"`. Conditional on the
    /// marker still being there so a concurrent stop is never overwritten.
    async fn clear_user_stop_marker(&self, container: &deployment_containers::Model) {
        let result = deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::Status,
                Expr::value("running"),
            )
            .filter(deployment_containers::Column::Id.eq(container.id))
            .filter(deployment_containers::Column::Status.eq("stopped"))
            .exec(self.db.as_ref())
            .await;
        match result {
            Ok(_) => self
                .log_state
                .report_op_success(container, ContainerOp::ClearStopMarker),
            Err(e) => {
                self.log_state
                    .report_op_failure(container, ContainerOp::ClearStopMarker, &e);
            }
        }
    }

    /// Write Docker's exit metadata onto the deployment_containers row so the
    /// API can return it long after the alarm fires. Skips writes when nothing
    /// changed, so this is safe to call every poll cycle.
    async fn persist_exit_info(
        &self,
        container: &deployment_containers::Model,
        info: &temps_deployer::ContainerInfo,
        intentional: bool,
    ) {
        // Keep an intentional-stop marker: overwriting "stopped" or
        // "retained:*" with Docker's "exited" would erase why the container
        // is down and turn the next poll's exit into a crash alarm. A stale
        // marker (the container ran again since) is replaced.
        let new_status = if intentional {
            container.status.clone()
        } else {
            Some(info.status.to_string())
        };
        // While the marker stands, `finished_at` is the stop time the
        // restart check compares against: never erase it with a missing value.
        let finished_at = if intentional {
            info.finished_at.or(container.finished_at)
        } else {
            info.finished_at
        };
        let unchanged = container.status == new_status
            && container.exit_code == info.exit_code
            && container.exit_reason == info.exit_reason
            && container.oom_killed == info.oom_killed
            && container.error_message == info.error_message
            && container.finished_at == finished_at;
        if unchanged {
            return;
        }

        let active = deployment_containers::ActiveModel {
            id: Set(container.id),
            status: Set(new_status),
            exit_code: Set(info.exit_code),
            exit_reason: Set(info.exit_reason.clone()),
            oom_killed: Set(info.oom_killed),
            error_message: Set(info.error_message.clone()),
            finished_at: Set(finished_at),
            ..Default::default()
        };

        match deployment_containers::Entity::update(active)
            .exec(self.db.as_ref())
            .await
        {
            Ok(_) => self
                .log_state
                .report_op_success(container, ContainerOp::PersistExitInfo),
            Err(e) => {
                self.log_state
                    .report_op_failure(container, ContainerOp::PersistExitInfo, &e);
            }
        }
    }

    /// Returns why an exited container of `deployment` must not raise an
    /// alarm, based on a live read of its environment: the environment is
    /// on-demand sleeping (scale-to-zero stops containers on idle), was
    /// deleted, or is served by a different deployment. Returns `None` when
    /// the exit is unexpected — including when the environment cannot be
    /// read, since an unreadable state must not silence a real crash.
    async fn exit_not_alarmable_reason(&self, deployment: &deployments::Model) -> Option<String> {
        use temps_entities::environments;

        let env = match environments::Entity::find_by_id(deployment.environment_id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(env)) => env,
            Ok(None) => return None,
            Err(error) => {
                warn!(
                    environment_id = deployment.environment_id,
                    %error,
                    "Failed to read environment while evaluating a container exit; alarming"
                );
                return None;
            }
        };
        if env.sleeping {
            return Some(format!(
                "environment {} is on-demand sleeping",
                deployment.environment_id
            ));
        }
        if env.deleted_at.is_some() {
            return Some(format!(
                "environment {} was deleted",
                deployment.environment_id
            ));
        }
        if env.current_deployment_id != Some(deployment.id) {
            return Some(format!(
                "deployment {} is not the environment's current deployment ({:?})",
                deployment.id, env.current_deployment_id
            ));
        }
        None
    }

    /// Check if a deployment is currently paused. Always a live read (never
    /// cached or batch-snapshotted) since this feeds an alarm-suppression
    /// decision that must reflect `pause_deployment`'s state at the moment
    /// the alarm would fire, not at the start of the poll cycle.
    async fn is_deployment_paused(&self, deployment_id: i32) -> bool {
        deployments::Entity::find_by_id(deployment_id)
            .one(self.db.as_ref())
            .await
            .ok()
            .flatten()
            .map(|d| d.state == "paused")
            .unwrap_or(false)
    }

    /// Check CPU and memory usage against thresholds. Returns the resource
    /// conditions found cleared on this check.
    async fn check_resource_usage(
        &self,
        container: &deployment_containers::Model,
        deployment: &deployments::Model,
        deployer: &dyn ContainerDeployer,
    ) -> Vec<PendingClear> {
        let stats = match deployer.get_container_stats(&container.container_id).await {
            Ok(s) => s,
            Err(e) => {
                debug!(
                    "Failed to get stats for container {} ({}): {}",
                    container.id, container.container_name, e
                );
                return Vec::new();
            }
        };

        self.check_resource_stats(container, deployment, &stats)
            .await
    }

    async fn check_resource_stats(
        &self,
        container: &deployment_containers::Model,
        deployment: &deployments::Model,
        stats: &temps_deployer::ContainerStats,
    ) -> Vec<PendingClear> {
        let mut cleared = Vec::new();
        // Check CPU.
        //
        // `stats.cpu_percent` is the raw Docker number where 100% == one core, so
        // a container *allowed* 2 cores can hit 200% while only being 100%
        // utilised. We must compare the threshold against utilisation relative to
        // the CPU the container is allowed to use — its explicit limit when it
        // has one (otherwise a 2-core container fires at ~95% raw, ≈47% of its
        // limit), and the host's core count when it doesn't (otherwise an
        // uncapped container using 1 of 8 cores fires at "100%" on an idle host).
        // `cpu_used_cores` (= raw% / 100) is surfaced alongside so the alarm is
        // actionable.
        let cpu_utilization = stats.cpu_utilization_percent();
        let cpu_used_cores = stats.cpu_percent / 100.0;
        if cpu_utilization > self.config.cpu_threshold_percent {
            let capacity_label = match (stats.cpu_limit_cores, stats.online_cpus) {
                (Some(cores), _) if cores > 0.0 => format!("its {cores:.2}-core limit"),
                (_, Some(cpus)) if cpus > 0 => {
                    format!("the {cpus} cores on this host (no CPU limit set)")
                }
                _ => "one core (no CPU limit set, host core count unknown)".to_string(),
            };
            self.handle_resource_threshold(
                container,
                deployment,
                AlarmType::HighCpu,
                AlarmSeverity::Warning,
                format!(
                    "Container '{}' CPU at {:.0}% of available capacity",
                    container.container_name, cpu_utilization
                ),
                format!(
                    "Container '{}' is using {:.2} cores — {:.0}% of {}, above the {:.0}% threshold.",
                    container.container_name,
                    cpu_used_cores,
                    cpu_utilization,
                    capacity_label,
                    self.config.cpu_threshold_percent,
                ),
                serde_json::json!({
                    "container_name": container.container_name,
                    // Utilisation relative to the CPU the container may use — what
                    // the threshold is compared against.
                    "cpu_utilization_percent": cpu_utilization,
                    // Raw Docker percentage (100% == one core) and the cores it maps to.
                    "cpu_percent": stats.cpu_percent,
                    "cpu_used_cores": cpu_used_cores,
                    "cpu_limit_cores": stats.cpu_limit_cores,
                    // Host cores — the ceiling used when no limit is configured.
                    "online_cpus": stats.online_cpus,
                    "cpu_ceiling_cores": stats.cpu_ceiling_cores(),
                    "threshold_percent": self.config.cpu_threshold_percent,
                }),
            )
            .await;
        } else {
            self.reset_resource_counter(container.id, AlarmType::HighCpu.as_str())
                .await;
            cleared.extend(
                self.note_resource_healthy(container, AlarmType::HighCpu, || {
                    format!(
                        "CPU back at {cpu_utilization:.0}% of available capacity, under the {:.0}% threshold.",
                        self.config.cpu_threshold_percent
                    )
                })
                .await,
            );
        }

        // Check memory
        if let Some(mem_percent) = stats.memory_percent {
            if mem_percent > self.config.memory_threshold_percent {
                self.handle_resource_threshold(
                    container,
                    deployment,
                    AlarmType::HighMemory,
                    AlarmSeverity::Warning,
                    format!(
                        "Container '{}' memory at {:.1}%",
                        container.container_name, mem_percent
                    ),
                    format!(
                        "Container '{}' memory usage is at {:.1}% ({:.0} MB), above the {:.0}% threshold.",
                        container.container_name,
                        mem_percent,
                        stats.memory_bytes as f64 / 1024.0 / 1024.0,
                        self.config.memory_threshold_percent,
                    ),
                    serde_json::json!({
                        "container_name": container.container_name,
                        "memory_percent": mem_percent,
                        "memory_bytes": stats.memory_bytes,
                        "memory_limit_bytes": stats.memory_limit_bytes,
                        "threshold_percent": self.config.memory_threshold_percent,
                    }),
                )
                .await;
            } else {
                self.reset_resource_counter(container.id, AlarmType::HighMemory.as_str())
                    .await;
                cleared.extend(
                    self.note_resource_healthy(container, AlarmType::HighMemory, || {
                        format!(
                            "Memory back at {mem_percent:.1}%, under the {:.0}% threshold.",
                            self.config.memory_threshold_percent
                        )
                    })
                    .await,
                );
            }
        }

        // Write container resource metrics to the metrics store (if configured).
        // This is non-fatal — metric write failures are logged as warnings only.
        if let Some(store) = &self.metrics_store {
            self.write_container_metrics(store, container, deployment, stats)
                .await;
        }
        cleared
    }

    /// Emit container resource metric points to the metrics store.
    ///
    /// Writes:
    /// - `container.cpu_percent` (Gauge)
    /// - `container.memory_used_bytes` (Gauge)
    /// - `container.memory_percent` (Gauge, when limit is known)
    /// - `container.network_rx_bytes_delta` (Gauge — bytes received since last poll)
    /// - `container.network_tx_bytes_delta` (Gauge — bytes transmitted since last poll)
    /// - `container.block_read_bytes_delta` / `container.block_write_bytes_delta`
    ///   (Gauge — block I/O since last poll, only for runtimes that report it)
    ///
    /// Network metrics are emitted as **deltas** (bytes since the previous poll)
    /// rather than raw cumulative counters.  This keeps TimescaleDB rollups
    /// meaningful — `SUM(value)` over a time window gives total bytes, not a
    /// meaningless sum of ever-growing counters.  On the first poll for a
    /// container the previous baseline is 0, so the delta equals the raw value;
    /// this is a known acceptable overcount for the very first data point.
    async fn write_container_metrics(
        &self,
        store: &Arc<dyn MetricsStore>,
        container: &deployment_containers::Model,
        deployment: &deployments::Model,
        stats: &temps_deployer::ContainerStats,
    ) {
        let now = chrono::Utc::now();
        let container_id = container.id;
        let node_id = container.node_id;

        let mut labels = std::collections::HashMap::new();
        labels.insert("project_id".into(), deployment.project_id.to_string());
        labels.insert(
            "environment_id".into(),
            deployment.environment_id.to_string(),
        );
        labels.insert("deployment_id".into(), deployment.id.to_string());
        labels.insert("container_name".into(), container.container_name.clone());
        if let Some(svc) = &container.service_name {
            labels.insert("service_name".into(), svc.clone());
        }

        let make_point = |name: &str, value: f64, kind: MetricKind| MetricPoint {
            time: now,
            source_kind: SourceKind::Container,
            source_id: container_id,
            name: name.to_string(),
            value,
            kind,
            engine: None,
            environment: None,
            node_id,
            labels: labels.clone(),
        };

        let mut points = vec![
            // Raw Docker CPU percentage (100% == one core). Drives the
            // "cores in use" view; NOT directly comparable to a flat threshold.
            make_point(
                "container.cpu_percent",
                stats.cpu_percent,
                MetricKind::Gauge,
            ),
            // CPU usage relative to the CPU the container may use — its limit
            // when set, otherwise every core on the host (100% == that capacity
            // fully saturated). This is the metric alert rules should threshold
            // against — see `container_default_seeds()` in temps-alarms.
            make_point(
                "container.cpu_utilization_percent",
                stats.cpu_utilization_percent(),
                MetricKind::Gauge,
            ),
            make_point(
                "container.memory_used_bytes",
                stats.memory_bytes as f64,
                MetricKind::Gauge,
            ),
        ];

        // Surface the configured CPU limit so dashboards can render "used / limit".
        if let Some(limit_cores) = stats.cpu_limit_cores {
            points.push(make_point(
                "container.cpu_limit_cores",
                limit_cores,
                MetricKind::Gauge,
            ));
        }

        if let Some(mem_pct) = stats.memory_percent {
            points.push(make_point(
                "container.memory_percent",
                mem_pct,
                MetricKind::Gauge,
            ));
        }

        // Compute network byte deltas from the cached previous values and update
        // the cache.  Writing raw cumulative counters into TimescaleDB produces
        // meaningless rollup aggregates — delta gauges are what dashboards need.
        let (net_rx_delta, net_tx_delta) = {
            let mut states = self.container_states.write().await;
            if let Some(state) = states.get_mut(&container_id) {
                let rx_delta = if stats.network_rx_bytes >= state.last_net_rx_bytes {
                    stats.network_rx_bytes - state.last_net_rx_bytes
                } else {
                    // Counter reset (container restarted) — use raw value as delta.
                    stats.network_rx_bytes
                };
                let tx_delta = if stats.network_tx_bytes >= state.last_net_tx_bytes {
                    stats.network_tx_bytes - state.last_net_tx_bytes
                } else {
                    stats.network_tx_bytes
                };
                state.last_net_rx_bytes = stats.network_rx_bytes;
                state.last_net_tx_bytes = stats.network_tx_bytes;
                (rx_delta as f64, tx_delta as f64)
            } else {
                // No prior state — baseline is 0, delta = raw value.
                (stats.network_rx_bytes as f64, stats.network_tx_bytes as f64)
            }
        };

        points.push(make_point(
            "container.network_rx_bytes_delta",
            net_rx_delta,
            MetricKind::Gauge,
        ));
        points.push(make_point(
            "container.network_tx_bytes_delta",
            net_tx_delta,
            MetricKind::Gauge,
        ));

        // Block I/O is reported by some runtimes only (Docker, microVMs): a
        // runtime that does not report it writes no point, so a chart shows
        // "no data" instead of a flat zero.
        if let (Some(read), Some(written)) = (stats.block_read_bytes, stats.block_write_bytes) {
            let (read_delta, write_delta) = {
                let mut baselines = self.block_io_baselines.write().await;
                let previous = baselines.insert(container_id, (read, written));
                match previous {
                    Some((previous_read, previous_written)) => (
                        counter_delta(previous_read, read),
                        counter_delta(previous_written, written),
                    ),
                    // No prior sample: the baseline is 0, as for network.
                    None => (read, written),
                }
            };
            points.push(make_point(
                "container.block_read_bytes_delta",
                read_delta as f64,
                MetricKind::Gauge,
            ));
            points.push(make_point(
                "container.block_write_bytes_delta",
                write_delta as f64,
                MetricKind::Gauge,
            ));
        }

        match store.write_batch(points).await {
            Ok(_) => {
                if let Some(failures) = self.log_state.metrics_writes.record_success() {
                    info!(
                        previous_failures = failures,
                        "Container metrics writes recovered"
                    );
                }
            }
            // One metrics-store outage fails the write for every container on
            // every poll; report the outage, not each container.
            Err(e) => {
                let outcome = self.log_state.metrics_writes.record_failure();
                if outcome.should_log() {
                    warn!(
                        consecutive_failures = outcome.consecutive(),
                        "container metrics write for container {container_id}: {e}"
                    );
                } else {
                    debug!("container metrics write for container {container_id}: {e}");
                }
            }
        }
    }

    /// Handle a resource threshold breach. Only fires alarm after N consecutive breaches.
    #[allow(clippy::too_many_arguments)]
    async fn handle_resource_threshold(
        &self,
        container: &deployment_containers::Model,
        deployment: &deployments::Model,
        alarm_type: AlarmType,
        severity: AlarmSeverity,
        title: String,
        message: String,
        metadata: serde_json::Value,
    ) {
        let key = (container.id, alarm_type.as_str());

        // A breach ends the healthy stretch: the next one may resolve again.
        self.resource_clear_states.write().await.remove(&key);

        let count = {
            let mut counters = self.resource_counters.write().await;
            let counter = counters.entry(key).or_insert(0);
            *counter += 1;
            *counter
        };

        if count < self.config.consecutive_threshold_checks {
            debug!(
                "Container {} resource threshold breach {}/{} for {}",
                container.id,
                count,
                self.config.consecutive_threshold_checks,
                alarm_type.as_str()
            );
            return;
        }

        let request = FireAlarmRequest {
            project_id: Some(deployment.project_id),
            environment_id: Some(deployment.environment_id),
            deployment_id: Some(deployment.id),
            container_id: Some(container.id),
            service_id: None,
            alarm_type,
            severity,
            title,
            message,
            metadata: Some(metadata),
        };

        match self.alarm_service.fire_alarm(request).await {
            Ok(_) => self
                .log_state
                .report_op_success(container, ContainerOp::FireResourceAlarm),
            Err(e) => {
                self.log_state
                    .report_op_failure(container, ContainerOp::FireResourceAlarm, &e);
            }
        }

        // Reset counter after firing (cooldown in AlarmService prevents spam)
        self.reset_resource_counter(container.id, alarm_type.as_str())
            .await;
    }

    /// Reset the consecutive counter for a resource type
    async fn reset_resource_counter(&self, container_id: i32, alarm_type: &'static str) {
        let mut counters = self.resource_counters.write().await;
        counters.remove(&(container_id, alarm_type));
    }

    /// Record a below-threshold check. After as many consecutive healthy
    /// checks as it takes to fire ([`ContainerHealthConfig::consecutive_threshold_checks`]),
    /// the container's open alarms of `alarm_type` are due to clear, once per
    /// healthy stretch.
    async fn note_resource_healthy(
        &self,
        container: &deployment_containers::Model,
        alarm_type: AlarmType,
        detail: impl FnOnce() -> String,
    ) -> Option<PendingClear> {
        let key = (container.id, alarm_type.as_str());
        {
            let mut states = self.resource_clear_states.write().await;
            let state = states.entry(key).or_default();
            if state.cleared {
                return None;
            }
            state.healthy_checks = state.healthy_checks.saturating_add(1);
            if state.healthy_checks < self.config.consecutive_threshold_checks.max(1) {
                return None;
            }
        }
        Some(PendingClear {
            kind: ClearKind::Resource(alarm_type),
            detail: detail(),
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_counter_delta_is_the_growth_and_a_reset_counts_from_zero() {
        assert_eq!(counter_delta(100, 150), 50);
        assert_eq!(counter_delta(100, 100), 0);
        // The container restarted: the counter began again at 0.
        assert_eq!(counter_delta(1_000_000, 42), 42);
    }

    use super::*;
    use crate::alarm_service::AlarmService;
    use async_trait::async_trait;

    mod auto_resolve;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use temps_core::jobs::QueueError;
    use temps_core::notifications::{
        EmailMessage, NotificationData, NotificationError, NotificationService,
    };
    use temps_deployer::{
        ContainerInfo, ContainerStats, ContainerStatus, DeployRequest, DeployResult, DeployerError,
    };

    // ── Mock helpers ──────────────────────────────────────────────────

    struct NoopNotificationService;

    #[async_trait]
    impl NotificationService for NoopNotificationService {
        async fn send_notification(
            &self,
            _notification: NotificationData,
        ) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(false)
        }
    }

    struct NoopJobQueue;

    #[async_trait]
    impl temps_core::JobQueue for NoopJobQueue {
        async fn send(&self, _job: temps_core::Job) -> Result<(), QueueError> {
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!()
        }
    }

    /// Mock ContainerDeployer that returns configurable container info and stats
    struct MockDeployer {
        info: tokio::sync::Mutex<ContainerInfo>,
        stats: tokio::sync::Mutex<ContainerStats>,
        info_calls: AtomicUsize,
        stats_calls: AtomicUsize,
        block_info: AtomicBool,
        fail_info: AtomicBool,
    }

    impl MockDeployer {
        fn new(restart_count: i64, status: ContainerStatus) -> Self {
            Self {
                info: tokio::sync::Mutex::new(ContainerInfo {
                    container_id: "abc123".to_string(),
                    container_name: "test-container".to_string(),
                    image_name: "test-image:latest".to_string(),
                    status,
                    created_at: chrono::Utc::now(),
                    ports: vec![],
                    environment_vars: std::collections::HashMap::new(),
                    restart_count: Some(restart_count),
                    labels: std::collections::HashMap::new(),
                    ..Default::default()
                }),
                stats: tokio::sync::Mutex::new(ContainerStats {
                    container_id: "abc123".to_string(),
                    container_name: "test-container".to_string(),
                    cpu_percent: 10.0,
                    memory_bytes: 100 * 1024 * 1024,
                    memory_limit_bytes: Some(512 * 1024 * 1024),
                    memory_percent: Some(19.5),
                    network_rx_bytes: 0,
                    network_tx_bytes: 0,
                    block_read_bytes: None,
                    block_write_bytes: None,
                    timestamp: chrono::Utc::now(),
                    ..Default::default()
                }),
                info_calls: AtomicUsize::new(0),
                stats_calls: AtomicUsize::new(0),
                block_info: AtomicBool::new(false),
                fail_info: AtomicBool::new(false),
            }
        }

        async fn set_restart_count(&self, count: i64) {
            self.info.lock().await.restart_count = Some(count);
        }

        /// Set the raw Docker CPU percentage together with the CPU the
        /// container is allowed to use (limit if any, plus the host's cores).
        async fn set_cpu(&self, percent: f64, limit_cores: Option<f64>, online_cpus: u32) {
            let mut stats = self.stats.lock().await;
            stats.cpu_percent = percent;
            stats.cpu_limit_cores = limit_cores;
            stats.online_cpus = Some(online_cpus);
        }

        fn block_container_info(&self) {
            self.block_info.store(true, Ordering::Relaxed);
        }

        fn fail_container_info(&self) {
            self.fail_info.store(true, Ordering::Relaxed);
        }
    }

    #[async_trait]
    impl ContainerDeployer for MockDeployer {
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
            _request: DeployRequest,
        ) -> Result<DeployResult, DeployerError> {
            unimplemented!()
        }
        async fn start_container(&self, _id: &str) -> Result<(), DeployerError> {
            unimplemented!()
        }
        async fn stop_container(&self, _id: &str) -> Result<(), DeployerError> {
            unimplemented!()
        }
        async fn pause_container(&self, _id: &str) -> Result<(), DeployerError> {
            unimplemented!()
        }
        async fn resume_container(&self, _id: &str) -> Result<(), DeployerError> {
            unimplemented!()
        }
        async fn remove_container(&self, _id: &str) -> Result<(), DeployerError> {
            unimplemented!()
        }
        async fn get_container_info(&self, _id: &str) -> Result<ContainerInfo, DeployerError> {
            self.info_calls.fetch_add(1, Ordering::Relaxed);
            if self.block_info.load(Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
            if self.fail_info.load(Ordering::Relaxed) {
                return Err(DeployerError::NetworkError(
                    "transient inspection failure".to_string(),
                ));
            }
            Ok(self.info.lock().await.clone())
        }
        async fn get_container_stats(&self, _id: &str) -> Result<ContainerStats, DeployerError> {
            self.stats_calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.stats.lock().await.clone())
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
            unimplemented!()
        }
    }

    struct LocalTestRuntime(Arc<dyn ContainerDeployer>);

    #[async_trait]
    impl ContainerRuntimeResolver for LocalTestRuntime {
        async fn resolve_runtime(
            &self,
            node_id: Option<i32>,
        ) -> Result<Arc<dyn ContainerDeployer>, ContainerRuntimeResolutionError> {
            match node_id {
                None => Ok(self.0.clone()),
                Some(_) => Err(ContainerRuntimeResolutionError {
                    node_id,
                    reason: "no worker runtime is installed".to_string(),
                }),
            }
        }
    }

    /// Mark the removed-container alarm sweep as just run, so a cycle over
    /// a `MockDatabase` issues only the container queries the test queued.
    async fn skip_removed_container_sweep(monitor: &ContainerHealthMonitor) {
        *monitor.last_removed_container_sweep.lock().await = Some(tokio::time::Instant::now());
    }

    fn monitor_with_local_runtime(
        db: Arc<DatabaseConnection>,
        local: Arc<dyn ContainerDeployer>,
        alarms: Arc<AlarmService>,
        config: ContainerHealthConfig,
    ) -> ContainerHealthMonitor {
        ContainerHealthMonitor::new(db, Arc::new(LocalTestRuntime(local)), alarms, config)
    }

    struct MockRuntimeResolver {
        runtimes: HashMap<i32, Arc<dyn ContainerDeployer>>,
        failed_nodes: std::collections::HashSet<i32>,
        calls: tokio::sync::Mutex<HashMap<i32, usize>>,
    }

    #[async_trait]
    impl ContainerRuntimeResolver for MockRuntimeResolver {
        async fn resolve_runtime(
            &self,
            node_id: Option<i32>,
        ) -> Result<Arc<dyn ContainerDeployer>, ContainerRuntimeResolutionError> {
            let Some(node_id) = node_id else {
                return Err(ContainerRuntimeResolutionError {
                    node_id: None,
                    reason: "no local runtime is installed".to_string(),
                });
            };
            *self.calls.lock().await.entry(node_id).or_default() += 1;
            if self.failed_nodes.contains(&node_id) {
                return Err(ContainerRuntimeResolutionError {
                    node_id: Some(node_id),
                    reason: "worker is unreachable".to_string(),
                });
            }
            self.runtimes
                .get(&node_id)
                .cloned()
                .ok_or_else(|| ContainerRuntimeResolutionError {
                    node_id: Some(node_id),
                    reason: "worker is not configured in the test resolver".to_string(),
                })
        }
    }

    #[test]
    fn failing_container_write_is_logged_once_per_container_and_op() {
        let state = HealthLogState::default();
        let a = make_container_model(1);
        let b = make_container_model(2);
        let error = "connection refused";

        assert_eq!(
            state.report_op_failure(&a, ContainerOp::PersistRuntimeInfo, &error),
            FailureLog::Started
        );
        // Same container + op on later polls: suppressed.
        for _ in 0..10 {
            assert!(!state
                .report_op_failure(&a, ContainerOp::PersistRuntimeInfo, &error)
                .should_log());
        }
        // A different op or a different container is its own transition.
        assert_eq!(
            state.report_op_failure(&a, ContainerOp::FireStatusAlarm, &error),
            FailureLog::Started
        );
        assert_eq!(
            state.report_op_failure(&b, ContainerOp::PersistRuntimeInfo, &error),
            FailureLog::Started
        );

        // Recovery re-arms the latch.
        state.report_op_success(&a, ContainerOp::PersistRuntimeInfo);
        assert_eq!(
            state.report_op_failure(&a, ContainerOp::PersistRuntimeInfo, &error),
            FailureLog::Started
        );
    }

    #[test]
    fn removed_containers_are_forgotten() {
        let state = HealthLogState::default();
        let a = make_container_model(1);
        let b = make_container_model(2);
        state.report_op_failure(&a, ContainerOp::PersistExitInfo, &"db down");
        state.report_op_failure(&b, ContainerOp::PersistExitInfo, &"db down");
        state.exited.record_failure(1);
        state.exited.record_failure(2);

        state.retain_containers(&std::collections::HashSet::from([2]));

        assert_eq!(state.container_ops.failing_count(), 1);
        assert!(!state.exited.is_failing(&1));
        assert!(state.exited.is_failing(&2));
    }

    fn make_container_model(id: i32) -> deployment_containers::Model {
        deployment_containers::Model {
            id,
            deployment_id: 10,
            container_id: "abc123".to_string(),
            container_name: "test-container".to_string(),
            container_port: Some(3000),
            health_state: "unknown".to_string(),
            health_checked_at: None,
            health_detail: None,
            host_port: Some(8080),
            image_name: Some("test-image:latest".to_string()),
            status: Some("running".to_string()),
            service_name: None,
            created_at: chrono::Utc::now(),
            deployed_at: chrono::Utc::now(),
            ready_at: None,
            deleted_at: None,
            node_id: None,
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: None,
            cpu_limit_cores: None,
            port_bindings: None,
        }
    }

    fn make_deployment_model() -> deployments::Model {
        deployments::Model {
            id: 10,
            project_id: 1,
            environment_id: 1,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            slug: "deploy-abc".to_string(),
            state: "ready".to_string(),
            metadata: None,
            deploying_at: None,
            ready_at: None,
            started_at: None,
            finished_at: None,
            context_vars: None,
            branch_ref: None,
            tag_ref: None,
            commit_sha: None,
            commit_message: None,
            commit_author: None,
            commit_json: None,
            cancelled_reason: None,
            static_dir_location: None,
            screenshot_location: None,
            image_name: None,
            deployment_config: None,
            promoted_from_deployment_id: None,
            upload_request_id: None,
            docker_socket_mounted: false,
            runs_as_root: false,
            image_user: None,
            resolved_image: None,
        }
    }

    fn make_alarm_service(db: Arc<sea_orm::DatabaseConnection>) -> Arc<AlarmService> {
        Arc::new(AlarmService::new(
            db,
            Arc::new(NoopNotificationService),
            Arc::new(NoopJobQueue),
        ))
    }

    #[tokio::test]
    async fn unresponsive_worker_does_not_stall_healthy_local_or_remote_containers() {
        let slow_worker = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        slow_worker.block_container_info();
        let healthy_local = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let healthy_worker = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let config = ContainerHealthConfig {
            worker_check_timeout_ms: 25,
            ..ContainerHealthConfig::default()
        };
        let monitor = monitor_with_local_runtime(
            db.clone(),
            healthy_local.clone(),
            make_alarm_service(db),
            config,
        );
        let local_container = make_container_model(2);
        let mut healthy_worker_container = make_container_model(3);
        healthy_worker_container.node_id = Some(8);
        let deployment = make_deployment_model();
        let mut jobs = Vec::new();
        for id in 10..27 {
            let mut worker_container = make_container_model(id);
            worker_container.node_id = Some(7);
            jobs.push(ContainerCheckJob {
                container: worker_container,
                deployment: deployment.clone(),
                deployer: slow_worker.clone(),
                is_remote: true,
                public_ports: Arc::default(),
            });
        }
        jobs.extend([
            ContainerCheckJob {
                container: local_container,
                deployment: deployment.clone(),
                deployer: healthy_local.clone(),
                is_remote: false,
                public_ports: Arc::default(),
            },
            ContainerCheckJob {
                container: healthy_worker_container,
                deployment: make_deployment_model(),
                deployer: healthy_worker.clone(),
                is_remote: true,
                public_ports: Arc::default(),
            },
        ]);

        tokio::time::timeout(
            tokio::time::Duration::from_millis(100),
            monitor.check_container_jobs(jobs),
        )
        .await
        .expect("slow worker must be bounded by its own deadline");

        assert_eq!(slow_worker.info_calls.load(Ordering::Relaxed), 17);
        assert_eq!(healthy_local.info_calls.load(Ordering::Relaxed), 1);
        assert_eq!(healthy_local.stats_calls.load(Ordering::Relaxed), 1);
        assert_eq!(healthy_worker.info_calls.load(Ordering::Relaxed), 1);
        assert_eq!(healthy_worker.stats_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn terminal_worker_container_processes_exit_without_requesting_stats() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Exited));
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let monitor = monitor_with_local_runtime(
            db.clone(),
            deployer.clone(),
            make_alarm_service(db),
            ContainerHealthConfig {
                worker_check_timeout_ms: 25,
                ..ContainerHealthConfig::default()
            },
        );
        let mut container = make_container_model(1);
        container.node_id = Some(7);

        monitor
            .check_remote_container(
                &container,
                &make_deployment_model(),
                deployer.as_ref(),
                &PublicTcpPorts::default(),
            )
            .await
            .unwrap();

        assert_eq!(deployer.info_calls.load(Ordering::Relaxed), 1);
        assert_eq!(deployer.stats_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn worker_runtime_is_cached_per_cycle_and_used_for_info_and_stats() {
        let local = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let worker = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let resolver = Arc::new(MockRuntimeResolver {
            runtimes: HashMap::from([(7, worker.clone() as Arc<dyn ContainerDeployer>)]),
            failed_nodes: std::collections::HashSet::new(),
            calls: tokio::sync::Mutex::new(HashMap::new()),
        });
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let monitor = ContainerHealthMonitor::new(
            db.clone(),
            resolver.clone(),
            make_alarm_service(db),
            ContainerHealthConfig::default(),
        );
        let mut cache = RuntimeCache::new();

        let first = monitor.runtime_for_node(Some(7), &mut cache).await.unwrap();
        let second = monitor.runtime_for_node(Some(7), &mut cache).await.unwrap();
        first.get_container_info("abc123").await.unwrap();
        second.get_container_stats("abc123").await.unwrap();

        assert_eq!(resolver.calls.lock().await.get(&7), Some(&1));
        assert_eq!(worker.info_calls.load(Ordering::Relaxed), 1);
        assert_eq!(worker.stats_calls.load(Ordering::Relaxed), 1);
        assert_eq!(local.info_calls.load(Ordering::Relaxed), 0);
        assert_eq!(local.stats_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn failed_worker_resolution_is_cached_without_blocking_other_nodes() {
        let healthy_worker = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let resolver = Arc::new(MockRuntimeResolver {
            runtimes: HashMap::from([(8, healthy_worker.clone() as Arc<dyn ContainerDeployer>)]),
            failed_nodes: std::collections::HashSet::from([7]),
            calls: tokio::sync::Mutex::new(HashMap::new()),
        });
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let monitor = ContainerHealthMonitor::new(
            db.clone(),
            resolver.clone(),
            make_alarm_service(db),
            ContainerHealthConfig::default(),
        );
        let mut cache = RuntimeCache::new();

        assert!(monitor.runtime_for_node(Some(7), &mut cache).await.is_err());
        assert!(monitor.runtime_for_node(Some(7), &mut cache).await.is_err());
        let healthy = monitor.runtime_for_node(Some(8), &mut cache).await.unwrap();
        healthy.get_container_info("abc123").await.unwrap();

        let calls = resolver.calls.lock().await;
        assert_eq!(calls.get(&7), Some(&1));
        assert_eq!(calls.get(&8), Some(&1));
        assert_eq!(healthy_worker.info_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn docker_free_monitor_discovers_remote_work_after_an_empty_cycle() {
        let worker = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let resolver = Arc::new(MockRuntimeResolver {
            runtimes: HashMap::from([(7, worker.clone() as Arc<dyn ContainerDeployer>)]),
            failed_nodes: std::collections::HashSet::new(),
            calls: tokio::sync::Mutex::new(HashMap::new()),
        });
        let mut container = make_container_model(1);
        container.node_id = Some(7);
        container.container_port = None;
        container.host_port = None;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<deployment_containers::Model>::new()])
                .append_query_results([[container]])
                .append_query_results([[make_deployment_model()]])
                // No public ports are claimed.
                .append_query_results([
                    Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
                ])
                .into_connection(),
        );
        let monitor = ContainerHealthMonitor::new(
            db.clone(),
            resolver.clone(),
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );
        skip_removed_container_sweep(&monitor).await;

        monitor.check_all_containers().await.unwrap();
        assert!(resolver.calls.lock().await.is_empty());
        monitor.check_all_containers().await.unwrap();
        assert_eq!(resolver.calls.lock().await.get(&7), Some(&1));
        assert_eq!(worker.info_calls.load(Ordering::Relaxed), 1);
        assert_eq!(worker.stats_calls.load(Ordering::Relaxed), 1);
        drop(monitor);
        let queries = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(!queries.contains("UPDATE"));
        assert!(!queries.contains("pg_notify"));
    }

    #[tokio::test]
    async fn unavailable_local_placement_never_selects_a_remote_worker() {
        let worker = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let resolver = Arc::new(MockRuntimeResolver {
            runtimes: HashMap::from([(7, worker.clone() as Arc<dyn ContainerDeployer>)]),
            failed_nodes: std::collections::HashSet::new(),
            calls: tokio::sync::Mutex::new(HashMap::new()),
        });
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let monitor = ContainerHealthMonitor::new(
            db.clone(),
            resolver.clone(),
            make_alarm_service(db),
            ContainerHealthConfig::default(),
        );
        let mut cache = RuntimeCache::new();
        let error = monitor
            .runtime_for_node(None, &mut cache)
            .await
            .err()
            .unwrap();
        assert_eq!(error.node_id, None);
        assert!(cache.contains_key(&None));
        assert!(resolver.calls.lock().await.is_empty());
        let runtime = monitor.runtime_for_node(Some(7), &mut cache).await.unwrap();
        runtime.get_container_info("abc123").await.unwrap();
        assert_eq!(worker.info_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn single_host_resolution_is_cached_and_worker_failure_never_falls_back() {
        let local = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let monitor = monitor_with_local_runtime(
            db.clone(),
            local.clone(),
            make_alarm_service(db),
            ContainerHealthConfig::default(),
        );
        let mut cache = RuntimeCache::new();
        let first = monitor.runtime_for_node(None, &mut cache).await.unwrap();
        let second = monitor.runtime_for_node(None, &mut cache).await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(monitor.runtime_for_node(Some(7), &mut cache).await.is_err());
        assert!(monitor.runtime_for_node(Some(7), &mut cache).await.is_err());
        assert_eq!(local.info_calls.load(Ordering::Relaxed), 0);
        assert_eq!(cache.len(), 2);
    }

    #[tokio::test]
    async fn runtime_port_change_updates_row_and_notifies_routes_atomically() {
        let container = make_container_model(1);
        let mut updated = container.clone();
        updated.host_port = Some(32001);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[updated]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let mut info = deployer.get_container_info("abc123").await.unwrap();
        info.ports = vec![temps_deployer::PortMapping {
            host_port: 32001,
            container_port: 3000,
            protocol: temps_deployer::Protocol::Tcp,
            host_ip: None,
        }];
        let monitor = monitor_with_local_runtime(
            db.clone(),
            deployer,
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );
        monitor
            .persist_runtime_info(&container, &info)
            .await
            .unwrap();
        drop(monitor);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        let sql = format!("{transactions:?}");
        assert!(
            sql.contains("32001"),
            "new published port must be persisted: {sql}"
        );
        assert!(
            sql.contains("pg_notify"),
            "proxy must reload after port change: {sql}"
        );
        assert_eq!(
            transactions.len(),
            1,
            "update and notification share a transaction"
        );
    }

    #[tokio::test]
    async fn restored_running_status_and_route_notification_share_a_transaction() {
        let mut container = make_container_model(1);
        container.status = Some("exited".to_string());
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                ])
                .into_connection(),
        );
        let monitor = monitor_with_local_runtime(
            db.clone(),
            Arc::new(MockDeployer::new(0, ContainerStatus::Running)),
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );

        assert!(monitor.restore_running_status(&container).await.unwrap());

        drop(monitor);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        let sql = format!("{transactions:?}");
        assert!(sql.contains("running"), "status must be restored: {sql}");
        assert!(
            sql.contains("exited") && sql.contains("dead"),
            "only a non-intentional exit status may be replaced: {sql}"
        );
        assert!(
            sql.contains("pg_notify"),
            "the proxy must reload to route the container again: {sql}"
        );
        assert_eq!(
            transactions.len(),
            1,
            "update and notification share a transaction"
        );
    }

    #[tokio::test]
    async fn concurrently_changed_status_is_not_restored_and_does_not_notify() {
        let mut container = make_container_model(1);
        container.status = Some("exited".to_string());
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let monitor = monitor_with_local_runtime(
            db.clone(),
            Arc::new(MockDeployer::new(0, ContainerStatus::Running)),
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );

        assert!(!monitor.restore_running_status(&container).await.unwrap());

        drop(monitor);
        let sql = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(
            !sql.contains("pg_notify"),
            "nothing changed, so routes need no reload: {sql}"
        );
    }

    /// Docker info for a running container now published on host port 32001.
    async fn running_info_on_new_port() -> temps_deployer::ContainerInfo {
        let deployer = MockDeployer::new(0, ContainerStatus::Running);
        let mut info = deployer.get_container_info("abc123").await.unwrap();
        info.ports = vec![temps_deployer::PortMapping {
            host_port: 32001,
            container_port: 3000,
            protocol: temps_deployer::Protocol::Tcp,
            host_ip: None,
        }];
        info
    }

    #[tokio::test]
    async fn failed_runtime_write_does_not_restore_routing_onto_the_stale_port() {
        let mut container = make_container_model(1);
        container.status = Some("exited".to_string());
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("connection reset".to_string())])
                .into_connection(),
        );
        let monitor = monitor_with_local_runtime(
            db.clone(),
            Arc::new(MockDeployer::new(0, ContainerStatus::Running)),
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );
        let info = running_info_on_new_port().await;

        monitor
            .process_container_info(&container, &make_deployment_model(), &info)
            .await;

        drop(monitor);
        let sql = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(sql.contains("32001"), "the port write was attempted: {sql}");
        assert!(
            !sql.contains("running") && !sql.contains("pg_notify"),
            "routes must not be restored while the old port is still recorded: {sql}"
        );
    }

    #[tokio::test]
    async fn recovered_container_records_its_port_before_routing_is_restored() {
        let mut container = make_container_model(1);
        container.status = Some("exited".to_string());
        let mut updated = container.clone();
        updated.host_port = Some(32001);
        let exec_ok = || sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[updated]])
                .append_exec_results([exec_ok(), exec_ok(), exec_ok()])
                .into_connection(),
        );
        let monitor = monitor_with_local_runtime(
            db.clone(),
            Arc::new(MockDeployer::new(0, ContainerStatus::Running)),
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );
        let info = running_info_on_new_port().await;

        monitor
            .process_container_info(&container, &make_deployment_model(), &info)
            .await;

        drop(monitor);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert_eq!(transactions.len(), 2, "{transactions:?}");
        let port_write = format!("{:?}", transactions[0]);
        let restore = format!("{:?}", transactions[1]);
        assert!(port_write.contains("32001"), "{port_write}");
        assert!(
            restore.contains("running") && restore.contains("pg_notify"),
            "the status is restored only after the new port is recorded: {restore}"
        );
    }

    #[tokio::test]
    async fn authoritative_missing_mapping_clears_host_port_and_notifies_routes() {
        let invalid_mappings = [
            vec![],
            vec![temps_deployer::PortMapping {
                host_port: 32001,
                container_port: 9000,
                protocol: temps_deployer::Protocol::Tcp,
                host_ip: None,
            }],
            vec![temps_deployer::PortMapping {
                host_port: 32001,
                container_port: 3000,
                protocol: temps_deployer::Protocol::Udp,
                host_ip: None,
            }],
            vec![temps_deployer::PortMapping {
                host_port: 0,
                container_port: 3000,
                protocol: temps_deployer::Protocol::Tcp,
                host_ip: None,
            }],
        ];

        for ports in invalid_mappings {
            let container = make_container_model(1);
            let mut updated = container.clone();
            updated.host_port = None;
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([[updated]])
                    .append_exec_results([sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    }])
                    .into_connection(),
            );
            let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
            let mut info = deployer.get_container_info("abc123").await.unwrap();
            info.ports = ports;
            let monitor = monitor_with_local_runtime(
                db.clone(),
                deployer,
                make_alarm_service(db.clone()),
                ContainerHealthConfig::default(),
            );

            monitor
                .persist_runtime_info(&container, &info)
                .await
                .unwrap();
            drop(monitor);

            let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
            let sql = format!("{transactions:?}");
            assert!(
                sql.contains("host_port"),
                "host port must be cleared: {sql}"
            );
            assert!(sql.contains("pg_notify"), "routes must reload: {sql}");
            assert_eq!(transactions.len(), 1, "clear and notify must be atomic");
        }
    }

    #[tokio::test]
    async fn transient_inspection_failure_preserves_recorded_host_port() {
        let container = make_container_model(1);
        let deployment = make_deployment_model();
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        deployer.fail_container_info();
        let monitor = monitor_with_local_runtime(
            db.clone(),
            deployer.clone(),
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );

        assert!(monitor
            .check_container(
                &container,
                &deployment,
                deployer.as_ref(),
                &PublicTcpPorts::default(),
            )
            .await
            .is_err());
        drop(monitor);

        assert!(Arc::try_unwrap(db)
            .unwrap()
            .into_transaction_log()
            .is_empty());
    }

    #[test]
    fn published_port_selection_is_deterministic_across_interface_bindings() {
        let mappings = vec![
            temps_deployer::PortMapping {
                host_port: 32003,
                container_port: 3000,
                protocol: temps_deployer::Protocol::Tcp,
                host_ip: Some("192.0.2.10".to_string()),
            },
            temps_deployer::PortMapping {
                host_port: 32002,
                container_port: 3000,
                protocol: temps_deployer::Protocol::Tcp,
                host_ip: Some("::".to_string()),
            },
            temps_deployer::PortMapping {
                host_port: 32001,
                container_port: 3000,
                protocol: temps_deployer::Protocol::Tcp,
                host_ip: Some("0.0.0.0".to_string()),
            },
        ];

        assert_eq!(published_tcp_host_port(3000, &mappings), Some(32001));
        assert_eq!(
            published_tcp_host_port(3000, &mappings.into_iter().rev().collect::<Vec<_>>()),
            Some(32001),
            "Docker port ordering must not change the route target"
        );
    }

    #[test]
    fn a_route_does_not_go_through_a_claimed_public_port() {
        let binding = |host_ip: &str, host_port| temps_deployer::PortMapping {
            host_port,
            container_port: 27015,
            protocol: temps_deployer::Protocol::Tcp,
            host_ip: Some(host_ip.to_string()),
        };
        let claimed = PublicTcpPorts([(Some(7), 20007, 27015)].into());
        let route = |node_id, mut ports: Vec<_>| {
            claimed.strip_from(node_id, &mut ports);
            published_tcp_host_port(27015, &ports)
        };
        // Also where the server publishes on its private address, which is
        // where the proxy finds the app.
        for public in ["203.0.113.7", "10.0.0.5"] {
            for own in ["127.0.0.1", "10.0.0.5"] {
                let both = vec![binding(public, 20007), binding(own, 41000)];
                assert_eq!(route(Some(7), both), Some(41000), "{public} {own}");
            }
            assert_eq!(route(Some(7), vec![binding(public, 20007)]), None);
        }
        // The same number is nobody's claim on another server, and on
        // loopback it is the app's own.
        assert_eq!(route(None, vec![binding("10.0.0.5", 20007)]), Some(20007));
        assert_eq!(
            route(Some(7), vec![binding("127.0.0.1", 20007)]),
            Some(20007)
        );
    }

    #[tokio::test]
    async fn legacy_row_without_port_bindings_is_backfilled_from_inspection() {
        // A row written before `port_bindings` existed: its primary mapping is
        // already correct, but a public route added later for another port
        // has no backend until the reconciler records every published port.
        let mut container = make_container_model(1);
        container.container_port = Some(3000);
        container.host_port = Some(32001);
        container.port_bindings = None;
        let mut updated = container.clone();
        updated.port_bindings = Some(deployment_containers::ContainerPortBindings(vec![
            deployment_containers::ContainerPortBinding {
                container_port: 3000,
                host_port: 32001,
            },
            deployment_containers::ContainerPortBinding {
                container_port: 9222,
                host_port: 32999,
            },
        ]));
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[updated]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let mut info = deployer.get_container_info("abc123").await.unwrap();
        info.started_at = container.started_at;
        info.cpu_limit_cores = container.cpu_limit_cores;
        info.ports = [(3000, 32001), (9222, 32999)]
            .into_iter()
            .map(|(container_port, host_port)| temps_deployer::PortMapping {
                host_port,
                container_port,
                protocol: temps_deployer::Protocol::Tcp,
                host_ip: None,
            })
            .collect();
        let monitor = monitor_with_local_runtime(
            db.clone(),
            deployer,
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );
        monitor
            .persist_runtime_info(&container, &info)
            .await
            .unwrap();
        drop(monitor);
        let sql = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(
            sql.contains("32999"),
            "the extra published port must be recorded: {sql}"
        );
        assert!(
            sql.contains("pg_notify"),
            "routes must reload so the new mapping is used: {sql}"
        );
    }

    #[tokio::test]
    async fn missing_mapping_notification_failure_rolls_back_clear_for_retry() {
        let container = make_container_model(1);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[container.clone()]])
                .append_exec_errors([DbErr::Custom("notification failed".into())])
                .into_connection(),
        );
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let info = deployer.get_container_info("abc123").await.unwrap();
        let monitor = monitor_with_local_runtime(
            db.clone(),
            deployer,
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );
        assert!(monitor
            .persist_runtime_info(&container, &info)
            .await
            .is_err());
        drop(monitor);
        let sql = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(
            sql.contains("ROLLBACK"),
            "failed notification must roll back port update: {sql}"
        );
    }

    // ── Config tests ──────────────────────────────────────────────────

    #[test]
    fn test_container_health_config_default() {
        let config = ContainerHealthConfig::default();
        assert_eq!(config.poll_interval_secs, 30);
        assert_eq!(config.cpu_threshold_percent, 90.0);
        assert_eq!(config.memory_threshold_percent, 90.0);
        assert_eq!(config.consecutive_threshold_checks, 3);
    }

    #[test]
    fn test_container_state_clone() {
        let state = ContainerState {
            restart_count: 5,
            last_net_rx_bytes: 100,
            last_net_tx_bytes: 200,
            ..Default::default()
        };
        let cloned = state.clone();
        assert_eq!(cloned.restart_count, 5);
        assert_eq!(cloned.last_net_rx_bytes, 100);
        assert_eq!(cloned.last_net_tx_bytes, 200);
    }

    // ── Restart detection tests ───────────────────────────────────────

    #[tokio::test]
    async fn test_check_restart_count_first_check_sets_baseline() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let container = make_container_model(1);
        let deployment = make_deployment_model();

        // No DB calls for alarm on first check (just baseline)
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let db = Arc::new(db);
        let alarm_service = make_alarm_service(db.clone());

        let monitor = monitor_with_local_runtime(
            db,
            deployer.clone(),
            alarm_service,
            ContainerHealthConfig::default(),
        );

        let info = deployer.get_container_info("abc123").await.unwrap();
        monitor
            .check_restart_count(&container, &deployment, &info)
            .await;

        // Baseline should be recorded
        let states = monitor.container_states.read().await;
        assert_eq!(states.get(&1).unwrap().restart_count, 0);
    }

    #[tokio::test]
    async fn test_check_restart_count_detects_increase() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let container = make_container_model(1);
        let deployment = make_deployment_model();

        // DB calls: cooldown check (count=0) + insert alarm
        let alarm_model = temps_entities::alarms::Model {
            id: 1,
            project_id: Some(1),
            environment_id: Some(1),
            deployment_id: Some(10),
            container_id: Some(1),
            service_id: None,
            alarm_type: "container_restart".to_string(),
            severity: "info".to_string(),
            status: "firing".to_string(),
            title: "Container restarted".to_string(),
            message: None,
            metadata: None,
            fired_at: chrono::Utc::now(),
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .append_query_results(vec![vec![alarm_model]])
            .into_connection();
        let db = Arc::new(db);
        let alarm_service = make_alarm_service(db.clone());

        let monitor = monitor_with_local_runtime(
            db,
            deployer.clone(),
            alarm_service,
            ContainerHealthConfig::default(),
        );

        // First check: set baseline at 0
        let info = deployer.get_container_info("abc123").await.unwrap();
        monitor
            .check_restart_count(&container, &deployment, &info)
            .await;

        // Simulate restart: count goes to 2
        deployer.set_restart_count(2).await;
        let info = deployer.get_container_info("abc123").await.unwrap();
        monitor
            .check_restart_count(&container, &deployment, &info)
            .await;

        // State should be updated to 2
        let states = monitor.container_states.read().await;
        assert_eq!(states.get(&1).unwrap().restart_count, 2);
    }

    #[tokio::test]
    async fn test_check_restart_count_no_alarm_if_no_increase() {
        let deployer = Arc::new(MockDeployer::new(5, ContainerStatus::Running));
        let container = make_container_model(1);
        let deployment = make_deployment_model();

        // No DB calls needed (no alarm fired)
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let db = Arc::new(db);
        let alarm_service = make_alarm_service(db.clone());

        let monitor = monitor_with_local_runtime(
            db,
            deployer.clone(),
            alarm_service,
            ContainerHealthConfig::default(),
        );

        // First check: baseline at 5
        let info = deployer.get_container_info("abc123").await.unwrap();
        monitor
            .check_restart_count(&container, &deployment, &info)
            .await;

        // Second check: still 5, no alarm
        let info = deployer.get_container_info("abc123").await.unwrap();
        monitor
            .check_restart_count(&container, &deployment, &info)
            .await;

        let states = monitor.container_states.read().await;
        assert_eq!(states.get(&1).unwrap().restart_count, 5);
    }

    // ── Container status detection tests ──────────────────────────────

    #[tokio::test]
    async fn test_check_container_status_exited_fires_alarm() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Exited));
        let container = make_container_model(1);
        let deployment = make_deployment_model();

        let alarm_model = temps_entities::alarms::Model {
            id: 1,
            project_id: Some(1),
            environment_id: Some(1),
            deployment_id: Some(10),
            container_id: Some(1),
            service_id: None,
            alarm_type: "container_oom_killed".to_string(),
            severity: "critical".to_string(),
            status: "firing".to_string(),
            title: "Container exited".to_string(),
            message: None,
            metadata: None,
            fired_at: chrono::Utc::now(),
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .append_query_results(vec![vec![alarm_model]])
            .into_connection();
        let db = Arc::new(db);
        let alarm_service = make_alarm_service(db.clone());

        let monitor = monitor_with_local_runtime(
            db,
            deployer.clone(),
            alarm_service,
            ContainerHealthConfig::default(),
        );

        let info = deployer.get_container_info("abc123").await.unwrap();
        // Should fire alarm for exited container
        monitor
            .check_container_status(&container, &deployment, &info)
            .await;
    }

    #[tokio::test]
    async fn test_check_container_status_exited_skips_alarm_when_paused() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Exited));
        let container = make_container_model(1);
        let deployment = deployments::Model {
            state: "paused".to_string(),
            ..make_deployment_model()
        };

        // Query order: `is_on_demand_sleeping` reads `environments` first (not
        // found here, so it reports "not sleeping"), then `is_deployment_paused`
        // reads `deployments` live and must see `state == "paused"` — this is
        // the live re-read added after PR #835 review found the deployment
        // model passed into `check_container_status` can be a stale snapshot
        // batch-loaded once per poll cycle. No alarm-related DB calls
        // (cooldown check / insert) should happen after that: if the paused
        // check were skipped, the monitor would try to query for them and
        // this MockDatabase (with no further results queued) would surface it.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<temps_entities::environments::Model>::new()])
            .append_query_results(vec![vec![deployment.clone()]])
            .into_connection();
        let db = Arc::new(db);
        let alarm_service = make_alarm_service(db.clone());

        let monitor = monitor_with_local_runtime(
            db,
            deployer.clone(),
            alarm_service,
            ContainerHealthConfig::default(),
        );

        let info = deployer.get_container_info("abc123").await.unwrap();
        monitor
            .check_container_status(&container, &deployment, &info)
            .await;
    }

    /// Regression test: `check_all_containers` batch-loads its deployments
    /// map once per poll cycle, so the `deployment` snapshot passed into
    /// `check_container_status` can be stale by the time a specific
    /// container is reached — e.g. a pause that commits mid-cycle, after the
    /// snapshot was taken. The alarm decision must be driven by a live read,
    /// not by `deployment.state` on the passed-in snapshot: here the
    /// snapshot still says "ready" (not paused) but the live DB row is
    /// "paused", and the alarm must still be skipped.
    #[tokio::test]
    async fn test_check_container_status_uses_live_state_not_stale_snapshot() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Exited));
        let container = make_container_model(1);
        let stale_snapshot = deployments::Model {
            state: "ready".to_string(),
            ..make_deployment_model()
        };
        let live_paused_row = deployments::Model {
            state: "paused".to_string(),
            ..make_deployment_model()
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<temps_entities::environments::Model>::new()])
            .append_query_results(vec![vec![live_paused_row]])
            .into_connection();
        let db = Arc::new(db);
        let alarm_service = make_alarm_service(db.clone());

        let monitor = monitor_with_local_runtime(
            db,
            deployer.clone(),
            alarm_service,
            ContainerHealthConfig::default(),
        );

        let info = deployer.get_container_info("abc123").await.unwrap();
        // Passing the stale, still-"ready" snapshot: if the implementation
        // regressed to reading `stale_snapshot.state` instead of doing a
        // live lookup, it would try to fire an alarm here and hit
        // unmocked DB calls this MockDatabase has no results queued for.
        monitor
            .check_container_status(&container, &stale_snapshot, &info)
            .await;
    }

    #[tokio::test]
    async fn test_check_container_status_running_no_alarm() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let container = make_container_model(1);
        let deployment = make_deployment_model();

        // No DB calls needed (no alarm)
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let db = Arc::new(db);
        let alarm_service = make_alarm_service(db.clone());

        let monitor = monitor_with_local_runtime(
            db,
            deployer.clone(),
            alarm_service,
            ContainerHealthConfig::default(),
        );

        let info = deployer.get_container_info("abc123").await.unwrap();
        // Should not fire alarm for running container
        monitor
            .check_container_status(&container, &deployment, &info)
            .await;
    }

    #[tokio::test]
    async fn paused_and_created_containers_do_not_report_recovery() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let monitor = make_monitor(deployer.clone());
        let container = make_container_model(1);
        let deployment = make_deployment_model();
        monitor.log_state.exited.record_failure(container.id);
        let mut info = deployer.get_container_info("abc123").await.unwrap();
        for status in [
            ContainerStatus::Created,
            ContainerStatus::Paused,
            ContainerStatus::Stopped,
        ] {
            info.status = status;
            monitor
                .check_container_status(&container, &deployment, &info)
                .await;
            assert!(monitor.log_state.exited.is_failing(&container.id));
        }
        info.status = ContainerStatus::Running;
        monitor
            .check_container_status(&container, &deployment, &info)
            .await;
        assert!(!monitor.log_state.exited.is_failing(&container.id));
    }

    // ── Resource threshold tests ──────────────────────────────────────

    /// Build a monitor over a mock deployer, with no metrics store.
    fn make_monitor(deployer: Arc<MockDeployer>) -> ContainerHealthMonitor {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let alarm_service = make_alarm_service(db.clone());
        monitor_with_local_runtime(
            db,
            deployer,
            alarm_service,
            ContainerHealthConfig::default(),
        )
    }

    #[tokio::test]
    async fn test_uncapped_container_does_not_breach_at_one_core_of_many() {
        // Regression: with no CPU limit, one saturated core used to normalise to
        // 100% and trip the 90% threshold — on a host with 7 idle cores.
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        deployer.set_cpu(100.0, None, 8).await;
        let container = make_container_model(1);
        let deployment = make_deployment_model();

        let monitor = make_monitor(deployer.clone());
        monitor
            .check_resource_usage(&container, &deployment, deployer.as_ref())
            .await;

        let counters = monitor.resource_counters.read().await;
        assert!(
            counters.get(&(1, "high_cpu")).is_none(),
            "uncapped container using 1 of 8 cores must not count as a CPU breach"
        );
    }

    #[tokio::test]
    async fn test_uncapped_container_breaches_when_it_saturates_the_host() {
        // 7.8 of 8 cores == 97.5% of what it's allowed: a real breach.
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        deployer.set_cpu(780.0, None, 8).await;
        let container = make_container_model(1);
        let deployment = make_deployment_model();

        let monitor = make_monitor(deployer.clone());
        monitor
            .check_resource_usage(&container, &deployment, deployer.as_ref())
            .await;

        let counters = monitor.resource_counters.read().await;
        assert_eq!(*counters.get(&(1, "high_cpu")).unwrap(), 1);
    }

    #[tokio::test]
    async fn test_capped_container_breaches_against_its_own_limit() {
        // 0.48 cores against a 0.5-core cap == 96%, even though the 8-core host
        // is almost entirely idle.
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        deployer.set_cpu(48.0, Some(0.5), 8).await;
        let container = make_container_model(1);
        let deployment = make_deployment_model();

        let monitor = make_monitor(deployer.clone());
        monitor
            .check_resource_usage(&container, &deployment, deployer.as_ref())
            .await;

        let counters = monitor.resource_counters.read().await;
        assert_eq!(*counters.get(&(1, "high_cpu")).unwrap(), 1);
    }

    #[tokio::test]
    async fn test_resource_counter_increments_before_alarm() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let container = make_container_model(1);
        let deployment = make_deployment_model();

        // No DB calls until we hit consecutive_threshold_checks
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let db = Arc::new(db);
        let alarm_service = make_alarm_service(db.clone());

        let config = ContainerHealthConfig {
            consecutive_threshold_checks: 3,
            ..ContainerHealthConfig::default()
        };

        let monitor = monitor_with_local_runtime(db, deployer.clone(), alarm_service, config);

        // Breach 1: should NOT fire alarm
        monitor
            .handle_resource_threshold(
                &container,
                &deployment,
                AlarmType::HighCpu,
                AlarmSeverity::Warning,
                "CPU high".to_string(),
                "CPU at 95%".to_string(),
                serde_json::json!({"cpu_percent": 95.0}),
            )
            .await;

        let counters = monitor.resource_counters.read().await;
        assert_eq!(*counters.get(&(1, "high_cpu")).unwrap(), 1);
        drop(counters);

        // Breach 2: still should NOT fire alarm
        monitor
            .handle_resource_threshold(
                &container,
                &deployment,
                AlarmType::HighCpu,
                AlarmSeverity::Warning,
                "CPU high".to_string(),
                "CPU at 95%".to_string(),
                serde_json::json!({"cpu_percent": 95.0}),
            )
            .await;

        let counters = monitor.resource_counters.read().await;
        assert_eq!(*counters.get(&(1, "high_cpu")).unwrap(), 2);
    }

    #[tokio::test]
    async fn test_resource_counter_resets_below_threshold() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let _container = make_container_model(1);

        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let db = Arc::new(db);
        let alarm_service = make_alarm_service(db.clone());

        let monitor = monitor_with_local_runtime(
            db,
            deployer,
            alarm_service,
            ContainerHealthConfig::default(),
        );

        // Manually set a counter
        {
            let mut counters = monitor.resource_counters.write().await;
            counters.insert((1, "high_cpu"), 2);
        }

        // Reset it
        monitor.reset_resource_counter(1, "high_cpu").await;

        let counters = monitor.resource_counters.read().await;
        assert!(counters.get(&(1, "high_cpu")).is_none());
    }

    // ── State pruning tests ───────────────────────────────────────────

    #[tokio::test]
    async fn test_state_pruning_removes_stale_containers() {
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));

        // DB returns only container id=1, but we have cached state for id=1 and id=2
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_container_model(1)]])
            // For check_container: deployment lookup
            .append_query_results(vec![vec![make_deployment_model()]])
            .into_connection();
        let db = Arc::new(db);
        let alarm_service = make_alarm_service(db.clone());

        let monitor = monitor_with_local_runtime(
            db,
            deployer,
            alarm_service,
            ContainerHealthConfig::default(),
        );

        // Pre-populate state for containers 1 and 2
        {
            let mut states = monitor.container_states.write().await;
            states.insert(
                1,
                ContainerState {
                    restart_count: 0,
                    last_net_rx_bytes: 0,
                    last_net_tx_bytes: 0,
                    ..Default::default()
                },
            );
            states.insert(
                2,
                ContainerState {
                    restart_count: 5,
                    last_net_rx_bytes: 0,
                    last_net_tx_bytes: 0,
                    ..Default::default()
                },
            );
        }
        {
            let mut counters = monitor.resource_counters.write().await;
            counters.insert((2, "high_cpu"), 2);
        }

        // After check_all_containers, container 2 should be pruned
        // Container 1 remains but its resource counters may be reset by the health check
        skip_removed_container_sweep(&monitor).await;
        let _ = monitor.check_all_containers().await;

        let states = monitor.container_states.read().await;
        assert!(states.contains_key(&1), "Container 1 state should survive");
        assert!(
            !states.contains_key(&2),
            "Container 2 state should be pruned"
        );

        let counters = monitor.resource_counters.read().await;
        assert!(
            !counters.contains_key(&(2, "high_cpu")),
            "Counter for container 2 should be pruned"
        );
    }

    // ── Exit alarms against a real database ───────────────────────────
    //
    // Regression coverage for container-exit alarms that kept firing every
    // poll cycle for a long-superseded deployment's container (exited days
    // earlier, while a much newer deployment served traffic).
    // The monitor treated every non-deleted `deployment_containers` row as
    // "expected to be running", so any row whose teardown was missed paged
    // forever.

    struct ExitFixture {
        _database: temps_test_utils::TestDatabase,
        db: Arc<sea_orm::DatabaseConnection>,
        environment_id: i32,
    }

    async fn exit_fixture() -> Option<ExitFixture> {
        use sea_orm::ActiveModelTrait;
        use temps_entities::{
            environments, preset::Preset, projects, upstream_config::UpstreamList,
        };

        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping container exit alarm test: Docker runtime unavailable");
                return None;
            }
            Err(error) => panic!("Could not create isolated test database: {error}"),
        };
        let db = database.connection_arc();
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("app".to_string()),
            slug: Set("app".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("app".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            host: Set("app.example.com".to_string()),
            subdomain: Set("app.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        Some(ExitFixture {
            _database: database,
            db,
            environment_id: environment.id,
        })
    }

    impl ExitFixture {
        async fn deployment(&self, slug: &str, state: &str) -> deployments::Model {
            use sea_orm::ActiveModelTrait;
            let environment = temps_entities::environments::Entity::find_by_id(self.environment_id)
                .one(self.db.as_ref())
                .await
                .unwrap()
                .unwrap();
            deployments::ActiveModel {
                project_id: Set(environment.project_id),
                environment_id: Set(self.environment_id),
                slug: Set(slug.to_string()),
                state: Set(state.to_string()),
                metadata: Set(Some(deployments::DeploymentMetadata::default())),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .unwrap()
        }

        async fn serve(&self, deployment: &deployments::Model) {
            use sea_orm::ActiveModelTrait;
            temps_entities::environments::ActiveModel {
                id: Set(self.environment_id),
                current_deployment_id: Set(Some(deployment.id)),
                ..Default::default()
            }
            .update(self.db.as_ref())
            .await
            .unwrap();
        }

        async fn container(
            &self,
            deployment: &deployments::Model,
            status: &str,
        ) -> deployment_containers::Model {
            use sea_orm::ActiveModelTrait;
            deployment_containers::ActiveModel {
                deployment_id: Set(deployment.id),
                container_id: Set(format!("{}-container", deployment.slug)),
                container_name: Set(deployment.slug.clone()),
                container_port: Set(Some(3000)),
                status: Set(Some(status.to_string())),
                created_at: Set(chrono::Utc::now()),
                deployed_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .unwrap()
        }

        /// Run one monitor poll with every container reported as exited(1).
        async fn poll_with_exited_containers(&self) {
            self.poll_with_status(ContainerStatus::Exited).await;
        }

        /// Run one monitor poll with every container in `status`.
        async fn poll_with_status(&self, status: ContainerStatus) {
            self.poll(status, None).await;
        }

        /// Run one monitor poll with every container in `status`, reporting
        /// Docker's `started_at` as `started_at`.
        async fn poll(
            &self,
            status: ContainerStatus,
            started_at: Option<chrono::DateTime<chrono::Utc>>,
        ) {
            let deployer = Arc::new(MockDeployer::new(0, status));
            {
                deployer.info.lock().await.started_at = started_at;
                let mut info = deployer.info.lock().await;
                info.exit_code = Some(1);
                info.exit_reason = Some("Exit code 1".to_string());
            }
            let monitor = monitor_with_local_runtime(
                self.db.clone(),
                deployer,
                make_alarm_service(self.db.clone()),
                ContainerHealthConfig::default(),
            );
            monitor.check_all_containers().await.unwrap();
        }

        async fn alarms(&self) -> Vec<temps_entities::alarms::Model> {
            temps_entities::alarms::Entity::find()
                .all(self.db.as_ref())
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    async fn exited_container_of_superseded_deployment_does_not_alarm() {
        let Some(fixture) = exit_fixture().await else {
            return;
        };
        // app-1 was superseded long ago but its row was never retired;
        // app-8 is what the environment serves now.
        let superseded = fixture.deployment("app-1", "stopped").await;
        let current = fixture.deployment("app-8", "completed").await;
        fixture.serve(&current).await;
        let orphan = fixture.container(&superseded, "exited").await;

        fixture.poll_with_exited_containers().await;
        fixture.poll_with_exited_containers().await;

        let alarms = fixture.alarms().await;
        assert!(
            alarms.is_empty(),
            "a superseded deployment's exited container must not page: {alarms:?}"
        );
        // Exit metadata is still recorded so the UI can show why it is down.
        let row = deployment_containers::Entity::find_by_id(orphan.id)
            .one(fixture.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.exit_code, Some(1));
    }

    #[tokio::test]
    async fn exited_container_of_current_deployment_still_alarms() {
        let Some(fixture) = exit_fixture().await else {
            return;
        };
        let current = fixture.deployment("app-8", "completed").await;
        fixture.serve(&current).await;
        let container = fixture.container(&current, "running").await;

        fixture.poll_with_exited_containers().await;

        let alarms = fixture.alarms().await;
        assert_eq!(alarms.len(), 1, "the serving container crashed: {alarms:?}");
        assert_eq!(alarms[0].alarm_type, "container_crash");
        assert_eq!(alarms[0].container_id, Some(container.id));
        assert_eq!(alarms[0].deployment_id, Some(current.id));
    }

    #[tokio::test]
    async fn user_stopped_container_does_not_alarm_and_keeps_its_status() {
        let Some(fixture) = exit_fixture().await else {
            return;
        };
        let current = fixture.deployment("app-8", "completed").await;
        fixture.serve(&current).await;
        let stopped = fixture.container(&current, "stopped").await;
        let retained = fixture
            .container(
                &fixture.deployment("app-9", "failed").await,
                "retained:stopped-after-failed-readiness",
            )
            .await;

        fixture.poll_with_exited_containers().await;
        fixture.poll_with_exited_containers().await;

        assert!(fixture.alarms().await.is_empty());
        for (id, status) in [
            (stopped.id, "stopped"),
            (retained.id, "retained:stopped-after-failed-readiness"),
        ] {
            let row = deployment_containers::Entity::find_by_id(id)
                .one(fixture.db.as_ref())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                row.status.as_deref(),
                Some(status),
                "the poll must not overwrite an intentional stop with Docker's state"
            );
            assert_eq!(row.exit_code, Some(1));
        }
    }

    #[tokio::test]
    async fn restarted_user_stopped_container_alarms_on_its_next_crash() {
        let Some(fixture) = exit_fixture().await else {
            return;
        };
        let current = fixture.deployment("app-8", "completed").await;
        fixture.serve(&current).await;
        let container = fixture.container(&current, "stopped").await;

        // Started again (by hand or by Docker's restart policy).
        fixture.poll_with_status(ContainerStatus::Running).await;
        let row = deployment_containers::Entity::find_by_id(container.id)
            .one(fixture.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status.as_deref(), Some("running"));

        fixture.poll_with_exited_containers().await;
        let alarms = fixture.alarms().await;
        assert_eq!(
            alarms.len(),
            1,
            "a crash after the restart is a real crash: {alarms:?}"
        );
    }

    /// Issue #1334: a container that crashed or was `docker stop`ped is
    /// recorded as "exited", which the route table never routes. Once it runs
    /// again the poll must mark it "running" (and reload routes), otherwise
    /// its app stays off the network after recovering.
    #[tokio::test]
    async fn restarted_exited_container_is_running_again() {
        let Some(fixture) = exit_fixture().await else {
            return;
        };
        let current = fixture.deployment("app-8", "completed").await;
        fixture.serve(&current).await;
        let crashed = fixture.container(&current, "exited").await;
        let died = fixture
            .container(&fixture.deployment("app-9", "completed").await, "dead")
            .await;
        let retained = fixture
            .container(
                &fixture.deployment("app-10", "failed").await,
                "retained:stopped-after-failed-readiness",
            )
            .await;

        fixture.poll_with_status(ContainerStatus::Running).await;

        for (id, expected) in [
            (crashed.id, "running"),
            (died.id, "running"),
            // An intentional marker is not a crash status: unchanged.
            (retained.id, "retained:stopped-after-failed-readiness"),
        ] {
            let row = deployment_containers::Entity::find_by_id(id)
                .one(fixture.db.as_ref())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status.as_deref(), Some(expected), "container {id}");
        }

        // Back to normal: its next crash is a real crash.
        fixture.poll_with_exited_containers().await;
        let alarms = fixture.alarms().await;
        assert!(
            alarms
                .iter()
                .any(|alarm| alarm.container_id == Some(crashed.id)),
            "a crash after the recovery must alarm: {alarms:?}"
        );
    }

    /// The restore is conditional on the status the poll read: a container
    /// stopped by the user in the meantime keeps its marker.
    #[tokio::test]
    async fn restoring_running_status_never_overwrites_a_concurrent_stop() {
        let Some(fixture) = exit_fixture().await else {
            return;
        };
        let current = fixture.deployment("app-8", "completed").await;
        fixture.serve(&current).await;
        let stopped = fixture.container(&current, "stopped").await;
        // The poll's snapshot still says "exited"; the user stopped it since.
        let mut stale_snapshot = stopped.clone();
        stale_snapshot.status = Some("exited".to_string());

        let monitor = monitor_with_local_runtime(
            fixture.db.clone(),
            Arc::new(MockDeployer::new(0, ContainerStatus::Running)),
            make_alarm_service(fixture.db.clone()),
            ContainerHealthConfig::default(),
        );
        assert!(!monitor
            .restore_running_status(&stale_snapshot)
            .await
            .unwrap());

        let row = deployment_containers::Entity::find_by_id(stopped.id)
            .one(fixture.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status.as_deref(), Some("stopped"));
    }

    #[tokio::test]
    async fn exited_container_of_environment_without_current_deployment_does_not_alarm() {
        let Some(fixture) = exit_fixture().await else {
            return;
        };
        // No `serve`: the environment has no current deployment at all.
        let deployment = fixture.deployment("app-1", "completed").await;
        fixture.container(&deployment, "running").await;

        fixture.poll_with_exited_containers().await;

        assert!(fixture.alarms().await.is_empty());
    }

    #[tokio::test]
    async fn unreadable_environment_does_not_silence_an_exit() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("connection reset".to_string())])
                .into_connection(),
        );
        let monitor = monitor_with_local_runtime(
            db.clone(),
            Arc::new(MockDeployer::new(0, ContainerStatus::Exited)),
            make_alarm_service(db),
            ContainerHealthConfig::default(),
        );

        let reason = monitor
            .exit_not_alarmable_reason(&make_deployment_model())
            .await;

        assert_eq!(reason, None, "an unreadable environment must still alarm");
    }

    /// A timestamp `ago` in the past with a sub-microsecond component, the
    /// way Docker reports container start and finish times.
    fn docker_precision_timestamp(ago: chrono::Duration) -> chrono::DateTime<chrono::Utc> {
        use chrono::SubsecRound;
        (chrono::Utc::now() - ago).trunc_subsecs(0) + chrono::Duration::nanoseconds(123_456_789)
    }

    #[tokio::test]
    async fn crash_after_unobserved_restart_of_user_stopped_container_alarms() {
        use sea_orm::ActiveModelTrait;
        let Some(fixture) = exit_fixture().await else {
            return;
        };
        let current = fixture.deployment("app-8", "completed").await;
        fixture.serve(&current).await;
        let container = fixture.container(&current, "stopped").await;
        // Nanosecond precision, like Docker's `StartedAt`: Postgres keeps
        // only microseconds, so the stored copy is truncated.
        let stopped_run_started = docker_precision_timestamp(chrono::Duration::hours(1));
        deployment_containers::ActiveModel {
            id: Set(container.id),
            started_at: Set(Some(stopped_run_started)),
            ..Default::default()
        }
        .update(fixture.db.as_ref())
        .await
        .unwrap();

        // Still the run the user stopped: no alarm.
        fixture
            .poll(ContainerStatus::Exited, Some(stopped_run_started))
            .await;
        assert!(fixture.alarms().await.is_empty());

        // Started again and crashed between two polls: never seen running,
        // but Docker's start time moved on.
        fixture
            .poll(
                ContainerStatus::Exited,
                Some(stopped_run_started + chrono::Duration::minutes(30)),
            )
            .await;

        let alarms = fixture.alarms().await;
        assert_eq!(alarms.len(), 1, "the new run crashed: {alarms:?}");
        let row = deployment_containers::Entity::find_by_id(container.id)
            .one(fixture.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status.as_deref(), Some("exited"));
    }

    #[tokio::test]
    async fn restart_then_user_stop_between_polls_does_not_alarm() {
        use sea_orm::ActiveModelTrait;
        let Some(fixture) = exit_fixture().await else {
            return;
        };
        let current = fixture.deployment("app-8", "completed").await;
        fixture.serve(&current).await;
        let container = fixture.container(&current, "stopped").await;
        let last_seen_start = chrono::Utc::now() - chrono::Duration::hours(1);
        let stopped_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        deployment_containers::ActiveModel {
            id: Set(container.id),
            started_at: Set(Some(last_seen_start)),
            finished_at: Set(Some(stopped_at)),
            ..Default::default()
        }
        .update(fixture.db.as_ref())
        .await
        .unwrap();

        // Restarted after the last poll, then stopped by the user before the
        // next one: Docker's start time is newer than the recorded start but
        // older than the stop.
        fixture
            .poll(
                ContainerStatus::Exited,
                Some(stopped_at - chrono::Duration::minutes(1)),
            )
            .await;

        assert!(fixture.alarms().await.is_empty());
        let row = deployment_containers::Entity::find_by_id(container.id)
            .one(fixture.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status.as_deref(), Some("stopped"));
    }

    #[tokio::test]
    async fn crash_after_restart_following_recorded_stop_alarms() {
        use sea_orm::ActiveModelTrait;
        let Some(fixture) = exit_fixture().await else {
            return;
        };
        let current = fixture.deployment("app-8", "completed").await;
        fixture.serve(&current).await;
        let container = fixture.container(&current, "stopped").await;
        let stopped_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        deployment_containers::ActiveModel {
            id: Set(container.id),
            started_at: Set(Some(stopped_at - chrono::Duration::hours(1))),
            finished_at: Set(Some(stopped_at)),
            ..Default::default()
        }
        .update(fixture.db.as_ref())
        .await
        .unwrap();

        fixture
            .poll(
                ContainerStatus::Exited,
                Some(stopped_at + chrono::Duration::minutes(1)),
            )
            .await;

        assert_eq!(fixture.alarms().await.len(), 1);
    }
    #[tokio::test]
    async fn health_probe_portless_runtime_skips_port_lookup_and_route_notification() {
        let mut container = make_container_model(1);
        container.container_port = None;
        container.host_port = None;
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let mut info = deployer.get_container_info("worker").await.unwrap();
        info.started_at = container.started_at;
        info.cpu_limit_cores = container.cpu_limit_cores;
        // Published side ports must never turn a portless worker into a route.
        info.ports = vec![temps_deployer::PortMapping {
            container_port: 9000,
            host_port: 31000,
            protocol: temps_deployer::Protocol::Tcp,
            host_ip: None,
        }];
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let monitor = monitor_with_local_runtime(
            db.clone(),
            deployer,
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );
        monitor
            .persist_runtime_info(&container, &info)
            .await
            .unwrap();
        drop(monitor);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert!(
            transactions.is_empty(),
            "portless worker must not look up bindings, update ports, or notify routes"
        );
    }
    #[tokio::test]
    async fn health_probe_portless_runtime_keeps_metrics_metadata_without_notifying_routes() {
        let mut container = make_container_model(1);
        container.container_port = None;
        container.host_port = None;
        let mut updated = container.clone();
        updated.cpu_limit_cores = Some(0.5);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[updated]])
                .into_connection(),
        );
        let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
        let mut info = deployer.get_container_info("worker").await.unwrap();
        info.cpu_limit_cores = Some(0.5);
        let monitor = monitor_with_local_runtime(
            db.clone(),
            deployer,
            make_alarm_service(db.clone()),
            ContainerHealthConfig::default(),
        );
        monitor
            .persist_runtime_info(&container, &info)
            .await
            .unwrap();
        drop(monitor);
        let sql = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(sql.contains("cpu_limit_cores"));
        assert!(!sql.contains("pg_notify"));
        assert!(!sql.contains("SET \"host_port\""));
    }
}
