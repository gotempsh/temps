// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit records for node, pairing, mesh and cluster-network writes.

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation};

/// A node reported a container platform different from the one on record.
///
/// Worth auditing rather than only logging: the field decides where images are
/// placed, it is supplied by the node itself, and a change means either an
/// operator repointed a daemon or something is impersonating the node. `from`
/// is `None` the first time a node reports one.
#[derive(Debug, Clone, Serialize)]
pub struct NodeArchitectureChangedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    pub from: Option<String>,
    pub to: String,
}

/// A node reported scheduling labels different from the stored ones.
///
/// Labels decide which environments may be placed on the node and are reported
/// by the node itself (ADR-091), so a change is either an operator running
/// `temps agent labels` on the worker or something else speaking as it.
#[derive(Debug, Clone, Serialize)]
pub struct NodeLabelsChangedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    /// Sorted by key; at most [`MAX_LABEL_CHANGES`].
    pub changes: Vec<NodeLabelChange>,
    /// Changed labels left out of `changes`.
    pub omitted: usize,
}

/// One label a node added, removed or changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeLabelChange {
    pub key: String,
    /// `None` when the node did not carry the label before.
    pub from: Option<String>,
    /// `None` when the node no longer carries the label.
    pub to: Option<String>,
}

/// Most label changes in one audit entry: a node carries at most this many
/// labels, and what a heartbeat reports is not validated.
pub const MAX_LABEL_CHANGES: usize = temps_core::node_labels::MAX_LABELS;

/// How `after` differs from `before`, bounded in entries and in text, and how
/// many changes were left out.
pub fn node_label_changes(
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> (Vec<NodeLabelChange>, usize) {
    let bounded = |text: &str| {
        text.chars()
            .take(temps_core::node_labels::MAX_VALUE_LEN)
            .collect::<String>()
    };
    let text = |value: &serde_json::Value| match value {
        serde_json::Value::String(value) => bounded(value),
        other => bounded(&other.to_string()),
    };
    let keys: std::collections::BTreeSet<&String> = [before, after]
        .into_iter()
        .filter_map(serde_json::Value::as_object)
        .flat_map(serde_json::Map::keys)
        .collect();
    let mut changed = keys
        .into_iter()
        .filter(|key| before.get(key.as_str()) != after.get(key.as_str()));
    let changes = changed
        .by_ref()
        .take(MAX_LABEL_CHANGES)
        .map(|key| NodeLabelChange {
            key: bounded(key),
            from: before.get(key.as_str()).map(text),
            to: after.get(key.as_str()).map(text),
        })
        .collect();
    (changes, changed.count())
}

/// Cluster DNS was turned on because a worker joined and no operator had
/// decided either way. A settings change no user made, so it is recorded with
/// the node that caused it.
#[derive(Debug, Clone, Serialize)]
pub struct ClusterDnsEnabledForWorkerAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodePublicIngressChangedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub enabled: bool,
}

/// ADR 058 D7: an operator checked whether a worker is reachable from the
/// internet (an outbound dial to its public address).
#[derive(Debug, Clone, Serialize)]
pub struct NodePublicIngressCheckedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub target: Option<String>,
    pub ok: bool,
}

/// ADR 058 D7: where a worker listens for public traffic and what DNS should
/// point at changed.
#[derive(Debug, Clone, Serialize)]
pub struct NodePublicIngressSettingsChangedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub enabled: bool,
    pub listen_address: Option<String>,
    pub http_port: u16,
    pub https_port: u16,
    pub public_address: Option<String>,
}

/// ADR-080 D7: how long a node keeps serving public traffic without the
/// control plane changed. `None` is the default lease.
#[derive(Debug, Clone, Serialize)]
pub struct NodePublicIngressLeaseChangedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    pub previous_lease_secs: Option<i32>,
    pub lease_secs: Option<i32>,
    /// The lease the node is granted now, the default included.
    pub effective_lease_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeBuildLimitsChangedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub limits: temps_deployer::build_protocol::BuildLimits,
}

