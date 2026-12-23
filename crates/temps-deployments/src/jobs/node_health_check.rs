// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Periodic job that checks node health, marks stale nodes as offline,
//! and triggers failover redeployment for affected environments.
//!
//! Runs on the control plane every 60 seconds. Nodes that haven't sent
//! a heartbeat in >90 seconds are marked offline and operators are alerted.
//!
//! Failover is deliberately NOT tied to that transition. Going offline only
//! means the control plane stopped hearing from the agent — a short network
//! partition or a stalled control plane looks identical to a dead machine, and
//! the node's containers usually keep serving traffic throughout. Redeploying
//! every single-replica environment on the node is disruptive, so it waits
//! until the node has been silent for `settings.multi_node
//! .node_failover_after_secs` (default 300s) and runs once per outage.

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use std::collections::{HashMap, HashSet};

use temps_entities::nodes;
use temps_monitoring::alarm_service::{AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};

use crate::services::node_service::{
    AffectedDeployment, FailedOverReplica, NodeError, NodeService, RetireReason,
};
use crate::services::{
    CapacityRestore, DeploymentError, RecoveryPlacement, MAX_REDEPLOY_PLAN_BATCH,
};
use crate::DeploymentService;

mod lost_node_services;
mod pinned_recovery;
pub use lost_node_services::{
    mark_services_on_silent_drained_nodes, reconcile_failed_over_node_services,
    restore_services_on_recovered_nodes, spawn_member_removal_cleanup, spawn_serial_pass,
};
mod replica_return;
use pinned_recovery::{
    blocked_recovery_alarm, failover_alarm_text, unavailable_pins, under_replicated_alarm,
    BlockedRecovery, FailoverSummary, ReplicaServing, UnderReplicated,
};
pub use replica_return::{restore_recovered_replicas, ReplicaReturnSummary};
pub use temps_nodes::services::node_health::{
    latest_control_plane_metrics, notify_node_recovered, refresh_control_plane_metrics,
    spawn_node_alarm_recovery,
};

/// Threshold in seconds — nodes with older heartbeats are marked offline.
/// The same threshold decides when a node may be removed as gone (ADR 057).
const HEARTBEAT_STALE_THRESHOLD_SECS: i64 =
    crate::services::node_service::NODE_HEARTBEAT_STALE_SECS;

/// Longest gap between two health ticks that still counts as watching
/// heartbeats continuously. The loop ticks every 60s; a longer gap means the
/// control plane was not running (or not scheduling), so it recorded no
/// heartbeat in the meantime.
const MAX_HEALTH_TICK_GAP_SECS: i64 = 180;

/// Failed-over replicas restored per health tick, so one pass stays bounded
/// however many accumulated while nodes were offline.
const MAX_REPLICA_RESTORES_PER_TICK: u64 = 100;

/// How long a queued restoring redeploy has to replace its deployment before
/// it is queued again. Long enough for an image pull and rollout; a redeploy
/// still in flight when it passes is not duplicated (the job processor drops
/// a recovery of a deployment that already has one in flight).
const REPLICA_RESTORE_RETRY_SECS: i64 = 600;

/// When the control plane started watching node heartbeats, for the current
/// stretch of uninterrupted health ticks.
///
/// A node's silence is only counted from this moment: while the control
/// plane is down it records no heartbeat, so a heartbeat older than this says
/// nothing about the node. Without it, the first tick after an outage longer
/// than the failover grace period marked every worker offline from its
/// pre-outage heartbeat and failed its workloads over in the same second,
/// before any agent could report (#1384).
#[derive(Debug, Clone)]
pub struct HeartbeatWatch {
    since: chrono::DateTime<chrono::Utc>,
    last_tick: Option<chrono::DateTime<chrono::Utc>>,
}

impl HeartbeatWatch {
    /// Start watching at `now` (control plane start).
    pub fn start(now: chrono::DateTime<chrono::Utc>) -> Self {
        Self {
            since: now,
            last_tick: None,
        }
    }

    /// Record a health tick at `now` and return when the current stretch of
    /// watching began. A gap longer than [`MAX_HEALTH_TICK_GAP_SECS`] since
    /// the previous tick starts a new stretch.
    pub fn tick(&mut self, now: chrono::DateTime<chrono::Utc>) -> chrono::DateTime<chrono::Utc> {
        if let Some(last_tick) = self.last_tick {
            if now - last_tick > chrono::Duration::seconds(MAX_HEALTH_TICK_GAP_SECS) {
                tracing::warn!(
                    gap_secs = (now - last_tick).num_seconds(),
                    "Node health checks were interrupted; node heartbeat grace periods restart now"
                );
                self.since = now;
            }
        }
        self.last_tick = Some(now);
        self.since
    }
}

/// Runs a single health check pass across all active nodes.
///
/// This is designed to be called by a scheduler (e.g., every 60 seconds).
/// It does NOT run in a loop itself.
///
/// Silence is counted from `watching_since` at the earliest (see
/// [`HeartbeatWatch`]), so no node is marked offline until the control
/// plane has itself been watching for the whole threshold.
///
/// Returns the list of node IDs that were marked offline (for failover).
pub async fn check_node_health(
    node_service: &NodeService,
    db: &DatabaseConnection,
    watching_since: chrono::DateTime<chrono::Utc>,
) -> Vec<i32> {
    let cutoff = chrono::Utc::now() - chrono::Duration::seconds(HEARTBEAT_STALE_THRESHOLD_SECS);
    if watching_since >= cutoff {
        tracing::debug!(
            watching_since = %watching_since,
            "Node health check: within the heartbeat threshold of the control plane starting to \
             watch; not marking any node offline yet"
        );
        return vec![];
    }

    // Find nodes expected to be heartbeating that have stopped. A draining node
    // is still one: a dead node must not look like it's working through
    // maintenance. A `drained` node may have been shut down on purpose.
    let stale_nodes = match nodes::Entity::find()
        .filter(nodes::Column::Status.is_in(["active", "draining"]))
        .filter(
            nodes::Column::LastHeartbeat
                .lt(cutoff)
                .or(nodes::Column::LastHeartbeat.is_null()),
        )
        .all(db)
        .await
    {
        Ok(nodes) => nodes,
        Err(e) => {
            tracing::error!("Failed to query nodes for health check: {}", e);
            return vec![];
        }
    };

    let mut marked_offline = Vec::new();

    for node in &stale_nodes {
        tracing::warn!(
            node_id = node.id,
            node_name = %node.name,
            last_heartbeat = ?node.last_heartbeat,
            "Node heartbeat stale, marking as offline"
        );

        if let Err(e) = node_service.mark_offline(node.id).await {
            tracing::error!(
                node_id = node.id,
                node_name = %node.name,
                "Failed to mark node as offline: {}",
                e
            );
        } else {
            marked_offline.push(node.id);
        }
    }

    if !marked_offline.is_empty() {
        tracing::info!(
            count = marked_offline.len(),
            "Node health check completed: marked {} node(s) offline",
            marked_offline.len()
        );
    }

    marked_offline
}

