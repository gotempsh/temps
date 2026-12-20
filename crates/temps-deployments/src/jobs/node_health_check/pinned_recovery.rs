// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Failover recoveries an environment's placement makes impossible, and what
//! the failover alarms say about each environment.
//!
//! An environment pinned by `target_nodes` only runs on the nodes it names.
//! When none of them can take a replica (the pinned node is the one that went
//! offline, or it was removed), a recovery redeploy can only fail: it waits
//! for the failover slot and then finds nowhere to run. Failover does not
//! queue it. It raises one alarm per such environment, naming the pinned
//! nodes, why each cannot run it, and where its placement is changed.
//!
//! Relaxing the pin for recovery is deliberately not done: a pin is the
//! operator's statement of where the workload may run (data locality,
//! dedicated hardware, licensing), and no project setting allows overriding
//! it, so moving the workload elsewhere is the operator's call.

use temps_entities::nodes;
use temps_entities::nodes::node_matches_labels;
use temps_monitoring::alarm_service::{AlarmSeverity, AlarmType, FireAlarmRequest};

use crate::services::node_scheduler::{is_build_only_node, is_edge_node, CONTROL_PLANE_NODE_ID};
use crate::services::RecoveryPlacement;

/// Most environments one failover alarm names; the rest are counted.
const MAX_LISTED_ENVIRONMENTS: usize = 10;

/// Why a node an environment is pinned to cannot take its recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PinnedNodeState {
    /// No node has this ID any more.
    Removed,
    /// The node exists but is not active (`offline`, `draining`, ...).
    Inactive { status: String },
    /// The node is marked active but has sent no recent heartbeat.
    Silent,
    /// Build-only nodes never run workloads, even when named.
    BuildOnly,
    /// Edge nodes never run workloads, even when named.
    Edge,
    /// The node does not match the environment's label selector.
    LabelsMismatch,
    /// Online, but it cannot take workloads (full disk, public address).
    Blocked(temps_core::node_placement::NodePlacementBlock),
}

impl std::fmt::Display for PinnedNodeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Removed => f.write_str("removed"),
            Self::Inactive { status } => f.write_str(status),
            Self::Silent => f.write_str("offline, no recent heartbeat"),
            Self::BuildOnly => f.write_str("build-only"),
            Self::Edge => f.write_str("an edge node"),
            Self::LabelsMismatch => f.write_str("does not match the label selector"),
            Self::Blocked(block) => write!(f, "{block}"),
        }
    }
}

/// A node an environment is pinned to, and why it cannot run the recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PinnedNode {
    pub id: i32,
    pub name: String,
    pub state: PinnedNodeState,
}

impl std::fmt::Display for PinnedNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "'{}' ({})", self.name, self.state)
    }
}

/// An environment failover did not redeploy, because its placement allows no
/// node that can run it now.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BlockedRecovery {
    pub placement: RecoveryPlacement,
    /// The current deployment that lost its replicas.
    pub deployment_id: i32,
    pub pinned: Vec<PinnedNode>,
}

/// The nodes `placement` is pinned to, each with why it cannot run a replica,
/// when none of them can; `None` when a recovery redeploy has somewhere to
/// run (or the environment is not pinned, so the scheduler decides).
///
/// Mirrors the scheduler's filters for named nodes: active with a heartbeat
/// newer than `heartbeat_threshold_secs`, neither build-only nor an edge,
/// matching the label selector, and not blocked (full disk, address that is
/// not private). A pin that names the control plane is never
/// blocked here; whether it can host is the scheduler's call.
pub(crate) fn unavailable_pins(
    placement: &RecoveryPlacement,
    nodes: &[nodes::Model],
    now: chrono::DateTime<chrono::Utc>,
    heartbeat_threshold_secs: i64,
) -> Option<Vec<PinnedNode>> {
    let pins = placement.target_nodes.as_deref()?;
    if pins.is_empty() || pins.contains(&CONTROL_PLANE_NODE_ID) {
        return None;
    }
    let cutoff = now - chrono::Duration::seconds(heartbeat_threshold_secs);
    let mut ids = pins.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let mut unavailable = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(node) = nodes.iter().find(|node| node.id == id) else {
            unavailable.push(PinnedNode {
                id,
                name: format!("node {id}"),
                state: PinnedNodeState::Removed,
            });
            continue;
        };
        let state = if node.status != "active" {
            PinnedNodeState::Inactive {
                status: node.status.clone(),
            }
        } else if node.last_heartbeat.is_none_or(|beat| beat < cutoff) {
            PinnedNodeState::Silent
        } else if is_build_only_node(node) {
            PinnedNodeState::BuildOnly
        } else if is_edge_node(node) {
            PinnedNodeState::Edge
        } else if placement
            .target_labels
            .as_ref()
            .is_some_and(|selector| !node_matches_labels(&node.labels, selector))
        {
            PinnedNodeState::LabelsMismatch
        } else {
            PinnedNodeState::Blocked(node.placement_block()?)
        };
        unavailable.push(PinnedNode {
            id,
            name: node.name.clone(),
            state,
        });
    }
    Some(unavailable)
}

