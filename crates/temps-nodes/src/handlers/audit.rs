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

/// A worker's host policy file changed (ADR-135 §9): what the node refuses
/// whatever the API is asked is now different. Carries the names in full;
/// the policy holds no secrets.
#[derive(Debug, Clone, Serialize)]
pub struct NodeHostPolicyChangedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    pub current: temps_host_policy::HostPolicyAdvertisement,
    #[serde(flatten)]
    pub changes: temps_host_policy::HostPolicyDiff,
}

/// The control plane's own host policy file changed since the policy last
/// recorded for it (ADR-135 §9). Written at startup; `current` is what this
/// process refuses from now on.
#[derive(Debug, Clone, Serialize)]
pub struct ControlPlaneHostPolicyChangedAudit {
    pub context: AuditContext,
    pub node: String,
    pub current: temps_host_policy::HostPolicyAdvertisement,
    #[serde(flatten)]
    pub changes: temps_host_policy::HostPolicyDiff,
}

/// The audit actor of a change no user made: the server reading its own file.
pub const CONTROL_PLANE_HOST_POLICY_AGENT: &str = "temps-serve/host-policy";
/// Operation type of [`NodeHostPolicyChangedAudit`].
pub const NODE_HOST_POLICY_CHANGED: &str = "NODE_HOST_POLICY_CHANGED";
/// Operation type of [`ControlPlaneHostPolicyChangedAudit`]. Also how the
/// policy last recorded for the control plane is found again.
pub const CONTROL_PLANE_HOST_POLICY_CHANGED: &str = "CONTROL_PLANE_HOST_POLICY_CHANGED";

/// A node asked for other scheduling labels than the ones it has (ADR-124).
///
/// Nothing changes until an operator approves them. Either someone ran
/// `temps agent labels` on the worker, or something else speaks as it.
#[derive(Debug, Clone, Serialize)]
pub struct NodeLabelsRequestedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    /// Sorted by key; at most [`crate::services::node_label_changes::MAX_LABEL_CHANGES`].
    pub changes: Vec<crate::services::node_label_changes::NodeLabelChange>,
    /// Changed labels left out of `changes`.
    pub omitted: usize,
}

/// An operator gave a node the scheduling labels it asked for (ADR-124). They
/// decide which environments may be placed on it.
#[derive(Debug, Clone, Serialize)]
pub struct NodeLabelsChangedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    /// Sorted by key; at most [`crate::services::node_label_changes::MAX_LABEL_CHANGES`].
    pub changes: Vec<crate::services::node_label_changes::NodeLabelChange>,
    /// Changed labels left out of `changes`.
    pub omitted: usize,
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
    /// Cluster members retired with the node (F-node-8), each with whether
    /// its cluster's monitor dropped it.
    #[serde(default)]
    pub retired_members: Vec<String>,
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

/// An operator ended a node's drain, so it may run deployments again.
#[derive(Debug, Clone, Serialize)]
pub struct NodeUndrainAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    /// The node's status after the change: `active`, or `offline` for a node
    /// that cannot be reached.
    pub status: String,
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

/// A node registered with the control plane: a new one, or one registering
/// again under the name it already holds. From here on it can be given
/// workloads and their configuration, so it is recorded even though no user
/// made the request (a holder of an enrollment token did). It names the node
/// and never the token.
#[derive(Debug, Clone, Serialize)]
pub struct NodeRegisteredAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub name: String,
    pub role: String,
    pub address: String,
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
/// An event no user caused, such as a machine reporting the file it read at
/// startup: recorded with no actor. `audit_logs.user_id` references a user,
/// so an invented one (`0`) would make the insert fail and the event vanish.
macro_rules! impl_system_audit_operation {
    ($type:ty, $op:expr) => {
        impl AuditOperation for $type {
            fn operation_type(&self) -> String {
                $op.to_string()
            }

            fn user_id(&self) -> Option<i32> {
                None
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

impl_system_audit_operation!(NodeHostPolicyChangedAudit, NODE_HOST_POLICY_CHANGED);
impl_system_audit_operation!(
    ControlPlaneHostPolicyChangedAudit,
    CONTROL_PLANE_HOST_POLICY_CHANGED
);
impl_audit_operation!(NodeLabelsRequestedAudit, "NODE_LABELS_REQUESTED");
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
impl_audit_operation!(NodeUndrainAudit, "NODE_UNDRAIN");
impl_audit_operation!(WireguardMeshEnabledAudit, "WIREGUARD_MESH_ENABLED");
impl_audit_operation!(WireguardMeshDisabledAudit, "WIREGUARD_MESH_DISABLED");
impl_audit_operation!(
    NodeRegisteredAudit,
    temps_core::security_events::NODE_REGISTERED_OPERATION
);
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
            retired_members: vec![
                "member 'orders-node-2' of service 'orders' (id 4), dropped from its cluster's \
                 monitor"
                    .to_string(),
            ],
        };
        assert_eq!(audit.operation_type(), "NODE_REMOVAL");
        assert_eq!(AuditOperation::user_id(&audit), Some(3));
        let json: serde_json::Value =
            serde_json::from_str(&AuditOperation::serialize(&audit).unwrap()).unwrap();
        assert_eq!(json["node_id"], 7);
        assert_eq!(json["force"], true);
        assert_eq!(json["outcome"], "removed");
        assert!(json["retired_members"][0]
            .as_str()
            .is_some_and(|line| line.contains("orders-node-2")));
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
mod host_policy_audit_tests {
    use super::*;

    fn context() -> AuditContext {
        AuditContext {
            user_id: 0,
            ip_address: None,
            user_agent: CONTROL_PLANE_HOST_POLICY_AGENT.to_string(),
        }
    }

    /// No user changed a host policy file, and `audit_logs.user_id` is a
    /// foreign key: both events are written with no actor, never user `0`.
    #[test]
    fn host_policy_changes_are_recorded_without_an_actor() {
        let node = NodeHostPolicyChangedAudit {
            context: context(),
            node_id: 4,
            node_name: "worker-1".to_string(),
            current: Default::default(),
            changes: Default::default(),
        };
        let control_plane = ControlPlaneHostPolicyChangedAudit {
            context: context(),
            node: "control-plane".to_string(),
            current: Default::default(),
            changes: Default::default(),
        };
        assert_eq!(node.user_id(), None);
        assert_eq!(control_plane.user_id(), None);
        assert_eq!(node.operation_type(), NODE_HOST_POLICY_CHANGED);
        assert_eq!(
            control_plane.operation_type(),
            CONTROL_PLANE_HOST_POLICY_CHANGED
        );
    }
}