/// Notify operators that worker nodes went offline (ADR-020 / monitoring).
///
/// Called by the health-check loop right after `check_node_health` marks
/// nodes offline. Sends one Alert-priority notification per node through the
/// shared notification pipeline (email / Slack / webhook, per the operator's
/// configured channels). A node is only marked offline on the active->offline
/// transition, so this fires exactly once per outage — no repeat spam while a
/// node stays down. Best-effort: delivery failures are logged, never fatal.
///
/// `failover_after_secs` is the configured grace period (`None` = automatic
/// failover disabled), so the alert states what will actually happen next
/// instead of claiming workloads are already moving.
pub async fn notify_nodes_offline(
    offline_node_ids: &[i32],
    node_service: &NodeService,
    alarm_service: &std::sync::Arc<AlarmService>,
    failover_after_secs: Option<u64>,
) {
    for &node_id in offline_node_ids {
        let (name, mac_worker) = node_service
            .get_by_id(node_id)
            .await
            .map(|n| {
                let mac = n.is_mac_worker();
                (n.name, mac)
            })
            .unwrap_or_else(|_| (format!("node-{}", node_id), false));
        let (severity, title, message) =
            offline_alarm_text(&name, node_id, mac_worker, failover_after_secs);

        // Nodes are host-wide, not project-scoped: the alarm's node is its
        // `metadata.node_id`, which scopes its cooldown and its resolution, so
        // each offline node has its own alarm until that node recovers.
        let request = FireAlarmRequest {
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::NodeOffline,
            severity,
            title,
            message,
            metadata: Some(serde_json::json!({
                "node_id": node_id,
                "node_name": name,
            })),
        };

        match alarm_service.fire_alarm(request).await {
            Ok(_) => tracing::info!(node_id, node_name = %name, "Fired node-offline alarm"),
            Err(e) => tracing::error!(
                node_id,
                node_name = %name,
                "Failed to fire node-offline alarm: {}",
                e
            ),
        }
    }
}

/// Send one resource-pressure alert. The title is STABLE (value lives in the
/// body) so the notification pipeline's batch-key throttle collapses repeated
/// alerts for the same node+metric.
async fn send_node_resource_alert(
    alarm_service: &std::sync::Arc<AlarmService>,
    node_name: &str,
    node_id: i32,
    metric: &str,
    value: f64,
    threshold: f64,
) {
    // The node scopes its cooldown; the metric does not, so a second metric
    // breaching on the same node waits out the cooldown and fires on a later
    // tick.
    let request = FireAlarmRequest {
        project_id: None,
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: None,
        alarm_type: AlarmType::NodeResourcePressure,
        severity: AlarmSeverity::Warning,
        title: format!("Worker node '{}' {} usage is high", node_name, metric),
        message: format!(
            "{} on node '{}' (id {}) is at {:.1}% (alert threshold {:.0}%).",
            metric, node_name, node_id, value, threshold
        ),
        metadata: Some(serde_json::json!({
            "node_id": node_id,
            "node_name": node_name,
            "metric": metric,
            "value_percent": value,
            "threshold_percent": threshold,
        })),
    };
    if let Err(e) = alarm_service.fire_alarm(request).await {
        tracing::error!(node_id, metric, "Failed to fire node resource alarm: {}", e);
    } else {
        tracing::info!(node_id, node_name = %node_name, metric, value, "Fired node resource alarm");
    }
}

/// Health ticks in a row a metric must be at or under its threshold before
/// its alarm closes, so one quiet sample of a busy node does not close it.
const RESOURCE_CLEAR_TICKS: u32 = 5;

/// How long each open resource alarm's metric has been back under its
/// threshold. Owned by the health loop; losing it (a restart) only delays
/// closing an alarm by [`RESOURCE_CLEAR_TICKS`].
#[derive(Debug, Default)]
pub struct NodeResourceWatch {
    clear_ticks: HashMap<(i32, String), u32>,
}

/// A node whose resource usage is judged on this tick.
struct ResourceNode<'a> {
    id: i32,
    name: &'a str,
    capacity: &'a serde_json::Value,
}

/// The operator's alert thresholds (`settings.multi_node.node_*_alert_percent`,
/// 90% by default). `None` disables alerting for that metric.
#[derive(Debug, Clone, Copy)]
struct ResourceThresholds {
    cpu: Option<f64>,
    memory: Option<f64>,
    disk: Option<f64>,
}

impl ResourceThresholds {
    fn of(settings: &temps_config::MultiNodeSettings) -> Self {
        Self {
            cpu: settings.node_cpu_alert_percent,
            memory: settings.node_memory_alert_percent,
            disk: settings.node_disk_alert_percent,
        }
    }

    /// Whether the operator turned alerting on `metric` off. `false` for a
    /// metric this build does not know.
    fn turned_off(self, metric: &str) -> bool {
        match metric {
            "CPU" => self.cpu.is_none(),
            "memory" => self.memory.is_none(),
            "disk" => self.disk.is_none(),
            _ => false,
        }
    }
}

/// What a check knows about a node it does not judge on this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeStanding {
    /// No such node any more: its alarms close.
    Removed,
    /// Known but not active. Its last numbers are old, so they close nothing
    /// and count for nothing.
    Inactive,
    /// Another check judges it.
    Elsewhere,
}

/// Node and metric of a resource alarm. `None` for metadata this build does
/// not write.
fn resource_alarm_scope(alarm: &temps_entities::alarms::Model) -> Option<(i32, String)> {
    let metadata = alarm.metadata.as_ref()?;
    let node_id = i32::try_from(metadata.get("node_id")?.as_i64()?).ok()?;
    let metric = metadata.get("metric")?.as_str()?;
    Some((node_id, metric.to_string()))
}

impl NodeResourceWatch {
    /// Whether the open alarm on `(node_id, metric)` closes now, given what
    /// `node` reports. Call once per alarmed metric and tick.
    fn closes(
        &mut self,
        node: &ResourceNode<'_>,
        metric: &str,
        thresholds: ResourceThresholds,
    ) -> bool {
        let key = (node.id, metric.to_string());
        let reading = resource_readings(node.capacity, thresholds)
            .into_iter()
            .find(|reading| reading.metric == metric);
        let closes = match reading {
            // Alerting on it was turned off: nothing would ever close it.
            Some(ResourceReading {
                threshold: None, ..
            }) => true,
            Some(ResourceReading {
                value: Some(value),
                threshold: Some(threshold),
                ..
            }) if value <= threshold => {
                let ticks = self.clear_ticks.entry(key.clone()).or_default();
                *ticks = ticks.saturating_add(1);
                *ticks >= RESOURCE_CLEAR_TICKS
            }
            Some(ResourceReading { value: Some(_), .. }) => {
                self.clear_ticks.remove(&key);
                false
            }
            // Not reported on this beat, or not a metric this build knows.
            // It may have been over its threshold meanwhile.
            Some(ResourceReading { value: None, .. }) | None => {
                self.clear_ticks.remove(&key);
                false
            }
        };
        if closes {
            self.clear_ticks.remove(&key);
        }
        closes
    }
}