/// An operator removed a node, or asked to and was refused after Temps had
/// already cleaned up containers on it. Container removal on the host is a
/// write even when the node row stays.
#[derive(Debug, Clone, Serialize)]
pub struct NodeRemovalAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    /// Whether the operator chose to remove the node even with containers
    /// Temps could not confirm are gone.
    pub force: bool,
    /// `removed`, `refused_unconfirmed_containers`, `refused_still_serving`,
    /// `cleanup_interrupted` (containers may already have been removed; the
    /// counts say how many), `cleanup_failed` or `failed`.
    pub outcome: String,
    /// Leftover containers removed from the host, or confirmed already gone.
    pub containers_confirmed_gone: usize,
    /// Containers that may still exist on the host. With `force` they are
    /// recorded as orphaned.
    pub containers_unconfirmed: usize,
    /// Placements whose `target_nodes` named the node and were rewritten
    /// without it, each with the target nodes left.
    pub placements_updated: Vec<String>,
    /// Environments still serving from the node when it was removed as gone
    /// (`force` on an unreachable node, ADR 057); they need a redeploy.
    /// Listed up to 20, then a line counting the serving containers.
    pub lost_environments: Vec<String>,
    /// Whether the removal was allowed to let go of serving containers:
    /// `force` on a node with no heartbeat for 90 seconds.
    pub node_unreachable: bool,
}

/// An operator drained a node: redeploys were queued elsewhere and the
/// node's other containers removed and retired.
#[derive(Debug, Clone, Serialize)]
pub struct NodeDrainAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    /// `draining`, or `incomplete` when some redeploys could not be queued.
    pub outcome: String,
    pub redeployed_environments: usize,
    pub retired_containers: usize,
    pub failed_redeploys: usize,
}

/// An operator turned on the cluster's WireGuard mesh from the API.
#[derive(Debug, Clone, Serialize)]
pub struct WireguardMeshEnabledAudit {
    pub context: AuditContext,
    pub cidr: String,
    pub listen_port: u16,
}

/// An operator turned the cluster's WireGuard mesh off. `cidr` and
/// `listen_port` are what it used, so the audit trail shows what was removed.
#[derive(Debug, Clone, Serialize)]
pub struct WireguardMeshDisabledAudit {
    pub context: AuditContext,
    pub cidr: Option<String>,
    pub listen_port: Option<u16>,
}

/// An operator started pairing a node the control plane will dial (ADR 048
/// D2b): whoever runs the returned command at that address joins the mesh.
/// Also recorded when a worker that joins outbound only starts its own
/// pairing with a join token (ADR 055); it has no endpoint.
#[derive(Debug, Clone, Serialize)]
pub struct NodePairingCreatedAudit {
    pub context: AuditContext,
    pub pairing_id: i32,
    pub name: String,
    pub node_endpoint: Option<String>,
}

/// A worker proved it is node `node_id` (its WireGuard key, name and current
/// agent credential) and started joining the same control plane again, which
/// updates that node in place when it registers (ADR 060).
#[derive(Debug, Clone, Serialize)]
pub struct NodeRejoinStartedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub name: String,
    pub mesh_address: String,
}

/// An operator cancelled a pending node pairing.
#[derive(Debug, Clone, Serialize)]
pub struct NodePairingCancelledAudit {
    pub context: AuditContext,
    pub pairing_id: i32,
    pub name: String,
}

/// An operator made a mesh member the hub, or removed it (ADR 048 D4).
#[derive(Debug, Clone, Serialize)]
pub struct WireguardMeshHubChangedAudit {
    pub context: AuditContext,
    /// `none`, `control-plane` or `node <id>`.
    pub hub: String,
}