/// The alarm for one environment failover could not move: what it is pinned
/// to, why that cannot run it, and the two ways out.
pub(crate) fn blocked_recovery_alarm(
    blocked: &BlockedRecovery,
    node_id: i32,
    node_name: &str,
) -> FireAlarmRequest {
    let placement = &blocked.placement;
    let label = placement.label();
    let pinned = blocked
        .pinned
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let title = match blocked.pinned.as_slice() {
        [only] => format!("{label} can't fail over: pinned to node '{}'", only.name),
        _ => format!("{label} can't fail over: none of its pinned nodes can run it"),
    };
    let message = format!(
        "Node '{node_name}' (id {node_id}) went offline and {label} had no replica on another \
         node. {label} is pinned to {pinned}, so it can't fail over and was not redeployed; it \
         stays down until its placement allows a node that is online or a pinned node comes \
         back. Change its placement at {path} and redeploy, or bring {back} back online.",
        path = placement.settings_path(),
        back = match blocked.pinned.as_slice() {
            [only] => format!("'{}'", only.name),
            _ => "one of those nodes".to_string(),
        },
    );
    FireAlarmRequest {
        project_id: Some(placement.project_id),
        environment_id: Some(placement.environment_id),
        deployment_id: Some(blocked.deployment_id),
        container_id: None,
        service_id: None,
        // Node-scoped: closes when the node recovers, like the node's own
        // failover alarm, and gets its own cooldown bucket per environment.
        alarm_type: AlarmType::NodeFailover,
        severity: AlarmSeverity::Critical,
        title,
        message,
        metadata: Some(serde_json::json!({
            "node_id": node_id,
            "node_name": node_name,
            "reason": "pinned_nodes_unavailable",
            "pinned_node_ids": blocked.pinned.iter().map(|node| node.id).collect::<Vec<_>>(),
            "settings_path": placement.settings_path(),
        })),
    }
}

/// Whether a deployment that lost replicas with a failed node still serves
/// from its replicas elsewhere. Its other replicas' rows stay in routing
/// until their own node fails over, so a row alone does not say the
/// replica is up: the node it is on has to be online.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplicaServing {
    /// This many replicas are on nodes that are online, or on the control
    /// plane.
    Serving { replicas: usize },
    /// Every other replica is on a node that is offline too: the deployment
    /// is down.
    NotServing,
    /// The other replicas or their nodes could not be read.
    Unchecked,
}

/// A deployment left with fewer replicas than configured: its replicas on
/// the failed node have nothing to be re-created from (no recorded image or
/// source). Whether it still serves from its other replicas is
/// [`Self::serving`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnderReplicated {
    pub project_id: i32,
    pub environment_id: i32,
    pub deployment_id: i32,
    /// Replicas lost with the node.
    pub lost: usize,
    pub reason: String,
    pub serving: ReplicaServing,
}

impl UnderReplicated {
    pub fn label(&self) -> String {
        format!(
            "project {}/environment {}",
            self.project_id, self.environment_id
        )
    }
}