/// Raise an alarm for each metric of `nodes` over its threshold that has none
/// open, and close the open ones whose metric is back under it.
async fn evaluate_node_resources(
    alarm_service: &std::sync::Arc<AlarmService>,
    watch: &mut NodeResourceWatch,
    nodes: &[ResourceNode<'_>],
    standing: impl Fn(i32) -> NodeStanding,
    thresholds: ResourceThresholds,
) {
    let open = match alarm_service
        .open_system_alarms(AlarmType::NodeResourcePressure)
        .await
    {
        Ok(open) => open,
        Err(e) => {
            tracing::error!("Node resource check: failed to read open alarms: {}", e);
            return;
        }
    };
    // A count belongs to an open alarm: one closed elsewhere (by hand) takes
    // its count with it, so the next breach starts from nothing.
    let alarmed: HashSet<(i32, String)> = open.iter().filter_map(resource_alarm_scope).collect();
    watch.clear_ticks.retain(|scope, _| alarmed.contains(scope));
    let mut open_scopes: HashSet<(i32, String)> = HashSet::new();
    let mut verdicts: HashMap<(i32, String), bool> = HashMap::new();
    let mut closing = Vec::new();
    for alarm in open {
        let Some((node_id, metric)) = resource_alarm_scope(&alarm) else {
            continue;
        };
        let scope = (node_id, metric);
        let closes = match nodes.iter().find(|node| node.id == node_id) {
            // Builds before this one raised several alarms for one breach:
            // they share one verdict.
            Some(node) => *verdicts
                .entry(scope.clone())
                .or_insert_with(|| watch.closes(node, &scope.1, thresholds)),
            None => match standing(node_id) {
                NodeStanding::Removed => true,
                NodeStanding::Inactive => {
                    watch.clear_ticks.remove(&scope);
                    thresholds.turned_off(&scope.1)
                }
                NodeStanding::Elsewhere => false,
            },
        };
        if closes {
            closing.push(alarm);
        } else {
            open_scopes.insert(scope);
        }
    }
    if !closing.is_empty() {
        let count = closing.len();
        match alarm_service
            .resolve_open_alarms(closing, AlarmType::NodeResourcePressure)
            .await
        {
            Ok(_) => tracing::info!(
                count,
                "Node resource usage is back to normal; alarms closed"
            ),
            Err(e) => tracing::error!("Failed to close node resource alarms: {}", e),
        }
    }

    for node in nodes {
        for (metric, value, threshold) in resource_breaches(node.capacity, thresholds) {
            if open_scopes.contains(&(node.id, metric.to_string())) {
                continue;
            }
            send_node_resource_alert(alarm_service, node.name, node.id, metric, value, threshold)
                .await;
        }
    }
}

/// Check active nodes' resource usage (CPU / memory / disk from the heartbeat
/// `capacity`) against operator-configurable thresholds, alerting on breaches
/// (ADR-020 / monitoring) and closing the alerts that are over, those of
/// removed nodes included. Runs in the 60s health loop after the offline
/// check. Best-effort: query/delivery failures are logged, never fatal.
pub async fn check_node_resources(
    db: &DatabaseConnection,
    config_service: &temps_config::ConfigService,
    alarm_service: &std::sync::Arc<AlarmService>,
    watch: &mut NodeResourceWatch,
) {
    let thresholds = match config_service.get_settings().await {
        Ok(s) => ResourceThresholds::of(&s.multi_node),
        Err(e) => {
            tracing::error!("Node resource check: failed to read settings: {}", e);
            return;
        }
    };

    let nodes = match nodes::Entity::find().all(db).await {
        Ok(n) => n,
        Err(e) => {
            tracing::error!("Node resource check: failed to query nodes: {}", e);
            return;
        }
    };
    let known: HashSet<i32> = nodes.iter().map(|node| node.id).collect();
    // An offline node's last numbers are old: they neither raise nor close.
    let active: Vec<ResourceNode<'_>> = nodes
        .iter()
        .filter(|node| node.status == "active")
        .map(|node| ResourceNode {
            id: node.id,
            name: &node.name,
            capacity: &node.capacity,
        })
        .collect();
    evaluate_node_resources(
        alarm_service,
        watch,
        &active,
        |node_id| {
            if node_id == CONTROL_PLANE_NODE_ID {
                NodeStanding::Elsewhere
            } else if known.contains(&node_id) {
                NodeStanding::Inactive
            } else {
                NodeStanding::Removed
            }
        },
        thresholds,
    )
    .await;
}

/// One metric of a node: what it reports, and when that alerts.
struct ResourceReading {
    metric: &'static str,
    value: Option<f64>,
    threshold: Option<f64>,
}

/// A node's metrics from its heartbeat `capacity`. A missing field or a zero
/// total has no value.
fn resource_readings(
    capacity: &serde_json::Value,
    thresholds: ResourceThresholds,
) -> [ResourceReading; 3] {
    let pct = |used_key: &str, total_key: &str| -> Option<f64> {
        let used = capacity.get(used_key).and_then(|v| v.as_f64())?;
        let total = capacity.get(total_key).and_then(|v| v.as_f64())?;
        (total > 0.0).then(|| used / total * 100.0)
    };
    [
        ResourceReading {
            metric: "CPU",
            value: capacity.get("cpu_percent").and_then(|v| v.as_f64()),
            threshold: thresholds.cpu,
        },
        ResourceReading {
            metric: "memory",
            value: pct("memory_used_bytes", "memory_total_bytes"),
            threshold: thresholds.memory,
        },
        ResourceReading {
            metric: "disk",
            value: pct("disk_used_bytes", "disk_total_bytes"),
            threshold: thresholds.disk,
        },
    ]
}

/// Pure threshold evaluation for a node's heartbeat `capacity` JSON. Returns
/// `(metric, value_percent, threshold)` for each breach (value strictly above
/// threshold). `None` thresholds and missing/zero capacity fields are skipped.
/// Extracted from `check_node_resources` so the breach logic is unit-testable
/// without a DB / config / notification service.
fn resource_breaches(
    capacity: &serde_json::Value,
    thresholds: ResourceThresholds,
) -> Vec<(&'static str, f64, f64)> {
    resource_readings(capacity, thresholds)
        .into_iter()
        .filter_map(|reading| {
            let (value, threshold) = reading.value.zip(reading.threshold)?;
            (value > threshold).then_some((reading.metric, value, threshold))
        })
        .collect()
}

// ── Control-plane self-metrics ──────────────────────────────────────────────
// The control plane runs `temps serve`, not `temps agent`, so it never
// heartbeats its own resource usage — the synthetic control-plane node (id 0)
// would otherwise always show empty metrics and never trigger resource alerts.
// The 60s health loop samples the CP host into this in-process cache (the CP's
// host metrics are a true process singleton), which the node-list handler reads
// and `check_control_plane_resources` evaluates for alerts.

/// Synthetic node id for the control plane (mirrors handlers::nodes).
const CONTROL_PLANE_NODE_ID: i32 = 0;

/// Evaluate the control plane's own cached metrics against the resource-alert
/// thresholds and notify on breach — same thresholds/logic as worker nodes. The
/// CP isn't a `nodes` row, so `check_node_resources` skips it; this closes that
/// gap. No-op until the first `refresh_control_plane_metrics()`.
pub async fn check_control_plane_resources(
    config_service: &temps_config::ConfigService,
    alarm_service: &std::sync::Arc<AlarmService>,
    watch: &mut NodeResourceWatch,
) {
    let Some((capacity, _)) = latest_control_plane_metrics() else {
        return;
    };
    let settings = match config_service.get_settings().await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(
                "Control-plane resource check: failed to read settings: {}",
                e
            );
            return;
        }
    };
    evaluate_node_resources(
        alarm_service,
        watch,
        &[ResourceNode {
            id: CONTROL_PLANE_NODE_ID,
            name: "control-plane",
            capacity: &capacity,
        }],
        |_| NodeStanding::Elsewhere,
        ResourceThresholds::of(&settings.multi_node),
    )
    .await;
}