/// The cluster compute pool changed (ADR 056); never-applied allocations
/// moved to the new pool.
#[derive(Debug, Clone, Serialize)]
pub struct ClusterComputePoolChangedAudit {
    pub context: AuditContext,
    /// `<pool>/<per-node prefix>` before and after.
    pub from: String,
    pub to: String,
    /// `<node>: <old subnet> -> <new subnet>` per moved allocation.
    pub reassigned: Vec<String>,
}

/// An operator changed the cluster's overlay network name (ADR 059).
#[derive(Debug, Clone, Serialize)]
pub struct ClusterOverlayNetworkNameChangedAudit {
    pub context: AuditContext,
    pub from: String,
    pub to: String,
}

/// An operator gave the cluster a new VXLAN network ID (ADR 062).
#[derive(Debug, Clone, Serialize)]
pub struct ClusterNetworkIdChangedAudit {
    pub context: AuditContext,
    pub from: u32,
    pub to: u32,
}

/// An operator confirmed the cluster compute pool for the first time
/// (ADR 056), whether or not they changed it.
#[derive(Debug, Clone, Serialize)]
pub struct ClusterComputePoolConfirmedAudit {
    pub context: AuditContext,
    /// `<pool>/<per-node prefix>` as confirmed.
    pub pool: String,
}

/// An operator started adding a server over SSH (ADR 048 D2c). The
/// credentials are not recorded; the host key they confirmed is.
#[derive(Debug, Clone, Serialize)]
pub struct NodeSshEnrollmentStartedAudit {
    pub context: AuditContext,
    pub enrollment_id: i32,
    pub pairing_id: i32,
    pub name: String,
    pub ssh_address: String,
    pub ssh_user: String,
    pub auth_method: String,
    pub host_key_fingerprint: String,
}

/// A server added over SSH joined and its agent runs. Recorded when the
/// background enrollment ends, with the context (user, IP, user agent) of
/// the operator who started it.
#[derive(Debug, Clone, Serialize)]
pub struct NodeSshEnrollmentSucceededAudit {
    pub context: AuditContext,
    pub enrollment_id: i32,
    pub pairing_id: i32,
    pub name: String,
    pub ssh_address: String,
    /// The node the server registered as.
    pub node_id: Option<i32>,
    /// `service` or `detached`.
    pub agent_mode: String,
}

/// Adding a server over SSH failed. Recorded when the background enrollment
/// ends, with the context of the operator who started it.
#[derive(Debug, Clone, Serialize)]
pub struct NodeSshEnrollmentFailedAudit {
    pub context: AuditContext,
    pub enrollment_id: i32,
    pub pairing_id: i32,
    pub name: String,
    pub ssh_address: String,
    /// The step it was on when it failed.
    pub step: String,
    /// Why it failed, as the enrollment shows it (secrets already masked).
    pub error: String,
}

/// An operator read a server's SSH host key (`POST /nodes/ssh/host-key`).
/// Not a write, but it opens a connection from the control plane to an
/// address the caller chooses, so every attempt is recorded, whatever its
/// outcome. Never carries credentials: reading a host key takes none.
#[derive(Debug, Clone, Serialize)]
pub struct NodeSshHostKeyProbedAudit {
    pub context: AuditContext,
    /// The host as the operator typed it.
    pub host: String,
    pub port: u16,
    /// `ip:port` it resolved to, when it did.
    pub address: Option<String>,
    /// `host_key_read`, `refused_target` (invalid or not allowed),
    /// `unreachable` (no SSH server answered) or `error`.
    pub outcome: String,
    /// The fingerprint read, when one was.
    pub fingerprint: Option<String>,
}