/// The alarm for one environment failover left below its replica count. Its
/// own alarm, scoped to the environment, so it is not lost to the cooldown
/// of the node's failover alarm (which an earlier, incomplete pass may have
/// already raised without it).
pub(crate) fn under_replicated_alarm(
    short: &UnderReplicated,
    node_id: i32,
    node_name: &str,
) -> FireAlarmRequest {
    let label = short.label();
    let (title, serving) = match short.serving {
        ReplicaServing::Serving { replicas } => (
            format!("{label} is below its replica count after node '{node_name}' failed"),
            format!("It is still serving from {replicas} replica(s) on nodes that are online."),
        ),
        ReplicaServing::NotServing => (
            format!("{label} is not serving after node '{node_name}' failed"),
            "It is NOT serving: its other replicas are on nodes that are offline too.".to_string(),
        ),
        ReplicaServing::Unchecked => (
            format!("{label} is below its replica count after node '{node_name}' failed"),
            "Whether it is still serving from its other replicas could not be checked; the \
             control plane logs say why under 'Failover:'."
                .to_string(),
        ),
    };
    FireAlarmRequest {
        project_id: Some(short.project_id),
        environment_id: Some(short.environment_id),
        deployment_id: Some(short.deployment_id),
        container_id: None,
        service_id: None,
        // Not closed by the node's recovery (the failed node is
        // `failed_node_id`, not `node_id`): a node that comes back does not
        // mean its replicas did. It closes only when a deployment of the
        // environment succeeds with its full replica count
        // (`FailoverRecoveryAlarms::on_deployment_succeeded`), or when an
        // operator resolves it.
        alarm_type: AlarmType::NodeFailover,
        severity: AlarmSeverity::Critical,
        title,
        message: format!(
            "Node '{node_name}' (id {node_id}) went offline with {lost} replica(s) of deployment \
             {deployment_id} of {label}. {serving} The lost replicas cannot be re-created \
             automatically: {reason}. Deploy {label} again to restore its replica count. This \
             alarm stays open, even if '{node_name}' comes back, until a deployment of {label} \
             succeeds with its full replica count or you resolve it.",
            lost = short.lost,
            deployment_id = short.deployment_id,
            reason = short.reason,
        ),
        metadata: Some(serde_json::json!({
            "failed_node_id": node_id,
            "node_name": node_name,
            "reason": "lost_replicas_not_recreatable",
            "lost_replicas": short.lost,
            "serving": match short.serving {
                ReplicaServing::Serving { .. } => "yes",
                ReplicaServing::NotServing => "no",
                ReplicaServing::Unchecked => "unknown",
            },
            "serving_replicas": match short.serving {
                ReplicaServing::Serving { replicas } => Some(replicas),
                ReplicaServing::NotServing => Some(0),
                ReplicaServing::Unchecked => None,
            },
        })),
    }
}

/// Which environments one node's failover redeployed, and which it could
/// not, by `<project>/<environment>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FailoverSummary {
    pub redeployed: Vec<String>,
    pub blocked: Vec<String>,
    /// Environments that kept serving from other nodes and whose lost
    /// replicas are being re-created on healthy nodes from their image.
    pub restored: Vec<String>,
    /// Environments left with fewer replicas than configured, because their
    /// lost replicas have nothing to be re-created from. Each has its own
    /// alarm saying whether it still serves. They stay that way until
    /// deployed again.
    pub under_replicated: Vec<String>,
}

fn listed(labels: &[String]) -> String {
    let mut text = labels
        .iter()
        .take(MAX_LISTED_ENVIRONMENTS)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if labels.len() > MAX_LISTED_ENVIRONMENTS {
        text.push_str(&format!(
            " and {} more",
            labels.len() - MAX_LISTED_ENVIRONMENTS
        ));
    }
    text
}