/// Check all draining nodes for drain completion and transition them
/// to "drained" status when all containers have been migrated.
///
/// This is designed to be called after `check_node_health` in the same
/// periodic job (every 60 seconds). Returns the node IDs that completed.
pub async fn check_drain_completion(node_service: &NodeService) -> Vec<i32> {
    match node_service.check_all_drains().await {
        Ok(completed) => completed,
        Err(e) => {
            tracing::error!("Failed to check drain completion: {}", e);
            vec![]
        }
    }
}

/// What happens to an offline node's workloads next, for the offline alert.
/// Severity, title and message of a node-offline alarm. A Mac worker (ADR
/// 090) goes offline whenever the Mac sleeps or leaves the network and comes
/// back on its own, so its alarm is a warning that says so rather than a
/// critical "something broke".
fn offline_alarm_text(
    name: &str,
    node_id: i32,
    mac_worker: bool,
    failover_after_secs: Option<u64>,
) -> (AlarmSeverity, String, String) {
    if mac_worker {
        return (
            AlarmSeverity::Warning,
            format!("Mac worker '{name}' is asleep or offline"),
            format!(
                "Mac worker '{name}' (id {node_id}) stopped sending heartbeats for over {}s: \
                 the Mac is probably asleep, shut down or off the network. It reconnects on its \
                 own when the Mac wakes. {}",
                HEARTBEAT_STALE_THRESHOLD_SECS,
                offline_next_step(failover_after_secs)
            ),
        );
    }
    (
        AlarmSeverity::Critical,
        format!("Worker node '{name}' is offline"),
        format!(
            "Node '{name}' (id {node_id}) stopped sending heartbeats for over {}s and was marked \
             offline. {}",
            HEARTBEAT_STALE_THRESHOLD_SECS,
            offline_next_step(failover_after_secs)
        ),
    )
}

fn offline_next_step(failover_after_secs: Option<u64>) -> String {
    match failover_after_secs {
        Some(secs) => format!(
            "Its workloads stay where they are for now; if no heartbeat arrives within {}s of \
             the last one, they will be failed over to healthy nodes.",
            effective_failover_after_secs(secs)
        ),
        None => "Automatic failover is disabled (settings.multi_node.node_failover_after_secs), \
                 so its workloads will not be moved."
            .to_string(),
    }
}

/// The failover grace period can never be shorter than the offline threshold:
/// a node has to be offline before it can be failed over.
fn effective_failover_after_secs(configured: u64) -> i64 {
    i64::try_from(configured)
        .unwrap_or(i64::MAX)
        .max(HEARTBEAT_STALE_THRESHOLD_SECS)
}

/// Fail over offline nodes that have outlasted the grace period.
///
/// Runs every health tick, independent of the active->offline transition: a
/// node marked offline several ticks ago becomes due here once its last
/// heartbeat is older than `failover_after_secs`.
///
/// `failover_at` is stamped only AFTER every affected deployment was handled,
/// so it means "failover is durably queued", not "failover was attempted". If
/// the affected-deployments query, a retire, or a redeploy fails — or the
/// process dies mid-pass — the node stays unstamped and the next tick retries
/// the whole pass. That is at-least-once, which is safe because the pass is
/// idempotent (see [`failover_node`]); stamping first would instead strand the
/// workloads for the rest of the outage, since only a heartbeat clears the stamp.
///
/// The node's managed services are marked lost too (standalone services
/// `unavailable`, cluster members `unreachable`), with an alarm naming each;
/// see [`lost_node_services`]. `external_services` is `None` only where no
/// service manager is registered.
///
/// Returns the node IDs whose failover completed this tick.
pub async fn failover_due_nodes(
    failover_after_secs: u64,
    watching_since: chrono::DateTime<chrono::Utc>,
    node_service: &NodeService,
    deployment_service: &DeploymentService,
    external_services: Option<&temps_providers::ExternalServiceManager>,
    alarm_service: Option<&std::sync::Arc<AlarmService>>,
) -> Vec<i32> {
    let after_secs = effective_failover_after_secs(failover_after_secs);
    let due = match node_service
        .list_due_for_failover(after_secs, watching_since)
        .await
    {
        Ok(nodes) => nodes,
        Err(e) => {
            tracing::error!("Failed to query offline nodes due for failover: {}", e);
            return vec![];
        }
    };

    let mut failed_over = Vec::new();
    // One recovery redeploy per environment per tick, even when two due nodes
    // both hosted replicas of it.
    let mut redeployed_environments = HashSet::new();
    for node in &due {
        tracing::warn!(
            node_id = node.id,
            node_name = %node.name,
            last_heartbeat = ?node.last_heartbeat,
            failover_after_secs = after_secs,
            "Node stayed offline past the failover grace period, failing over its workloads"
        );

        let targets = LiveFailoverTargets {
            node_service,
            deployment_service,
        };
        let mut pass = failover_node(
            node.id,
            &targets,
            &mut redeployed_environments,
            chrono::Utc::now(),
        )
        .await;
        settle_failover_pass(
            node,
            &mut pass,
            &targets,
            &mut redeployed_environments,
            external_services,
            alarm_service,
        )
        .await;

        if record_failover_outcome(node, &pass, after_secs, node_service, alarm_service).await {
            failed_over.push(node.id);
        }
    }

    failed_over
}