/// A node replaced the WireGuard mesh key it had registered.
///
/// Recorded rather than only logged: the key is what every mesh member
/// trusts as this node, it is supplied by the node itself, and a change
/// means either the agent re-keyed (a reinstall, a lost key file) or
/// something holding the node's token took its place on the mesh. Public
/// keys are not secret, so both are kept in full to compare with
/// `wg show` on the node. Not recorded on a node's first registration or
/// when only the endpoint moves.
#[derive(Debug, Clone, Serialize)]
pub struct NodeMeshKeyChangedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    pub old_public_key: String,
    pub new_public_key: String,
    pub old_endpoint: Option<String>,
    /// `None` for a node nobody dials (ADR 055).
    pub new_endpoint: Option<String>,
}

macro_rules! impl_audit_operation {
    ($type:ty, $op:expr) => {
        impl AuditOperation for $type {
            fn operation_type(&self) -> String {
                $op.to_string()
            }

            fn user_id(&self) -> Option<i32> {
                Some(self.context.user_id)
            }

            fn ip_address(&self) -> Option<String> {
                self.context.ip_address.clone()
            }

            fn user_agent(&self) -> &str {
                &self.context.user_agent
            }

            fn serialize(&self) -> temps_core::AuditResult<String> {
                temps_core::serialize_audit_operation(self)
            }
        }
    };
}

impl_audit_operation!(NodeArchitectureChangedAudit, "NODE_ARCHITECTURE_CHANGED");
impl_audit_operation!(NodeLabelsChangedAudit, "NODE_LABELS_CHANGED");
impl_audit_operation!(
    ClusterDnsEnabledForWorkerAudit,
    "CLUSTER_DNS_ENABLED_FOR_WORKER"
);
impl_audit_operation!(NodePublicIngressChangedAudit, "NODE_PUBLIC_INGRESS_CHANGED");
impl_audit_operation!(NodePublicIngressCheckedAudit, "NODE_PUBLIC_INGRESS_CHECKED");
impl_audit_operation!(
    NodePublicIngressSettingsChangedAudit,
    "NODE_PUBLIC_INGRESS_SETTINGS_CHANGED"
);
impl_audit_operation!(
    NodePublicIngressLeaseChangedAudit,
    "NODE_PUBLIC_INGRESS_LEASE_CHANGED"
);
impl_audit_operation!(NodeBuildLimitsChangedAudit, "NODE_BUILD_LIMITS_CHANGED");
impl_audit_operation!(NodeRemovalAudit, "NODE_REMOVAL");
impl_audit_operation!(NodeDrainAudit, "NODE_DRAIN");
impl_audit_operation!(WireguardMeshEnabledAudit, "WIREGUARD_MESH_ENABLED");
impl_audit_operation!(WireguardMeshDisabledAudit, "WIREGUARD_MESH_DISABLED");
impl_audit_operation!(NodePairingCreatedAudit, "NODE_PAIRING_CREATED");
impl_audit_operation!(NodeRejoinStartedAudit, "NODE_REJOIN_STARTED");
impl_audit_operation!(NodePairingCancelledAudit, "NODE_PAIRING_CANCELLED");
impl_audit_operation!(WireguardMeshHubChangedAudit, "WIREGUARD_MESH_HUB_CHANGED");
impl_audit_operation!(
    ClusterComputePoolChangedAudit,
    "CLUSTER_COMPUTE_POOL_CHANGED"
);
impl_audit_operation!(
    ClusterOverlayNetworkNameChangedAudit,
    "CLUSTER_OVERLAY_NETWORK_NAME_CHANGED"
);
impl_audit_operation!(ClusterNetworkIdChangedAudit, "CLUSTER_NETWORK_ID_CHANGED");
impl_audit_operation!(
    ClusterComputePoolConfirmedAudit,
    "CLUSTER_COMPUTE_POOL_CONFIRMED"
);
impl_audit_operation!(NodeSshEnrollmentStartedAudit, "NODE_SSH_ENROLLMENT_STARTED");
impl_audit_operation!(
    NodeSshEnrollmentSucceededAudit,
    "NODE_SSH_ENROLLMENT_SUCCEEDED"
);
impl_audit_operation!(NodeSshEnrollmentFailedAudit, "NODE_SSH_ENROLLMENT_FAILED");
impl_audit_operation!(NodeSshHostKeyProbedAudit, "NODE_SSH_HOST_KEY_PROBED");
impl_audit_operation!(NodeMeshKeyChangedAudit, "NODE_MESH_KEY_CHANGED");

