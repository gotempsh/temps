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

use crate::services::node_service::{FailedOverReplica, NodeService, RetireReason};

mod lost_node_services;
use crate::DeploymentService;
pub use lost_node_services::restore_services_on_recovered_nodes;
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
/// it is queued again. Long enough for a build and rollout; a redeploy still
/// in flight when it passes is not duplicated (the job processor drops a
/// recovery of a deployment that already has one in flight).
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

        let mut complete = failover_node(
            node.id,
            node_service,
            deployment_service,
            &mut redeployed_environments,
        )
        .await;
        if let Some(services) = external_services {
            let marked = lost_node_services::mark_lost_node_services(
                node.id,
                &node.name,
                services,
                alarm_service,
            )
            .await;
            complete = complete && marked;
        }

        if record_failover_outcome(node, complete, after_secs, node_service, alarm_service).await {
            failed_over.push(node.id);
        }
    }

    failed_over
}

/// Apply the result of one node's failover pass: stamp `failover_at` only when
/// the pass was complete, and alert either way. Returns whether the node is now
/// recorded as failed over.
async fn record_failover_outcome(
    node: &nodes::Model,
    complete: bool,
    after_secs: i64,
    node_service: &NodeService,
    alarm_service: Option<&std::sync::Arc<AlarmService>>,
) -> bool {
    if !complete {
        tracing::error!(
            node_id = node.id,
            node_name = %node.name,
            "Failover for node did not complete; leaving it unstamped so the next health tick retries"
        );
        if let Some(alarm_service) = alarm_service {
            notify_node_failover(node.id, &node.name, after_secs, false, alarm_service).await;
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
        notify_node_failover(node.id, &node.name, after_secs, true, alarm_service).await;
    }
    true
}

/// Alert operators about an offline node's failover. `complete = true` fires
/// once per outage (guarded by `nodes.failover_at`); `complete = false` fires
/// on every failed tick, which the alarm cooldown collapses, so a failover that
/// keeps failing stays visible instead of living only in the logs. Best-effort.
async fn notify_node_failover(
    node_id: i32,
    node_name: &str,
    failover_after_secs: i64,
    complete: bool,
    alarm_service: &std::sync::Arc<AlarmService>,
) {
    let (title, outcome) = if complete {
        (
            format!("Failing over workloads from node '{}'", node_name),
            "Environments with no healthy replica on another node are being redeployed to \
             healthy nodes.",
        )
    } else {
        (
            format!("Failover from node '{}' is incomplete", node_name),
            "Some of its workloads could not be retired or redeployed; the control plane \
             retries every minute while the node stays offline. Check the control plane logs \
             for 'Failover:' errors naming the affected project and environment.",
        )
    };
    let request = FireAlarmRequest {
        project_id: None,
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: None,
        alarm_type: AlarmType::NodeFailover,
        severity: AlarmSeverity::Critical,
        title,
        message: format!(
            "Node '{}' (id {}) has sent no heartbeat for over {}s. {}",
            node_name, node_id, failover_after_secs, outcome
        ),
        metadata: Some(serde_json::json!({
            "node_id": node_id,
            "node_name": node_name,
            "complete": complete,
        })),
    };

    if let Err(e) = alarm_service.fire_alarm(request).await {
        tracing::error!(node_id, node_name = %node_name, "Failed to fire node-failover alarm: {}", e);
    }
}

/// Fail over one offline node (see [`failover_due_nodes`] for when).
///
/// Returns `true` only when every affected deployment was handled: its
/// containers retired, or its recovery redeploy queued. `false` means the
/// caller must leave the node unstamped so the next health tick retries.
/// Retrying is safe: retiring is idempotent, and the job processor drops a
/// recovery redeploy whose environment already has an in-flight or ready
/// deployment of the same commit/image (`DeploymentCreationOutcome::Duplicate`).
///
///
/// For each affected deployment:
/// - If other nodes still have healthy replicas, just retire the containers
///   on the offline node (proxy stops routing to them on next refresh).
/// - If ALL replicas were on the offline node, trigger a full redeploy so
///   the workload is rescheduled to a healthy node.
async fn failover_node(
    node_id: i32,
    node_service: &NodeService,
    deployment_service: &DeploymentService,
    redeployed_environments: &mut HashSet<(i32, i32)>,
) -> bool {
    let mut complete = true;
    {
        let affected = match node_service.affected_deployments(node_id).await {
            Ok(deps) => deps,
            Err(e) => {
                tracing::error!(
                    node_id,
                    "Failed to query affected deployments for failover: {}",
                    e
                );
                return false;
            }
        };

        if affected.is_empty() {
            tracing::debug!(node_id, "No affected deployments for offline node");
            return true;
        }

        tracing::warn!(
            node_id,
            affected_count = affected.len(),
            "Failover: processing {} deployment(s) on offline node",
            affected.len()
        );

        for dep in &affected {
            if !dep.is_current {
                match node_service
                    .retire_containers_on_node(
                        node_id,
                        dep.deployment_id,
                        // The node is offline: nothing confirmed the
                        // containers are gone, so cleanup must still
                        // remove them if it comes back.
                        &std::collections::HashSet::new(),
                        RetireReason::FailoverHistorical,
                    )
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
                        complete = false;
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
                        "Failover: recovery redeploy already queued for environment in this health-check pass"
                    );
                    continue;
                }

                // All replicas were on this node — must redeploy
                match deployment_service
                    .redeploy_environment_for_failover(
                        dep.project_id,
                        dep.environment_id,
                        dep.deployment_id,
                    )
                    .await
                {
                    Ok(_) => {
                        tracing::info!(
                            node_id,
                            project_id = dep.project_id,
                            environment_id = dep.environment_id,
                            deployment_id = dep.deployment_id,
                            "Failover: queued serialized recovery redeploy (no healthy replicas elsewhere)"
                        );
                    }
                    Err(e) => {
                        complete = false;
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
                // (see `restore_recovered_replicas`).
                match node_service
                    .retire_containers_on_node(
                        node_id,
                        dep.deployment_id,
                        // The node is offline: nothing confirmed the
                        // containers are gone, so cleanup must still
                        // remove them if it comes back.
                        &std::collections::HashSet::new(),
                        RetireReason::FailoverReplica,
                    )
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
                        complete = false;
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
    }
    complete
}

/// Restore the replica count of deployments whose replicas a failover took
/// out of routing, once the node they were on sends heartbeats again.
///
/// A failover only retires replicas when the environment keeps serving from
/// other nodes, so nothing else would ever bring the count back: the
/// environment kept running short until someone redeployed it. For each such
/// deployment that its environment still serves, this queues the same
/// recovery redeploy a failover uses (`redeploy_environment_for_failover`),
/// so the job processor's existing fencing applies: it is dropped when a
/// newer generation exists or another recovery of the same deployment is
/// already in flight. The redeploy supersedes the deployment, and the
/// superseding cleanup then removes the retired replica from its node.
///
/// The replicas stay pending until that happens: once queued they are
/// marked as recovering, and if their deployment is still the serving one
/// [`REPLICA_RESTORE_RETRY_SECS`] later (the redeploy failed, or was never
/// started), it is queued again. Only when the deployment is no longer
/// served are the rows settled to `retired`. Queuing failures are retried
/// on the next tick. At most [`MAX_REPLICA_RESTORES_PER_TICK`] rows per tick.
/// Returns how many deployments were queued for a redeploy.
pub async fn restore_recovered_replicas(
    node_service: &NodeService,
    deployment_service: &DeploymentService,
) -> usize {
    let retry_queued_before =
        chrono::Utc::now() - chrono::Duration::seconds(REPLICA_RESTORE_RETRY_SECS);
    let replicas = match node_service
        .failed_over_replicas_on_recovered_nodes(MAX_REPLICA_RESTORES_PER_TICK, retry_queued_before)
        .await
    {
        Ok(replicas) => replicas,
        Err(e) => {
            tracing::error!(
                "Failed to query failed-over replicas on recovered nodes: {}",
                e
            );
            return 0;
        }
    };
    if replicas.is_empty() {
        return 0;
    }

    let mut queued = 0;
    for (deployment, group) in group_by_deployment(&replicas) {
        let rows: Vec<i32> = group.iter().map(|r| r.container_row_id).collect();
        if !deployment.is_current() {
            // Replaced (by the restoring redeploy or anything newer): the
            // replica count is the new deployment's now.
            if let Err(e) = node_service.settle_failed_over_replicas(&rows).await {
                tracing::error!(
                    deployment_id = deployment.deployment_id,
                    "Failed to settle failed-over replicas of a replaced deployment; retrying \
                     next health check: {}",
                    e
                );
            }
            continue;
        }
        match deployment_service
            .redeploy_environment_for_failover(
                deployment.project_id,
                deployment.environment_id,
                deployment.deployment_id,
            )
            .await
        {
            Ok(()) => {
                queued += 1;
                tracing::info!(
                    project_id = deployment.project_id,
                    environment_id = deployment.environment_id,
                    deployment_id = deployment.deployment_id,
                    node_id = deployment.node_id,
                    replicas = rows.len(),
                    "Node recovered: queued a recovery redeploy to restore the replicas a \
                     failover took out of routing"
                );
                if let Err(e) = node_service.mark_failed_over_recovery_queued(&rows).await {
                    tracing::error!(
                        deployment_id = deployment.deployment_id,
                        "Failed to record the queued replica restore; the next health check \
                         repeats it, which the recovery redeploy fencing absorbs: {}",
                        e
                    );
                }
            }
            Err(e) => tracing::error!(
                project_id = deployment.project_id,
                environment_id = deployment.environment_id,
                deployment_id = deployment.deployment_id,
                node_id = deployment.node_id,
                "Node recovered, but restoring its failed-over replicas could not be queued; \
                 retrying next health check: {}",
                e
            ),
        }
    }
    queued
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
mod tests {
    use super::*;

    #[test]
    fn a_mac_worker_offline_alarm_is_a_warning_that_says_it_is_asleep() {
        let (severity, title, message) = offline_alarm_text("laptop", 7, true, Some(300));
        assert_eq!(severity, AlarmSeverity::Warning);
        assert_eq!(title, "Mac worker 'laptop' is asleep or offline");
        assert!(message.contains("(id 7)"), "{message}");
        assert!(message.contains("reconnects on its own"), "{message}");
    }

    #[test]
    fn a_linux_worker_offline_alarm_stays_critical() {
        let (severity, title, message) = offline_alarm_text("worker-1", 3, false, None);
        assert_eq!(severity, AlarmSeverity::Critical);
        assert_eq!(title, "Worker node 'worker-1' is offline");
        assert!(message.contains("Node 'worker-1' (id 3)"), "{message}");
    }
    use sea_orm::{DatabaseBackend, MockDatabase};

    fn make_node(id: i32, name: &str, status: &str, heartbeat_age_secs: i64) -> nodes::Model {
        nodes::Model {
            architecture: None,
            id,
            name: name.to_string(),
            token_hash: "hash".to_string(),
            token_encrypted: None,
            address: format!("https://10.100.0.{}:3100", id),
            private_address: format!("10.100.0.{}", id),
            public_endpoint: None,
            wg_public_key: None,
            role: "worker".to_string(),
            status: status.to_string(),
            labels: serde_json::json!({}),
            capacity: serde_json::json!({}),
            last_heartbeat: Some(
                chrono::Utc::now() - chrono::Duration::seconds(heartbeat_age_secs),
            ),
            edge_public_key: None,
            compute_cidr: None,
            underlay_address: None,
            mesh_wg_public_key: None,
            mesh_wg_endpoint: None,
            mesh_wg_address: None,
            failover_at: None,
            drain_requested_at: None,
            dns_resolver_running: None,
            dns_resolver_tasks_alive: None,
            dns_resolver_last_sync_at: None,
            dns_resolver_consecutive_failures: 0,
            dns_resolver_last_error: None,
            dns_resolver_record_count: None,
            deployments_without_resolver: None,
            build_limits: None,
            public_ingress_enabled: false,
            public_ingress_running: None,
            public_ingress_last_error: None,
            public_ingress_certificate_count: None,
            public_ingress_route_count: None,
            public_ingress_unsupported_route_count: None,
            public_ingress_unsupported_reasons: serde_json::json!([]),
            public_ingress_lease_secs: None,
            occupied_ranges: None,
            overlay_status: None,
            overlay_last_error: None,
            overlay_ready_cidr: None,
            overlay_remediation: None,
            overlay_network_name: None,
            reported_labels: None,
            overlay_vxlan_vni: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// A watch that started long before any heartbeat in these tests, so
    /// only the heartbeat ages decide.
    fn long_ago() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() - chrono::Duration::days(1)
    }

    /// #1384: right after the control plane starts, a heartbeat recorded
    /// before its outage says nothing about the node. No node is marked
    /// offline, and the node table is not even read.
    #[tokio::test]
    async fn test_no_node_is_marked_offline_from_heartbeats_older_than_the_watch() {
        let db =
            std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let node_service = NodeService::new(db.clone());

        let marked = check_node_health(&node_service, db.as_ref(), chrono::Utc::now()).await;
        assert!(marked.is_empty());

        // 89s into the watch: still inside the threshold.
        let started = chrono::Utc::now() - chrono::Duration::seconds(89);
        assert!(check_node_health(&node_service, db.as_ref(), started)
            .await
            .is_empty());
        drop(node_service);
        let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        assert!(db.into_transaction_log().is_empty());
    }

    /// #1384: three hours of control-plane outage must not count toward the
    /// failover grace period. Nothing is due until the grace period has
    /// passed since the control plane started watching again.
    #[tokio::test]
    async fn test_no_node_is_due_for_failover_before_the_grace_period_since_the_watch() {
        let db =
            std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let node_service = NodeService::new(db.clone());

        for watching_for in [0, 60, 299] {
            let since = chrono::Utc::now() - chrono::Duration::seconds(watching_for);
            let due = node_service
                .list_due_for_failover(300, since)
                .await
                .expect("no query, no error");
            assert!(due.is_empty(), "watching for {watching_for}s");
        }
        drop(node_service);
        let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        assert!(db.into_transaction_log().is_empty());
    }

    #[test]
    fn test_heartbeat_watch_restarts_after_an_interrupted_tick_loop() {
        let start = chrono::Utc::now();
        let mut watch = HeartbeatWatch::start(start);
        assert_eq!(watch.tick(start), start);
        let regular = start + chrono::Duration::seconds(60);
        assert_eq!(watch.tick(regular), start);
        let still_regular = regular + chrono::Duration::seconds(MAX_HEALTH_TICK_GAP_SECS);
        assert_eq!(watch.tick(still_regular), start);
        // The process stalled (or the runtime was paused) for longer: the
        // control plane was not watching, so the watch restarts.
        let resumed = still_regular + chrono::Duration::seconds(MAX_HEALTH_TICK_GAP_SECS + 1);
        assert_eq!(watch.tick(resumed), resumed);
        assert_eq!(watch.tick(resumed + chrono::Duration::seconds(60)), resumed);
    }

    #[test]
    fn test_failed_over_replicas_are_grouped_per_deployment() {
        let replica = |row: i32, node: i32, deployment: i32, current: i32| FailedOverReplica {
            container_row_id: row,
            node_id: node,
            deployment_id: deployment,
            project_id: 1,
            environment_id: 2,
            current_deployment_id: Some(current),
        };
        let replicas = vec![
            replica(10, 1, 2, 2),
            replica(11, 2, 2, 2),
            replica(12, 1, 3, 9),
        ];
        let groups = group_by_deployment(&replicas);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0.deployment_id, 2);
        assert!(groups[0].0.is_current());
        assert_eq!(
            groups[0]
                .1
                .iter()
                .map(|r| r.container_row_id)
                .collect::<Vec<_>>(),
            [10, 11]
        );
        assert_eq!(groups[1].0.deployment_id, 3);
        assert!(
            !groups[1].0.is_current(),
            "superseded: settle only, no redeploy"
        );
    }

    #[test]
    fn test_heartbeat_threshold_is_reasonable() {
        // Heartbeat threshold should be greater than the heartbeat interval (30s)
        // but not so long that stale nodes linger
        const { assert!(HEARTBEAT_STALE_THRESHOLD_SECS > 30) };
        const { assert!(HEARTBEAT_STALE_THRESHOLD_SECS <= 300) };
    }

    #[tokio::test]
    async fn test_check_node_health_no_stale_nodes() {
        // No stale nodes — query returns empty
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .into_connection();
        let node_service = NodeService::new(std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        ));

        let marked = check_node_health(&node_service, &db, long_ago()).await;
        assert!(marked.is_empty());
    }

    #[tokio::test]
    async fn test_check_node_health_marks_stale_nodes() {
        // Two stale nodes returned by query
        let stale_node_1 = make_node(1, "worker-1", "active", 120);
        let stale_node_2 = make_node(2, "worker-2", "active", 200);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![stale_node_1, stale_node_2]])
            .into_connection();

        // NodeService needs its own mock db for mark_offline calls:
        // - get_by_id for node 1, update for node 1
        // - get_by_id for node 2, update for node 2
        let node_1_for_service = make_node(1, "worker-1", "active", 120);
        let node_1_updated = make_node(1, "worker-1", "offline", 120);
        let node_2_for_service = make_node(2, "worker-2", "active", 200);
        let node_2_updated = make_node(2, "worker-2", "offline", 200);

        let service_db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_1_for_service]])
            .append_query_results(vec![vec![node_1_updated]])
            .append_query_results(vec![vec![node_2_for_service]])
            .append_query_results(vec![vec![node_2_updated]])
            .into_connection();
        let node_service = NodeService::new(std::sync::Arc::new(service_db));

        let marked = check_node_health(&node_service, &db, long_ago()).await;
        assert_eq!(marked.len(), 2);
        assert!(marked.contains(&1));
        assert!(marked.contains(&2));
    }

    /// A dead node mustn't look like it's working through maintenance.
    #[tokio::test]
    async fn test_check_node_health_marks_a_stale_draining_node_offline() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_node(3, "worker-3", "draining", 120)]])
            .into_connection();
        let service_db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_node(3, "worker-3", "draining", 120)]])
            .append_query_results(vec![vec![make_node(3, "worker-3", "offline", 120)]])
            .into_connection();
        let node_service = NodeService::new(std::sync::Arc::new(service_db));

        assert_eq!(
            check_node_health(&node_service, &db, long_ago()).await,
            vec![3]
        );

        let log = db.into_transaction_log();
        let statement = &log.first().expect("the stale-node lookup").statements()[0];
        assert!(
            statement.sql.contains(r#""status" IN"#),
            "{}",
            statement.sql
        );
        let values = format!("{:?}", statement.values);
        assert!(values.contains("draining"), "{values}");
        assert!(values.contains("active"), "{values}");
    }

    #[tokio::test]
    async fn test_check_node_health_returns_offline_ids() {
        let stale_node = make_node(5, "worker-5", "active", 200);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![stale_node]])
            .into_connection();

        let node_for_service = make_node(5, "worker-5", "active", 200);
        let node_updated = make_node(5, "worker-5", "offline", 200);

        let service_db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node_for_service]])
            .append_query_results(vec![vec![node_updated]])
            .into_connection();
        let node_service = NodeService::new(std::sync::Arc::new(service_db));

        let marked = check_node_health(&node_service, &db, long_ago()).await;
        assert_eq!(marked, vec![5]);
    }

    // ── Failover grace period ────────────────────────────────────────────

    #[test]
    fn test_effective_failover_grace_never_below_offline_threshold() {
        // A node must be offline before it can be failed over.
        assert_eq!(
            effective_failover_after_secs(10),
            HEARTBEAT_STALE_THRESHOLD_SECS
        );
        assert_eq!(effective_failover_after_secs(300), 300);
        assert_eq!(effective_failover_after_secs(u64::MAX), i64::MAX);
    }

    #[test]
    fn test_offline_alert_states_what_happens_next() {
        let with_grace = offline_next_step(Some(300));
        assert!(with_grace.contains("300s"), "{with_grace}");
        assert!(with_grace.contains("stay where they are"), "{with_grace}");

        let disabled = offline_next_step(None);
        assert!(disabled.contains("disabled"), "{disabled}");
        assert!(disabled.contains("node_failover_after_secs"), "{disabled}");
    }

    #[tokio::test]
    async fn test_list_due_for_failover_filters_offline_unfailed_past_grace() {
        let due = make_node(7, "worker-7", "offline", 400);
        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![due]])
                .into_connection(),
        );
        let node_service = NodeService::new(db.clone());

        let nodes = node_service
            .list_due_for_failover(300, long_ago())
            .await
            .expect("query should succeed");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, 7);
        drop(node_service);

        // The grace gate lives in SQL: only offline nodes, never one already
        // failed over, and only once the last heartbeat is older than the cutoff.
        let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = db.into_transaction_log();
        let query = log.last().expect("the lookup must issue a statement");
        let statement = &query.statements()[0];
        let sql = &statement.sql;
        assert!(sql.contains(r#""failover_at" IS NULL"#), "{sql}");
        assert!(sql.contains(r#""last_heartbeat" <"#), "{sql}");
        assert!(sql.contains(r#""status" ="#), "{sql}");
        let values = format!("{:?}", statement.values);
        assert!(values.contains("offline"), "{values}");
    }

    /// A failed or interrupted pass must leave the node retryable: no write at
    /// all, so `failover_at` stays NULL and the next tick picks it up again.
    #[tokio::test]
    async fn test_incomplete_failover_leaves_node_unstamped_for_retry() {
        let node = make_node(7, "worker-7", "offline", 400);
        let db =
            std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let node_service = NodeService::new(db.clone());

        let recorded = record_failover_outcome(&node, false, 300, &node_service, None).await;
        assert!(!recorded);
        drop(node_service);

        let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        assert!(
            db.into_transaction_log().is_empty(),
            "an incomplete failover must not touch the node row"
        );
    }

    #[tokio::test]
    async fn test_complete_failover_stamps_failover_at_for_the_observed_outage() {
        let node = make_node(7, "worker-7", "offline", 400);
        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let node_service = NodeService::new(db.clone());

        let recorded = record_failover_outcome(&node, true, 300, &node_service, None).await;
        assert!(recorded);
        drop(node_service);

        let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = db.into_transaction_log();
        let update = log.last().expect("stamping must issue an UPDATE");
        let sql = &update.statements()[0].sql;
        assert!(sql.contains(r#""failover_at" ="#), "{sql}");
        // The stamp is tied to the outage the pass ran for: still offline,
        // still unstamped, same last heartbeat.
        assert!(sql.contains(r#""status" ="#), "{sql}");
        assert!(sql.contains(r#""failover_at" IS NULL"#), "{sql}");
        assert!(sql.contains(r#""last_heartbeat" ="#), "{sql}");
    }

    /// A heartbeat that lands while the pass is running flips the node back to
    /// active, so the conditional stamp matches no row. The node must NOT be
    /// reported as failed over: a stale `failover_at` on an active node would
    /// suppress failover for its next outage.
    #[tokio::test]
    async fn test_node_recovered_during_failover_pass_is_not_stamped() {
        let node = make_node(7, "worker-7", "offline", 400);
        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let node_service = NodeService::new(db);

        let recorded = record_failover_outcome(&node, true, 300, &node_service, None).await;
        assert!(!recorded);
    }

    /// If the work was queued but the stamp cannot be written, report the node
    /// as not failed over so the (idempotent) pass repeats next tick.
    #[tokio::test]
    async fn test_failover_stamp_write_failure_is_retried() {
        let node = make_node(7, "worker-7", "offline", 400);
        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_errors(vec![sea_orm::DbErr::Custom("connection lost".into())])
                .into_connection(),
        );
        let node_service = NodeService::new(db);

        let recorded = record_failover_outcome(&node, true, 300, &node_service, None).await;
        assert!(!recorded);
    }

    /// Every new outage starts unfailed-over: going offline clears whatever
    /// marker an earlier outage left, so it can never exclude this one.
    #[tokio::test]
    async fn test_mark_offline_clears_stale_failover_marker() {
        let mut node = make_node(7, "worker-7", "active", 120);
        node.failover_at = Some(chrono::Utc::now());
        let mut offline = node.clone();
        offline.status = "offline".to_string();
        offline.failover_at = None;
        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![node]])
                .append_query_results(vec![vec![offline]])
                .into_connection(),
        );
        let node_service = NodeService::new(db.clone());

        node_service
            .mark_offline(7)
            .await
            .expect("mark_offline should succeed");
        drop(node_service);

        let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = db.into_transaction_log();
        let sql = &log.last().expect("an UPDATE").statements()[0].sql;
        assert!(sql.contains(r#""status" ="#), "{sql}");
        assert!(sql.contains(r#""failover_at" ="#), "{sql}");
    }

    // ── Resource-alert threshold evaluation (resource_breaches) ──────────

    fn limits(cpu: Option<f64>, memory: Option<f64>, disk: Option<f64>) -> ResourceThresholds {
        ResourceThresholds { cpu, memory, disk }
    }

    fn cpu_at(percent: f64) -> serde_json::Value {
        serde_json::json!({ "cpu_percent": percent })
    }

    fn closes_at(watch: &mut NodeResourceWatch, percent: f64) -> bool {
        let capacity = cpu_at(percent);
        let node = ResourceNode {
            id: 1,
            name: "worker",
            capacity: &capacity,
        };
        watch.closes(&node, "CPU", limits(Some(90.0), None, None))
    }

    #[test]
    fn a_resource_alarm_closes_only_after_the_metric_stays_under_its_threshold() {
        let mut watch = NodeResourceWatch::default();
        for _ in 1..RESOURCE_CLEAR_TICKS {
            assert!(!closes_at(&mut watch, 40.0));
        }
        // Back over it: the count starts again.
        assert!(!closes_at(&mut watch, 95.0));
        for _ in 1..RESOURCE_CLEAR_TICKS {
            assert!(!closes_at(&mut watch, 90.0));
        }
        assert!(closes_at(&mut watch, 90.0));
        assert!(watch.clear_ticks.is_empty(), "a closed alarm is forgotten");
    }

    #[test]
    fn a_missing_reading_starts_the_count_again() {
        let mut watch = NodeResourceWatch::default();
        for _ in 1..RESOURCE_CLEAR_TICKS {
            assert!(!closes_at(&mut watch, 40.0));
        }
        let capacity = serde_json::json!({});
        let silent = ResourceNode {
            id: 1,
            name: "worker",
            capacity: &capacity,
        };
        assert!(!watch.closes(&silent, "CPU", limits(Some(90.0), None, None)));
        for _ in 1..RESOURCE_CLEAR_TICKS {
            assert!(!closes_at(&mut watch, 40.0));
        }
        assert!(closes_at(&mut watch, 40.0));
    }

    struct NoNotifications;

    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for NoNotifications {
        async fn send_notification(
            &self,
            _notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn send_email(
            &self,
            _message: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(false)
        }
    }

    struct NoQueue;

    #[async_trait::async_trait]
    impl temps_core::JobQueue for NoQueue {
        async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("not needed for these tests")
        }
    }

    fn cpu_alarm(id: i32, node_id: i32) -> temps_entities::alarms::Model {
        let now = chrono::Utc::now();
        temps_entities::alarms::Model {
            id,
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: "node_resource_pressure".to_string(),
            severity: "warning".to_string(),
            status: "firing".to_string(),
            title: "CPU usage is high".to_string(),
            message: None,
            metadata: Some(serde_json::json!({ "node_id": node_id, "metric": "CPU" })),
            fired_at: now,
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// The rows an `UPDATE ... RETURNING id` closes.
    fn closed_ids(ids: &[i32]) -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
        ids.iter()
            .map(|id| std::collections::BTreeMap::from([("id", sea_orm::Value::from(*id))]))
            .collect()
    }

    /// Evaluates `nodes` once against `open` alarms and returns the SQL.
    async fn evaluated(
        mock: MockDatabase,
        watch: &mut NodeResourceWatch,
        capacity: serde_json::Value,
        thresholds: ResourceThresholds,
    ) -> String {
        let db = std::sync::Arc::new(mock.into_connection());
        let alarms = std::sync::Arc::new(AlarmService::new(
            db.clone(),
            std::sync::Arc::new(NoNotifications),
            std::sync::Arc::new(NoQueue),
        ));
        evaluate_node_resources(
            &alarms,
            watch,
            &[ResourceNode {
                id: 1,
                name: "worker",
                capacity: &capacity,
            }],
            |node_id| match node_id {
                9 => NodeStanding::Removed,
                2 => NodeStanding::Inactive,
                _ => NodeStanding::Elsewhere,
            },
            thresholds,
        )
        .await;
        drop(alarms);
        let log = std::sync::Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        format!("{log:?}")
    }

    #[tokio::test]
    async fn a_breach_with_an_open_alarm_raises_no_second_one() {
        let sql = evaluated(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![cpu_alarm(5, 1)]]),
            &mut NodeResourceWatch::default(),
            cpu_at(97.0),
            limits(Some(90.0), None, None),
        )
        .await;
        assert!(!sql.contains("INSERT"), "{sql}");
        assert!(!sql.contains("UPDATE"), "still breached: {sql}");
    }

    #[tokio::test]
    async fn every_duplicate_of_a_cleared_alarm_and_a_removed_nodes_alarm_close() {
        // Two alarms of one breach, as older builds raised them; one tick
        // short of closing, so both must count as one.
        let mut watch = NodeResourceWatch::default();
        watch
            .clear_ticks
            .insert((1, "CPU".to_string()), RESOURCE_CLEAR_TICKS - 1);
        let sql = evaluated(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![cpu_alarm(5, 1), cpu_alarm(6, 1), cpu_alarm(7, 9)]])
                .append_query_results([closed_ids(&[5, 6, 7])]),
            &mut watch,
            cpu_at(20.0),
            limits(Some(90.0), None, None),
        )
        .await;
        assert!(sql.contains("WHERE id IN (5, 6, 7)"), "{sql}");
    }

    #[tokio::test]
    async fn an_alarm_whose_alert_is_turned_off_closes_though_its_node_is_not_active() {
        let sql = evaluated(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![cpu_alarm(5, 2)]])
                .append_query_results([closed_ids(&[5])]),
            &mut NodeResourceWatch::default(),
            cpu_at(20.0),
            limits(None, Some(90.0), Some(90.0)),
        )
        .await;
        assert!(sql.contains("WHERE id IN (5)"), "{sql}");
    }

    #[tokio::test]
    async fn a_count_ends_with_its_alarm_and_while_its_node_is_not_active() {
        let mut watch = NodeResourceWatch::default();
        for node_id in [1, 2, 3] {
            watch
                .clear_ticks
                .insert((node_id, "CPU".to_string()), RESOURCE_CLEAR_TICKS - 1);
        }
        // Node 1's alarm was closed by hand, node 2 is not active, and node
        // 3 is for another check to judge.
        let sql = evaluated(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![cpu_alarm(5, 2), cpu_alarm(6, 3)]]),
            &mut watch,
            cpu_at(20.0),
            limits(Some(90.0), None, None),
        )
        .await;
        assert!(!sql.contains("UPDATE"), "{sql}");
        assert_eq!(
            watch.clear_ticks,
            HashMap::from([((3, "CPU".to_string()), RESOURCE_CLEAR_TICKS - 1)])
        );
    }

    #[tokio::test]
    async fn an_alarm_of_a_node_that_is_not_active_stays_open() {
        let mut watch = NodeResourceWatch::default();
        for _ in 0..RESOURCE_CLEAR_TICKS {
            let sql = evaluated(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![cpu_alarm(5, 2)]]),
                &mut watch,
                cpu_at(20.0),
                limits(Some(90.0), None, None),
            )
            .await;
            assert!(!sql.contains("UPDATE"), "{sql}");
        }
    }

    #[test]
    fn a_resource_alarm_closes_when_its_alert_is_turned_off_and_stays_without_a_reading() {
        let mut watch = NodeResourceWatch::default();
        let capacity = serde_json::json!({});
        let node = ResourceNode {
            id: 1,
            name: "worker",
            capacity: &capacity,
        };
        assert!(watch.closes(&node, "disk", limits(None, None, None)));
        for _ in 0..RESOURCE_CLEAR_TICKS * 2 {
            assert!(!watch.closes(&node, "disk", limits(None, None, Some(90.0))));
        }
    }

    #[test]
    fn test_resource_breaches_cpu_above_and_below() {
        let cap = serde_json::json!({ "cpu_percent": 95.0 });
        let breaches = resource_breaches(&cap, limits(Some(90.0), None, None));
        assert_eq!(breaches.len(), 1);
        assert_eq!(breaches[0].0, "CPU");
        assert!((breaches[0].1 - 95.0).abs() < f64::EPSILON);

        // Below threshold → no breach. Exactly-at threshold is not a breach (>).
        assert!(resource_breaches(
            &serde_json::json!({"cpu_percent": 85.0}),
            limits(Some(90.0), None, None)
        )
        .is_empty());
        assert!(resource_breaches(
            &serde_json::json!({"cpu_percent": 90.0}),
            limits(Some(90.0), None, None)
        )
        .is_empty());
    }

    #[test]
    fn test_resource_breaches_memory_and_disk_percentage() {
        // 9 GiB used of 10 GiB = 90% — just over an 85% threshold.
        let cap = serde_json::json!({
            "memory_used_bytes": 9_000_000_000.0,
            "memory_total_bytes": 10_000_000_000.0,
            "disk_used_bytes": 1_000_000_000.0,
            "disk_total_bytes": 10_000_000_000.0,
        });
        let breaches = resource_breaches(&cap, limits(None, Some(85.0), Some(85.0)));
        // memory 90% > 85% breaches; disk 10% does not.
        assert_eq!(breaches.len(), 1);
        assert_eq!(breaches[0].0, "memory");
        assert!((breaches[0].1 - 90.0).abs() < 1e-6);
    }

    #[test]
    fn test_resource_breaches_disabled_and_missing_fields() {
        let cap = serde_json::json!({ "cpu_percent": 99.0 });
        // All thresholds None → nothing evaluated even though CPU is pegged.
        assert!(resource_breaches(&cap, limits(None, None, None)).is_empty());
        // Threshold set but the capacity field is absent → no breach, no panic.
        assert!(resource_breaches(
            &serde_json::json!({}),
            limits(Some(90.0), Some(90.0), Some(90.0))
        )
        .is_empty());
        // Zero total guards against divide-by-zero.
        let zero = serde_json::json!({"memory_used_bytes": 5.0, "memory_total_bytes": 0.0});
        assert!(resource_breaches(&zero, limits(None, Some(90.0), None)).is_empty());
    }

    #[test]
    fn test_resource_breaches_all_three_metrics() {
        let cap = serde_json::json!({
            "cpu_percent": 99.0,
            "memory_used_bytes": 95.0, "memory_total_bytes": 100.0,
            "disk_used_bytes": 91.0, "disk_total_bytes": 100.0,
        });
        let breaches = resource_breaches(&cap, limits(Some(90.0), Some(90.0), Some(90.0)));
        assert_eq!(breaches.len(), 3);
        let metrics: Vec<&str> = breaches.iter().map(|b| b.0).collect();
        assert!(
            metrics.contains(&"CPU") && metrics.contains(&"memory") && metrics.contains(&"disk")
        );
    }
}