/// What a node's failover pass does after its deployments were handled:
/// mark the node's managed services lost (with their alarms), raise the
/// alarms of recoveries it could not queue, then retire the replicas that
/// waited for those alarms. Any failing leaves the pass incomplete, so the
/// node stays unstamped and the next tick retries.
async fn settle_failover_pass(
    node: &nodes::Model,
    pass: &mut FailoverPass,
    targets: &dyn FailoverTargets,
    redeployed_environments: &mut HashSet<(i32, i32)>,
    external_services: Option<&temps_providers::ExternalServiceManager>,
    alarm_service: Option<&std::sync::Arc<AlarmService>>,
) {
    if let Some(services) = external_services {
        if !lost_node_services::mark_lost_node_services(
            node.id,
            &node.name,
            node.last_heartbeat,
            services,
            alarm_service,
        )
        .await
        {
            pass.complete = false;
        }
    }
    let raised = raise_blocked_recovery_alarms(node, &pass.blocked, alarm_service).await
        & raise_under_replicated_alarms(node, &pass.under_replicated, alarm_service).await;
    retire_after_blocked_alarms(node.id, pass, raised, targets, redeployed_environments).await;
}

/// Retire the replicas of the blocked environments that waited for their
/// alarm ([`FailoverPass::retire_after_alarm`]) once `raised`. When the
/// alarms could not be raised, those replicas stay in routing and the
/// environments are released for this tick: the pass is incomplete, so the
/// next one (or another node's pass now) finds and reports them again,
/// instead of finding nothing left to alarm on.
async fn retire_after_blocked_alarms(
    node_id: i32,
    pass: &mut FailoverPass,
    raised: bool,
    targets: &dyn FailoverTargets,
    redeployed_environments: &mut HashSet<(i32, i32)>,
) {
    if !raised {
        pass.complete = false;
        for blocked in &pass.blocked {
            redeployed_environments.remove(&(
                blocked.placement.project_id,
                blocked.placement.environment_id,
            ));
        }
        for short in &pass.under_replicated {
            redeployed_environments.remove(&(short.project_id, short.environment_id));
        }
        if !pass.retire_after_alarm.is_empty() {
            tracing::warn!(
                node_id,
                deployments = ?pass.retire_after_alarm,
                "Failover: keeping the replicas of blocked environments in routing until their \
                 alarm is raised"
            );
        }
        return;
    }
    for deployment_id in std::mem::take(&mut pass.retire_after_alarm) {
        match targets
            .retire_containers(node_id, deployment_id, RetireReason::FailoverReplica)
            .await
        {
            Ok(count) => tracing::info!(
                node_id,
                deployment_id,
                retired = count,
                "Failover: retired the replicas of a blocked environment after raising its alarm"
            ),
            Err(e) => {
                pass.complete = false;
                tracing::error!(
                    node_id,
                    deployment_id,
                    "Failover: failed to retire the replicas of a blocked environment: {}",
                    e
                );
            }
        }
    }
}

/// Raise one alarm per environment failover could not redeploy. Returns
/// `false` when one could not be raised, so the pass is retried and the
/// operator still hears about it (the alarm cooldown absorbs the repeats).
async fn raise_blocked_recovery_alarms(
    node: &nodes::Model,
    blocked: &[BlockedRecovery],
    alarm_service: Option<&std::sync::Arc<AlarmService>>,
) -> bool {
    let Some(alarm_service) = alarm_service else {
        for recovery in blocked {
            tracing::error!(
                node_id = node.id,
                project_id = recovery.placement.project_id,
                environment_id = recovery.placement.environment_id,
                "Failover: {} can't fail over (pinned to nodes that cannot run it) and no alarm \
                 service is available to tell the operator",
                recovery.placement.label()
            );
        }
        return true;
    };
    let mut raised = true;
    for recovery in blocked {
        if let Err(e) = alarm_service
            .fire_alarm(blocked_recovery_alarm(recovery, node.id, &node.name))
            .await
        {
            raised = false;
            tracing::error!(
                node_id = node.id,
                project_id = recovery.placement.project_id,
                environment_id = recovery.placement.environment_id,
                "Failover: failed to raise the alarm that {} can't fail over: {}",
                recovery.placement.label(),
                e
            );
        }
    }
    raised
}

/// Raise one alarm per environment failover left below its replica count.
/// Returns `false` when one could not be raised, so the pass is retried
/// before its replicas are retired.
async fn raise_under_replicated_alarms(
    node: &nodes::Model,
    under_replicated: &[UnderReplicated],
    alarm_service: Option<&std::sync::Arc<AlarmService>>,
) -> bool {
    let Some(alarm_service) = alarm_service else {
        for short in under_replicated {
            tracing::error!(
                node_id = node.id,
                project_id = short.project_id,
                environment_id = short.environment_id,
                "Failover: {} stays below its replica count and no alarm service is available \
                 to tell the operator",
                short.label()
            );
        }
        return true;
    };
    let mut raised = true;
    for short in under_replicated {
        if let Err(e) = alarm_service
            .fire_alarm(under_replicated_alarm(short, node.id, &node.name))
            .await
        {
            raised = false;
            tracing::error!(
                node_id = node.id,
                project_id = short.project_id,
                environment_id = short.environment_id,
                "Failover: failed to raise the alarm that {} is below its replica count: {}",
                short.label(),
                e
            );
        }
    }
    raised
}

/// Apply the result of one node's failover pass: stamp `failover_at` only when
/// the pass was complete, and alert either way. Returns whether the node is now
/// recorded as failed over.
async fn record_failover_outcome(
    node: &nodes::Model,
    pass: &FailoverPass,
    after_secs: i64,
    node_service: &NodeService,
    alarm_service: Option<&std::sync::Arc<AlarmService>>,
) -> bool {
    if !pass.complete {
        tracing::error!(
            node_id = node.id,
            node_name = %node.name,
            "Failover for node did not complete; leaving it unstamped so the next health tick retries"
        );
        if let Some(alarm_service) = alarm_service {
            notify_node_failover(node.id, &node.name, after_secs, pass, alarm_service).await;
        }
        return false;
    }

    match node_service.mark_failed_over(node).await {
        Ok(true) => {}
        Ok(false) => {
            // A heartbeat landed while the pass was running: the node is back,
            // so this outage is over and must not be recorded as failed over —
            // a stale stamp would suppress failover for the node's next outage.
            // The recovery redeploys already queued still run; they are valid
            // placements, just no longer urgent.
            tracing::info!(
                node_id = node.id,
                node_name = %node.name,
                "Failover: node recovered during the failover pass, not recording it as failed over"
            );
            return false;
        }
        Err(e) => {
            // Work is queued but unrecorded: the next tick repeats the pass,
            // which the idempotent path absorbs.
            tracing::error!(
                node_id = node.id,
                node_name = %node.name,
                "Failover: workloads handled but failover could not be recorded, will repeat next tick: {}",
                e
            );
            return false;
        }
    }

    if let Some(alarm_service) = alarm_service {
        notify_node_failover(node.id, &node.name, after_secs, pass, alarm_service).await;
    }
    true
}