#[cfg(test)]
mod node_audit_tests {
    use super::*;

    fn context() -> AuditContext {
        AuditContext {
            user_id: 3,
            ip_address: None,
            user_agent: "temps-api".to_string(),
        }
    }

    /// Node removal records who removed which node, whether they forced it,
    /// and what happened to the containers on the host.
    #[test]
    fn node_removal_audit_records_force_outcome_and_containers() {
        let audit = NodeRemovalAudit {
            context: context(),
            node_id: 7,
            node_name: "worker-a".to_string(),
            force: true,
            outcome: "removed".to_string(),
            containers_confirmed_gone: 4,
            containers_unconfirmed: 2,
            placements_updated: vec![
                "environment 'production' (id 4) of project 'shop' now targets [0, 1]".to_string(),
            ],
            lost_environments: vec!["environment 'prod' of project 'api'".to_string()],
            node_unreachable: true,
        };
        assert_eq!(audit.operation_type(), "NODE_REMOVAL");
        assert_eq!(AuditOperation::user_id(&audit), Some(3));
        let json: serde_json::Value =
            serde_json::from_str(&AuditOperation::serialize(&audit).unwrap()).unwrap();
        assert_eq!(json["node_id"], 7);
        assert_eq!(json["force"], true);
        assert_eq!(json["outcome"], "removed");
        assert_eq!(json["containers_confirmed_gone"], 4);
        assert_eq!(json["containers_unconfirmed"], 2);
        assert_eq!(
            json["placements_updated"][0],
            "environment 'production' (id 4) of project 'shop' now targets [0, 1]"
        );
        assert_eq!(
            json["lost_environments"][0],
            "environment 'prod' of project 'api'"
        );
        assert_eq!(json["node_unreachable"], true);
    }

    #[test]
    fn node_drain_audit_records_what_moved() {
        let audit = NodeDrainAudit {
            context: context(),
            node_id: 7,
            node_name: "worker-a".to_string(),
            outcome: "incomplete".to_string(),
            redeployed_environments: 2,
            retired_containers: 5,
            failed_redeploys: 1,
        };
        assert_eq!(audit.operation_type(), "NODE_DRAIN");
        let json: serde_json::Value =
            serde_json::from_str(&AuditOperation::serialize(&audit).unwrap()).unwrap();
        assert_eq!(json["outcome"], "incomplete");
        assert_eq!(json["redeployed_environments"], 2);
        assert_eq!(json["retired_containers"], 5);
        assert_eq!(json["failed_redeploys"], 1);
    }
}

/// An admin changed an environment's `workload_mode` (ADR-055 Phase 5).
/// Moving back to `legacy` is the rollback, so both values are recorded.
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentWorkloadModeChangedAudit {
    pub context: AuditContext,
    pub environment_id: i32,
    pub previous_mode: String,
    pub workload_mode: String,
}

impl_audit_operation!(
    EnvironmentWorkloadModeChangedAudit,
    "ENVIRONMENT_WORKLOAD_MODE_CHANGED"
);

/// An admin changed the isolation an environment's plane-run deployments
/// request (ADR-055 Phase 10). `process` is the rollback.
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentWorkloadIsolationChangedAudit {
    pub context: AuditContext,
    pub environment_id: i32,
    pub previous_isolation: String,
    pub workload_isolation: String,
}

impl_audit_operation!(
    EnvironmentWorkloadIsolationChangedAudit,
    "ENVIRONMENT_WORKLOAD_ISOLATION_CHANGED"
);