/// Title and message of a node's failover alarm, saying per environment what
/// happened rather than that everything is being redeployed.
pub(crate) fn failover_alarm_text(
    node_id: i32,
    node_name: &str,
    failover_after_secs: i64,
    complete: bool,
    summary: &FailoverSummary,
) -> (String, String) {
    let mut outcome = Vec::new();
    if !summary.redeployed.is_empty() {
        outcome.push(format!(
            "Redeploying to healthy nodes: {}.",
            listed(&summary.redeployed)
        ));
    }
    if !summary.restored.is_empty() {
        outcome.push(format!(
            "Still serving from other nodes; re-creating the lost replicas on healthy nodes: {}.",
            listed(&summary.restored)
        ));
    }
    if !summary.under_replicated.is_empty() {
        outcome.push(format!(
            "Left below their replica count: their lost replicas cannot be re-created \
             automatically (nothing records an image or source to build them from), and each has \
             its own alarm saying whether it is still serving. Deploy them again to restore the \
             replica count: {}.",
            listed(&summary.under_replicated)
        ));
    }
    if !summary.blocked.is_empty() {
        outcome.push(format!(
            "Could not redeploy, because their placement allows no node that is online (each has \
             its own alarm saying how to fix it): {}.",
            listed(&summary.blocked)
        ));
    }
    if complete && outcome.is_empty() {
        outcome.push(
            "No environment depended on it alone: replicas on other nodes keep serving, and its \
             own replicas were taken out of routing."
                .to_string(),
        );
    }
    if !complete {
        outcome.push(
            "Some of its workloads could not be retired, redeployed or alarmed on; the control \
             plane retries every minute while the node stays offline. Check the control plane \
             logs for 'Failover:' errors naming the affected project and environment."
                .to_string(),
        );
    }
    let title = match (
        complete,
        summary.blocked.len(),
        summary.under_replicated.len(),
    ) {
        (false, _, _) => format!("Failover from node '{node_name}' is incomplete"),
        (true, 0, 0) => format!("Failing over workloads from node '{node_name}'"),
        (true, 0, short) => format!(
            "Node '{node_name}' failed over; {short} environment(s) are below their replica count"
        ),
        (true, blocked, _) => format!(
            "Node '{node_name}' failed over; {blocked} environment(s) could not be redeployed"
        ),
    };
    let message = format!(
        "Node '{node_name}' (id {node_id}) has sent no heartbeat for over {failover_after_secs}s. {}",
        outcome.join(" ")
    );
    (title, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i32, name: &str, status: &str, heartbeat_age_secs: i64) -> nodes::Model {
        let mut node =
            crate::jobs::node_health_check::tests::make_node(id, name, status, heartbeat_age_secs);
        node.labels = serde_json::json!({ "region": "eu" });
        node
    }

    fn placement(target_nodes: Option<Vec<i32>>) -> RecoveryPlacement {
        RecoveryPlacement {
            project_id: 3,
            project_slug: "shop".to_string(),
            environment_id: 7,
            environment_name: "production".to_string(),
            target_nodes,
            target_labels: None,
        }
    }

    fn pins(placement: &RecoveryPlacement, nodes: &[nodes::Model]) -> Option<Vec<PinnedNode>> {
        unavailable_pins(placement, nodes, chrono::Utc::now(), 90)
    }

    #[test]
    fn a_pin_to_the_offline_node_blocks_the_recovery() {
        let nodes = [
            node(2, "worker-2", "offline", 600),
            node(3, "worker-3", "active", 5),
        ];
        assert_eq!(
            pins(&placement(Some(vec![2])), &nodes),
            Some(vec![PinnedNode {
                id: 2,
                name: "worker-2".to_string(),
                state: PinnedNodeState::Inactive {
                    status: "offline".to_string()
                },
            }])
        );
    }

    #[test]
    fn a_pin_with_one_healthy_node_does_not_block() {
        let nodes = [
            node(2, "worker-2", "offline", 600),
            node(3, "worker-3", "active", 5),
        ];
        assert_eq!(pins(&placement(Some(vec![2, 3])), &nodes), None);
    }

    #[test]
    fn a_pin_to_a_worker_with_a_full_disk_blocks_the_recovery() {
        let mut full = node(3, "worker-3", "active", 5);
        full.capacity = serde_json::json!({
            "disk_used_bytes": 40_000_000_000_u64, "disk_total_bytes": 40_000_000_000_u64,
        });
        let nodes = [node(2, "worker-2", "offline", 600), full];
        let blocked = pins(&placement(Some(vec![2, 3])), &nodes).expect("nothing can run it");
        assert!(
            blocked[1]
                .to_string()
                .contains("'worker-3' (has almost no free disk"),
            "{}",
            blocked[1]
        );
    }

    #[test]
    fn an_unpinned_environment_is_never_blocked() {
        let nodes = [node(2, "worker-2", "offline", 600)];
        assert_eq!(pins(&placement(None), &nodes), None);
    }

    #[test]
    fn a_pin_that_names_the_control_plane_is_left_to_the_scheduler() {
        let nodes = [node(2, "worker-2", "offline", 600)];
        assert_eq!(
            pins(&placement(Some(vec![2, CONTROL_PLANE_NODE_ID])), &nodes),
            None
        );
    }

    #[test]
    fn every_reason_a_pinned_node_cannot_run_it_is_named() {
        let mut build_only = node(4, "builder", "active", 5);
        build_only.labels = serde_json::json!({ "region": "eu", "temps.sh/role": "builder" });
        let mut labelled = node(5, "us-worker", "active", 5);
        labelled.labels = serde_json::json!({ "region": "us" });
        let nodes = [
            node(2, "worker-2", "draining", 5),
            node(3, "worker-3", "active", 600),
            build_only.clone(),
            labelled,
        ];
        let mut placement = placement(Some(vec![5, 3, 2, 9, 2, 4]));
        placement.target_labels = Some(serde_json::json!({ "region": "eu" }));
        let states: Vec<(i32, PinnedNodeState)> = pins(&placement, &nodes)
            .expect("blocked")
            .into_iter()
            .map(|node| (node.id, node.state))
            .collect();
        assert!(is_build_only_node(&build_only));
        assert_eq!(
            states,
            vec![
                (
                    2,
                    PinnedNodeState::Inactive {
                        status: "draining".to_string()
                    }
                ),
                (3, PinnedNodeState::Silent),
                (4, PinnedNodeState::BuildOnly),
                (5, PinnedNodeState::LabelsMismatch),
                (9, PinnedNodeState::Removed),
            ]
        );
    }

    #[test]
    fn the_blocked_alarm_names_the_environment_the_node_and_the_fix() {
        let blocked = BlockedRecovery {
            placement: placement(Some(vec![2])),
            deployment_id: 41,
            pinned: vec![PinnedNode {
                id: 2,
                name: "worker-2".to_string(),
                state: PinnedNodeState::Inactive {
                    status: "offline".to_string(),
                },
            }],
        };
        let alarm = blocked_recovery_alarm(&blocked, 2, "worker-2");
        assert_eq!(
            alarm.title,
            "shop/production can't fail over: pinned to node 'worker-2'"
        );
        assert!(
            alarm.message.contains(
                "shop/production is pinned to 'worker-2' (offline), so it can't fail over"
            ),
            "{}",
            alarm.message
        );
        assert!(
            alarm
                .message
                .contains("/projects/shop/environments?environment=7&view=settings"),
            "{}",
            alarm.message
        );
        assert!(
            alarm.message.contains("bring 'worker-2' back online"),
            "{}",
            alarm.message
        );
        assert_eq!(alarm.project_id, Some(3));
        assert_eq!(alarm.environment_id, Some(7));
        assert_eq!(alarm.deployment_id, Some(41));
        assert_eq!(alarm.alarm_type, AlarmType::NodeFailover);
        let metadata = alarm.metadata.clone().expect("metadata");
        assert_eq!(metadata["node_id"], 2, "closes when the node recovers");
        assert_eq!(metadata["pinned_node_ids"], serde_json::json!([2]));
    }

    #[test]
    fn the_failover_alarm_says_which_environments_were_redeployed_and_which_were_not() {
        let summary = FailoverSummary {
            redeployed: vec!["shop/staging".to_string()],
            blocked: vec!["shop/production".to_string()],
            restored: Vec::new(),
            under_replicated: Vec::new(),
        };
        let (title, message) = failover_alarm_text(2, "worker-2", 300, true, &summary);
        assert_eq!(
            title,
            "Node 'worker-2' failed over; 1 environment(s) could not be redeployed"
        );
        assert!(
            message.contains("Redeploying to healthy nodes: shop/staging."),
            "{message}"
        );
        assert!(message.contains("Could not redeploy"), "{message}");
        assert!(message.contains("shop/production."), "{message}");
        assert!(
            !message.contains("shop/production are being redeployed"),
            "{message}"
        );
    }

    #[test]
    fn a_failover_that_moved_nothing_does_not_claim_a_redeploy() {
        let (title, message) =
            failover_alarm_text(2, "worker-2", 300, true, &FailoverSummary::default());
        assert_eq!(title, "Failing over workloads from node 'worker-2'");
        assert!(!message.contains("Redeploying"), "{message}");
        assert!(
            message.contains("No environment depended on it alone"),
            "{message}"
        );
    }

    #[test]
    fn an_incomplete_failover_says_so_and_lists_what_it_did() {
        let summary = FailoverSummary {
            redeployed: vec!["shop/staging".to_string()],
            blocked: Vec::new(),
            restored: Vec::new(),
            under_replicated: Vec::new(),
        };
        let (title, message) = failover_alarm_text(2, "worker-2", 300, false, &summary);
        assert_eq!(title, "Failover from node 'worker-2' is incomplete");
        assert!(message.contains("shop/staging"), "{message}");
        assert!(message.contains("retries every minute"), "{message}");
    }

    /// An environment whose lost replicas cannot be re-created keeps
    /// serving short of its replica count; the alarm says so and how to fix
    /// it, instead of reporting that nothing depended on the node.
    #[test]
    fn the_failover_alarm_names_environments_left_below_their_replica_count() {
        let summary = FailoverSummary {
            under_replicated: vec!["project 3/environment 9".to_string()],
            ..FailoverSummary::default()
        };
        let (title, message) = failover_alarm_text(2, "worker-2", 300, true, &summary);
        assert_eq!(
            title,
            "Node 'worker-2' failed over; 1 environment(s) are below their replica count"
        );
        assert!(message.contains("below their replica count"), "{message}");
        assert!(message.contains("Deploy them again"), "{message}");
        assert!(message.contains("project 3/environment 9."), "{message}");
        assert!(
            !message.contains("No environment depended on it alone"),
            "{message}"
        );
    }

    #[test]
    fn an_environment_below_its_replica_count_gets_its_own_alarm() {
        let short = UnderReplicated {
            project_id: 3,
            environment_id: 9,
            deployment_id: 61,
            lost: 1,
            reason: "it records no Git repository, image reference or uploaded source bundle"
                .to_string(),
            serving: ReplicaServing::Serving { replicas: 1 },
        };
        let alarm = under_replicated_alarm(&short, 2, "worker-2");
        assert_eq!(
            alarm.title,
            "project 3/environment 9 is below its replica count after node 'worker-2' failed"
        );
        assert!(
            alarm.message.contains("1 replica(s) of deployment 61"),
            "{}",
            alarm.message
        );
        assert!(
            alarm.message.contains("records no Git repository"),
            "{}",
            alarm.message
        );
        assert!(
            alarm
                .message
                .contains("still serving from 1 replica(s) on nodes that are online"),
            "{}",
            alarm.message
        );
        assert!(
            alarm
                .message
                .contains("Deploy project 3/environment 9 again"),
            "{}",
            alarm.message
        );
        assert_eq!(alarm.project_id, Some(3));
        assert_eq!(alarm.environment_id, Some(9));
        assert_eq!(alarm.deployment_id, Some(61));
        assert_eq!(alarm.alarm_type, AlarmType::NodeFailover);
        // The node's recovery closes alarms by `metadata.node_id`; this one
        // stays open until the replica count is back.
        let metadata = alarm.metadata.clone().expect("metadata");
        assert_eq!(metadata["failed_node_id"], 2);
        assert!(metadata.get("node_id").is_none(), "{metadata}");
        assert_eq!(metadata["serving"], "yes");
        assert_eq!(metadata["serving_replicas"], 1);
    }

    /// When the other replicas' nodes are down too, the alarm says the
    /// deployment is not serving, in its title and its message.
    #[test]
    fn an_environment_with_no_replica_online_is_alarmed_as_not_serving() {
        let short = UnderReplicated {
            project_id: 3,
            environment_id: 9,
            deployment_id: 61,
            lost: 1,
            reason: "it records no Git repository".to_string(),
            serving: ReplicaServing::NotServing,
        };
        let alarm = under_replicated_alarm(&short, 2, "worker-2");
        assert_eq!(
            alarm.title,
            "project 3/environment 9 is not serving after node 'worker-2' failed"
        );
        assert!(
            alarm.message.contains("It is NOT serving"),
            "{}",
            alarm.message
        );
        assert!(
            !alarm.message.contains("still serving"),
            "{}",
            alarm.message
        );
        let metadata = alarm.metadata.clone().expect("metadata");
        assert_eq!(metadata["serving"], "no");
        assert_eq!(metadata["serving_replicas"], 0);

        let unchecked = under_replicated_alarm(
            &UnderReplicated {
                serving: ReplicaServing::Unchecked,
                ..short
            },
            2,
            "worker-2",
        );
        assert!(
            unchecked.title.contains("is below its replica count"),
            "{}",
            unchecked.title
        );
        assert!(
            unchecked.message.contains("could not be checked"),
            "{}",
            unchecked.message
        );
        let metadata = unchecked.metadata.clone().expect("metadata");
        assert_eq!(metadata["serving"], "unknown");
        assert!(metadata["serving_replicas"].is_null(), "{metadata}");
    }

    #[test]
    fn a_long_list_of_environments_is_cut_short() {
        let summary = FailoverSummary {
            redeployed: (0..13).map(|i| format!("p/e{i}")).collect(),
            blocked: Vec::new(),
            restored: Vec::new(),
            under_replicated: Vec::new(),
        };
        let (_, message) = failover_alarm_text(2, "worker-2", 300, true, &summary);
        assert!(message.contains("p/e9 and 3 more."), "{message}");
        assert!(!message.contains("p/e10"), "{message}");
    }
}