/// Alert operators about an offline node's failover. A complete pass fires
/// once per outage (guarded by `nodes.failover_at`); an incomplete one fires
/// on every failed tick, which the alarm cooldown collapses, so a failover that
/// keeps failing stays visible instead of living only in the logs. The message
/// names which environments were redeployed and which could not be.
/// Best-effort.
async fn notify_node_failover(
    node_id: i32,
    node_name: &str,
    failover_after_secs: i64,
    pass: &FailoverPass,
    alarm_service: &std::sync::Arc<AlarmService>,
) {
    let (title, message) = failover_alarm_text(
        node_id,
        node_name,
        failover_after_secs,
        pass.complete,
        &pass.summary,
    );
    let request = FireAlarmRequest {
        project_id: None,
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: None,
        alarm_type: AlarmType::NodeFailover,
        severity: AlarmSeverity::Critical,
        title,
        message,
        metadata: Some(serde_json::json!({
            "node_id": node_id,
            "node_name": node_name,
            "complete": pass.complete,
            "redeployed": pass.summary.redeployed.len(),
            "replicas_restored": pass.summary.restored.len(),
            "not_redeployable": pass.summary.blocked.len(),
        })),
    };

    if let Err(e) = alarm_service.fire_alarm(request).await {
        tracing::error!(node_id, node_name = %node_name, "Failed to fire node-failover alarm: {}", e);
    }
}

/// What one node's failover pass did.
#[derive(Debug, Default)]
struct FailoverPass {
    /// Every affected deployment was retired, redeployed or found unable to
    /// move; `false` leaves the node unstamped so the next tick retries.
    complete: bool,
    /// Environments whose placement allows no node that can run them now:
    /// not redeployed, alarmed on instead.
    blocked: Vec<BlockedRecovery>,
    /// Environments left serving below their replica count, each alarmed on
    /// before its replicas here are retired.
    under_replicated: Vec<UnderReplicated>,
    /// Deployments of [`Self::blocked`] environments still serving from
    /// other nodes, whose replicas here are retired only once the alarm is
    /// raised: until then they keep the deployment visible to the next
    /// pass, which reports it again.
    retire_after_alarm: Vec<i32>,
    summary: FailoverSummary,
}

/// What a failover pass reads and changes, so the pass can be tested without
/// a database.
#[async_trait::async_trait]
trait FailoverTargets: Send + Sync {
    async fn affected_deployments(
        &self,
        node_id: i32,
    ) -> Result<Vec<AffectedDeployment>, NodeError>;
    async fn retire_containers(
        &self,
        node_id: i32,
        deployment_id: i32,
        reason: RetireReason,
    ) -> Result<usize, NodeError>;
    async fn redeploy(
        &self,
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<(), DeploymentError>;
    async fn recovery_placements(
        &self,
        environment_ids: &[i32],
    ) -> Result<Vec<RecoveryPlacement>, DeploymentError>;
    async fn nodes(&self) -> Result<Vec<nodes::Model>, NodeError>;
    /// The node of each live replica of `deployment_id` (`None` on the
    /// control plane), one entry per replica.
    async fn replica_nodes(&self, deployment_id: i32) -> Result<Vec<Option<i32>>, NodeError>;
    /// Re-create on healthy nodes the replicas of a deployment that still
    /// serves from other nodes: from its recorded image, or by rebuilding
    /// it when it has none. [`CapacityRestore::Impossible`], queuing
    /// nothing, when there is nothing to rebuild it from.
    async fn restore_capacity(
        &self,
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<CapacityRestore, DeploymentError>;
}

struct LiveFailoverTargets<'a> {
    node_service: &'a NodeService,
    deployment_service: &'a DeploymentService,
}

#[async_trait::async_trait]
impl FailoverTargets for LiveFailoverTargets<'_> {
    async fn affected_deployments(
        &self,
        node_id: i32,
    ) -> Result<Vec<AffectedDeployment>, NodeError> {
        self.node_service.affected_deployments(node_id).await
    }

    async fn retire_containers(
        &self,
        node_id: i32,
        deployment_id: i32,
        reason: RetireReason,
    ) -> Result<usize, NodeError> {
        self.node_service
            .retire_containers_on_node(
                node_id,
                deployment_id,
                // The node is offline: nothing confirmed the containers are
                // gone, so cleanup must still remove them if it comes back.
                &HashSet::new(),
                reason,
            )
            .await
    }