/// An admin changed a node's resource policy or system reserve (node 0 is
/// the control plane).
#[derive(Debug, Clone, Serialize)]
pub struct NodeResourcesChangedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub previous_resource_policy: String,
    pub resource_policy: String,
    pub previous_system_reserved: temps_entities::node_resource_settings::SystemReserved,
    pub system_reserved: temps_entities::node_resource_settings::SystemReserved,
    /// The reservation was put back to the default (`reset_system_reserved`).
    pub system_reserved_reset: bool,
}

impl_audit_operation!(NodeResourcesChangedAudit, "NODE_RESOURCES_CHANGED");

/// An admin created a volume for an environment (ADR-055 Phase 9).
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentVolumeCreatedAudit {
    pub context: AuditContext,
    pub environment_id: i32,
    pub volume_id: i64,
    pub name: String,
    pub size_mb: Option<u64>,
    pub retain_on_delete: bool,
}

impl_audit_operation!(EnvironmentVolumeCreatedAudit, "ENVIRONMENT_VOLUME_CREATED");

/// An admin attached (`mount_path` set) or detached (`None`) an
/// environment's volume.
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentVolumeAttachmentChangedAudit {
    pub context: AuditContext,
    pub environment_id: i32,
    pub volume_id: i64,
    pub name: String,
    pub mount_path: Option<String>,
    pub read_only: bool,
}

impl_audit_operation!(
    EnvironmentVolumeAttachmentChangedAudit,
    "ENVIRONMENT_VOLUME_ATTACHMENT_CHANGED"
);

/// An admin deleted an environment's volume, and whether its data went
/// with it.
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentVolumeDeletedAudit {
    pub context: AuditContext,
    pub environment_id: i32,
    pub volume_id: i64,
    pub name: String,
    pub backing_removed: bool,
    pub backing_kept_reason: Option<String>,
}

impl_audit_operation!(EnvironmentVolumeDeletedAudit, "ENVIRONMENT_VOLUME_DELETED");

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn label_changes_name_what_was_added_removed_and_changed() {
        let (changes, omitted) = node_label_changes(
            &json!({ "gpu": "true", "region": "eu", "zone": "a" }),
            &json!({ "region": "us", "temps.sh/role": "dedicated", "zone": "a" }),
        );
        let change = |key: &str, from: Option<&str>, to: Option<&str>| NodeLabelChange {
            key: key.to_string(),
            from: from.map(str::to_string),
            to: to.map(str::to_string),
        };
        assert_eq!(
            changes,
            [
                change("gpu", Some("true"), None),
                change("region", Some("eu"), Some("us")),
                change("temps.sh/role", None, Some("dedicated")),
            ]
        );
        assert_eq!(omitted, 0);
    }

    #[test]
    fn unchanged_labels_and_labels_that_are_not_an_object_are_no_change() {
        let labels = json!({ "region": "eu" });
        assert!(node_label_changes(&labels, &labels).0.is_empty());
        assert!(node_label_changes(&json!({}), &json!("x")).0.is_empty());
        assert!(node_label_changes(&json!(null), &json!([1])).0.is_empty());
    }

    /// Heartbeat labels are not validated, so the entry is bounded instead.
    #[test]
    fn label_changes_are_bounded() {
        let many: serde_json::Map<String, serde_json::Value> = (0..1_000)
            .map(|i| {
                (
                    format!("{i:04}{}", "k".repeat(1_000)),
                    json!("v".repeat(1_000)),
                )
            })
            .collect();
        let (changes, omitted) = node_label_changes(&json!({}), &many.into());
        assert_eq!(changes.len(), MAX_LABEL_CHANGES);
        assert_eq!(omitted, 1_000 - MAX_LABEL_CHANGES);
        assert!(changes.iter().all(|change| change.key.chars().count()
            <= temps_core::node_labels::MAX_VALUE_LEN
            && change
                .to
                .as_ref()
                .is_some_and(|to| to.chars().count() <= temps_core::node_labels::MAX_VALUE_LEN)));
    }
}