    async fn redeploy(
        &self,
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<(), DeploymentError> {
        self.deployment_service
            .redeploy_environment_for_failover(project_id, environment_id, deployment_id)
            .await
    }

    async fn recovery_placements(
        &self,
        environment_ids: &[i32],
    ) -> Result<Vec<RecoveryPlacement>, DeploymentError> {
        self.deployment_service
            .recovery_placements(environment_ids)
            .await
    }

    async fn nodes(&self) -> Result<Vec<nodes::Model>, NodeError> {
        self.node_service.list_all().await
    }

    async fn replica_nodes(&self, deployment_id: i32) -> Result<Vec<Option<i32>>, NodeError> {
        self.node_service.replica_nodes(deployment_id).await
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
}

/// Placement of every environment in `affected` that would get a recovery
/// redeploy, keyed by environment ID, with the node table to judge it
/// against. `None` when either could not be read: failover then queues the
/// redeploys as it always did, rather than not recovering anything.
async fn recovery_context(
    node_id: i32,
    affected: &[AffectedDeployment],
    targets: &dyn FailoverTargets,
) -> Option<(HashMap<i32, RecoveryPlacement>, Vec<nodes::Model>)> {
    let environment_ids: Vec<i32> = affected
        .iter()
        // Every current deployment: one still serving from other nodes is
        // re-created too, and its other replicas can be on nodes as dead.
        .filter(|dep| dep.is_current)
        .map(|dep| dep.environment_id)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if environment_ids.is_empty() {
        return Some((HashMap::new(), Vec::new()));
    }
    let mut placements = HashMap::with_capacity(environment_ids.len());
    for batch in environment_ids.chunks(MAX_REDEPLOY_PLAN_BATCH) {
        match targets.recovery_placements(batch).await {
            Ok(found) => placements.extend(
                found
                    .into_iter()
                    .map(|placement| (placement.environment_id, placement)),
            ),
            Err(e) => {
                tracing::warn!(
                    node_id,
                    environment_ids = ?batch,
                    "Failover: could not read the placement of the environments to recover; \
                     queuing their recovery redeploys without checking their node pins: {}",
                    e
                );
                return None;
            }
        }
    }
    if !placements
        .values()
        .any(|placement| placement.target_nodes.is_some())
    {
        return Some((placements, Vec::new()));
    }
    match targets.nodes().await {
        Ok(nodes) => Some((placements, nodes)),
        Err(e) => {
            tracing::warn!(
                node_id,
                "Failover: could not read the nodes to check the environments' node pins; \
                 queuing their recovery redeploys without checking: {}",
                e
            );
            None
        }
    }
}

/// Re-create on healthy nodes the replicas a failover is about to retire
/// from a deployment that keeps serving from other nodes, so the
/// environment is back at its replica count while the node stays down. A
/// recovery redeploy fenced like every failover recovery, at most one per
/// environment per pass: from the deployment's recorded image, or a rebuild
/// of its source when it has none. Only a deployment with nothing to
/// rebuild from keeps serving from the replicas it has, with the gap logged.
/// When the node comes back, its retired replicas belong to a replaced
/// deployment and are settled, not put back (see
/// [`restore_recovered_replicas`]).
///
/// Returns whether the replicas may be retired now. Not when the redeploy
/// could not be queued: a later pass finds the deployment only through its
/// replicas still in routing, so they stay until it is queued.
async fn restore_lost_capacity(
    node_id: i32,
    dep: &AffectedDeployment,
    targets: &dyn FailoverTargets,
    redeployed_environments: &mut HashSet<(i32, i32)>,
    pass: &mut FailoverPass,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if !redeployed_environments.insert((dep.project_id, dep.environment_id)) {
        return true;
    }
    match targets
        .restore_capacity(dep.project_id, dep.environment_id, dep.deployment_id)
        .await
    {
        Ok(restore @ (CapacityRestore::FromImage | CapacityRestore::Rebuilt)) => {
            let from = if restore == CapacityRestore::FromImage {
                "the deployment's image"
            } else {
                "a rebuild of the deployment's source"
            };
            tracing::info!(
                node_id,
                project_id = dep.project_id,
                environment_id = dep.environment_id,
                deployment_id = dep.deployment_id,
                lost = dep.containers_on_node,
                "Failover: queued a recovery redeploy from {} to re-create its {} lost \
                 replica(s) on healthy nodes",
                from,
                dep.containers_on_node
            );
            pass.summary.restored.push(format!(
                "project {}/environment {}",
                dep.project_id, dep.environment_id
            ));
            true
        }
        Ok(CapacityRestore::Impossible { reason }) => {
            let serving = replica_serving(node_id, dep.deployment_id, targets, now).await;
            tracing::warn!(
                node_id,
                project_id = dep.project_id,
                environment_id = dep.environment_id,
                deployment_id = dep.deployment_id,
                lost = dep.containers_on_node,
                serving = ?serving,
                "Failover: the {} lost replica(s) of deployment {} cannot be re-created \
             automatically: {}. Deploy it again to restore the replica count",
                dep.containers_on_node,
                dep.deployment_id,
                reason
            );
            let short = UnderReplicated {
                project_id: dep.project_id,
                environment_id: dep.environment_id,
                deployment_id: dep.deployment_id,
                lost: dep.containers_on_node,
                reason,
                serving,
            };
            pass.summary.under_replicated.push(short.label());
            pass.under_replicated.push(short);
            // Retired once its alarm is raised, like a blocked environment's:
            // until then a later pass still finds the deployment to report.
            pass.retire_after_alarm.push(dep.deployment_id);
            false
        }
        Err(e) => {
            pass.complete = false;
            redeployed_environments.remove(&(dep.project_id, dep.environment_id));
            tracing::error!(
                node_id,
                project_id = dep.project_id,
                environment_id = dep.environment_id,
                deployment_id = dep.deployment_id,
                "Failover: failed to queue the re-creation of lost replicas on healthy nodes; \
                 their replicas on the node stay in routing and both are retried next health \
                 check: {}",
                e
            );
            false
        }
    }
}

/// Whether `deployment_id` still serves from its replicas off the failed
/// node `node_id`. A replica's row stays in routing until its own node
/// fails over, so each is counted only when its node is online: not
/// offline, with a heartbeat newer than [`HEARTBEAT_STALE_THRESHOLD_SECS`].
/// A replica on the control plane counts as serving, since this runs there.
async fn replica_serving(
    node_id: i32,
    deployment_id: i32,
    targets: &dyn FailoverTargets,
    now: chrono::DateTime<chrono::Utc>,
) -> ReplicaServing {
    let replica_nodes = match targets.replica_nodes(deployment_id).await {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(
                node_id,
                deployment_id,
                "Failover: could not read where the other replicas of deployment {} run, so \
                 whether it still serves is unknown: {}",
                deployment_id,
                e
            );
            return ReplicaServing::Unchecked;
        }
    };
    let others: Vec<Option<i32>> = replica_nodes
        .into_iter()
        .filter(|replica_node| *replica_node != Some(node_id))
        .collect();
    let nodes = if others.iter().any(Option::is_some) {
        match targets.nodes().await {
            Ok(nodes) => nodes,
            Err(e) => {
                tracing::warn!(
                    node_id,
                    deployment_id,
                    "Failover: could not read the nodes running the other replicas of \
                     deployment {}, so whether it still serves is unknown: {}",
                    deployment_id,
                    e
                );
                return ReplicaServing::Unchecked;
            }
        }
    } else {
        Vec::new()
    };
    let cutoff = now - chrono::Duration::seconds(HEARTBEAT_STALE_THRESHOLD_SECS);
    let replicas = others
        .iter()
        .filter(|replica_node| match replica_node {
            None => true,
            Some(id) => nodes.iter().any(|node| {
                node.id == *id
                    && node.status != "offline"
                    && node.last_heartbeat.is_some_and(|beat| beat >= cutoff)
            }),
        })
        .count();
    if replicas == 0 {
        ReplicaServing::NotServing
    } else {
        ReplicaServing::Serving { replicas }
    }
}

/// Fail over one offline node (see [`failover_due_nodes`] for when).
///
/// The pass is complete only when every affected deployment was handled: its
/// containers retired, its recovery redeploy queued, or found unable to move.
/// An incomplete pass leaves the node unstamped so the next health tick
/// retries. Retrying is safe: retiring is idempotent, and the job processor
/// drops a recovery redeploy whose environment already has an in-flight or
/// ready deployment of the same commit/image
/// (`DeploymentCreationOutcome::Duplicate`).
///
/// For each affected deployment:
/// - If other nodes still have healthy replicas, just retire the containers
///   on the offline node (proxy stops routing to them on next refresh).
/// - If ALL replicas were on the offline node, trigger a full redeploy so
///   the workload is rescheduled to a healthy node, unless the environment
///   is pinned to nodes none of which can run it now: that redeploy could
///   only fail, so it is reported in [`FailoverPass::blocked`] instead.
async fn failover_node(
    node_id: i32,
    targets: &dyn FailoverTargets,
    redeployed_environments: &mut HashSet<(i32, i32)>,
    now: chrono::DateTime<chrono::Utc>,
) -> FailoverPass {
    let mut pass = FailoverPass {
        complete: true,
        ..FailoverPass::default()
    };
    let affected = match targets.affected_deployments(node_id).await {
        Ok(deps) => deps,
        Err(e) => {
            tracing::error!(
                node_id,
                "Failed to query affected deployments for failover: {}",
                e
            );
            pass.complete = false;
            return pass;
        }
    };

    if affected.is_empty() {
        tracing::debug!(node_id, "No affected deployments for offline node");
        return pass;
    }

    tracing::warn!(
        node_id,
        affected_count = affected.len(),
        "Failover: processing {} deployment(s) on offline node",
        affected.len()
    );

    let context = recovery_context(node_id, &affected, targets).await;
    let label = |project_id: i32, environment_id: i32| {
        context
            .as_ref()
            .and_then(|(placements, _)| placements.get(&environment_id))
            .map(RecoveryPlacement::label)
            .unwrap_or_else(|| format!("project {project_id}/environment {environment_id}"))
    };

    for dep in &affected {
        if !dep.is_current {
            match targets
                .retire_containers(node_id, dep.deployment_id, RetireReason::FailoverHistorical)
                .await
            {
                Ok(count) => {
                    tracing::info!(
                        node_id,
                        project_id = dep.project_id,
                        environment_id = dep.environment_id,
                        deployment_id = dep.deployment_id,
                        retired = count,
                        "Failover: retired historical deployment containers without redeploying"
                    );
                }
                Err(e) => {
                    pass.complete = false;
                    tracing::error!(
                        node_id,
                        project_id = dep.project_id,
                        environment_id = dep.environment_id,
                        deployment_id = dep.deployment_id,
                        "Failover: failed to retire historical deployment containers: {}",
                        e
                    );
                }
            }
            continue;
        }

        if dep.needs_redeploy() {
            if !redeployed_environments.insert((dep.project_id, dep.environment_id)) {
                tracing::info!(
                    node_id,
                    project_id = dep.project_id,
                    environment_id = dep.environment_id,
                    deployment_id = dep.deployment_id,
                    "Failover: recovery of environment already handled in this health-check pass"
                );
                continue;
            }

            if let Some(blocked) = blocked_recovery(context.as_ref(), dep, now) {
                tracing::warn!(
                    node_id,
                    project_id = dep.project_id,
                    environment_id = dep.environment_id,
                    deployment_id = dep.deployment_id,
                    pinned_nodes = ?blocked.pinned,
                    "Failover: not redeploying {}: it is pinned to nodes none of which can run it",
                    blocked.placement.label()
                );
                pass.summary.blocked.push(blocked.placement.label());
                pass.blocked.push(blocked);
                continue;
            }

            // All replicas were on this node — must redeploy
            match targets
                .redeploy(dep.project_id, dep.environment_id, dep.deployment_id)
                .await
            {
                Ok(()) => {
                    tracing::info!(
                        node_id,
                        project_id = dep.project_id,
                        environment_id = dep.environment_id,
                        deployment_id = dep.deployment_id,
                        "Failover: queued serialized recovery redeploy (no healthy replicas elsewhere)"
                    );
                    pass.summary
                        .redeployed
                        .push(label(dep.project_id, dep.environment_id));
                }
                Err(e) => {
                    pass.complete = false;
                    redeployed_environments.remove(&(dep.project_id, dep.environment_id));
                    tracing::error!(
                        node_id,
                        project_id = dep.project_id,
                        environment_id = dep.environment_id,
                        deployment_id = dep.deployment_id,
                        "Failover: failed to trigger redeploy: {}",
                        e
                    );
                }
            }
        } else {
            // Other nodes have healthy replicas — take these out of
            // routing. They are recorded as failed over, so the replica
            // count is restored once the node sends heartbeats again
            // (see `restore_recovered_replicas`). Their re-creation on
            // healthy nodes is queued first: once retired, a later pass no
            // longer sees this deployment to retry it. Not when it is
            // pinned to nodes none of which can run it: that is reported,
            // once per environment, like a deployment with nothing left.
            if let Some(blocked) = blocked_recovery(context.as_ref(), dep, now) {
                if redeployed_environments.insert((dep.project_id, dep.environment_id)) {
                    tracing::warn!(
                        node_id,
                        project_id = dep.project_id,
                        environment_id = dep.environment_id,
                        deployment_id = dep.deployment_id,
                        pinned_nodes = ?blocked.pinned,
                        "Failover: not re-creating the lost replicas of {}: it is pinned to \
                         nodes none of which can run it",
                        blocked.placement.label()
                    );
                    pass.summary.blocked.push(blocked.placement.label());
                    pass.blocked.push(blocked);
                    pass.retire_after_alarm.push(dep.deployment_id);
                    continue;
                }
            } else if !restore_lost_capacity(
                node_id,
                dep,
                targets,
                redeployed_environments,
                &mut pass,
                now,
            )
            .await
            {
                continue;
            }
            match targets
                .retire_containers(node_id, dep.deployment_id, RetireReason::FailoverReplica)
                .await
            {
                Ok(count) => {
                    tracing::info!(
                        node_id,
                        deployment_id = dep.deployment_id,
                        retired = count,
                        remaining = dep.total_active_containers - dep.containers_on_node,
                        "Failover: retired containers, healthy replicas remain"
                    );
                }
                Err(e) => {
                    pass.complete = false;
                    tracing::error!(
                        node_id,
                        deployment_id = dep.deployment_id,
                        "Failover: failed to retire containers: {}",
                        e
                    );
                }
            }
        }
    }
    pass
}

/// The recovery of `dep` that cannot run: its environment is pinned to
/// nodes none of which can run it now. `None` when it can, or when the
/// placements could not be read.
fn blocked_recovery(
    context: Option<&(HashMap<i32, RecoveryPlacement>, Vec<nodes::Model>)>,
    dep: &AffectedDeployment,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<BlockedRecovery> {
    let (placements, nodes) = context?;
    let placement = placements.get(&dep.environment_id)?;
    let pinned = unavailable_pins(placement, nodes, now, HEARTBEAT_STALE_THRESHOLD_SECS)?;
    Some(BlockedRecovery {
        placement: placement.clone(),
        deployment_id: dep.deployment_id,
        pinned,
    })
}

/// `replicas` grouped by deployment, in first-seen order. The first row of
/// each group stands for the deployment.
fn group_by_deployment(
    replicas: &[FailedOverReplica],
) -> Vec<(&FailedOverReplica, Vec<&FailedOverReplica>)> {
    let mut groups: Vec<(&FailedOverReplica, Vec<&FailedOverReplica>)> = Vec::new();
    for replica in replicas {
        match groups
            .iter_mut()
            .find(|(first, _)| first.deployment_id == replica.deployment_id)
        {
            Some((_, group)) => group.push(replica),
            None => groups.push((replica, vec![replica])),
        }
    }
    groups
}

#[cfg(test)]
mod tests;
