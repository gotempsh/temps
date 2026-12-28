// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Node Registration Handlers
//!
//! Internal API endpoints for worker nodes to register with the control plane
//! and send heartbeats. These endpoints use token-based authentication
//! (not the regular user auth) — the node presents the registration token
//! which is verified against the hashed token stored in the nodes table.

use std::sync::Arc;
use temps_core::crypto::constant_time_eq;
use temps_core::crypto::sha256_hex;

use axum::{
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{delete, get, post, put},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_auth::{permission_guard, require_sensitive_action, RequireAuth};
use temps_config::ConfigService;
use tracing::{error, info, warn};
use utoipa::{OpenApi, ToSchema};

use crate::handlers::audit::{
    NodeArchitectureChangedAudit, NodeLabelsRequestedAudit, NodePublicIngressChangedAudit,
    NodeRemovalAudit, NodeUndrainAudit,
};
use crate::handlers::types::NodeAdminState;
use crate::services::cluster_dns::{
    InternalProxyState, InternalRedirectState, InternalRoutingMode,
};
pub use crate::services::edge_routes::{EdgeCertBundle, EdgeCertificates, EdgeRouteEntry};
use crate::services::edge_routes::{EdgeRouteError, EdgeRouteService};
use crate::services::node_service::{
    node_address_host, HeartbeatRequest, NodeContainerRecord, NodeError, NodePlacementReference,
    NodeService, RegisterNodeRequest, RegistrationContext, ServingContainers,
};
pub use crate::services::standalone_address_queue::StandaloneAddressQueue;
use crate::services::CONTROL_PLANE_NODE_ID;
use temps_config::AppSettings;
use temps_core::detached_write::run_to_completion;
use temps_core::problemdetails::{self, Problem};
use temps_core::SensitiveAction;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use temps_deployer::ContainerDeployer;

/// App state for node registration handlers
pub struct NodeAppState {
    pub node_service: Arc<NodeService>,
    pub db: Arc<temps_database::DbConnection>,
    pub config_service: Arc<ConfigService>,
    pub encryption_service: Arc<temps_core::EncryptionService>,
    /// Anonymous product telemetry reporter (worker_node_joined event).
    pub telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
    /// Per-IP + global rate limiter for the registration endpoint
    /// (ADR-020 WS-1.3 / enroll-3).
    pub rate_limiter: Arc<RegistrationRateLimiter>,
    /// Its own window for `/internal/nodes/plane-identity` (ADR 060): it
    /// serves only public data, and one `temps join` asks it before it
    /// registers, so sharing the registration window would spend that
    /// window twice per join and rate-limit workers behind one NAT.
    pub plane_identity_rate_limiter: Arc<RegistrationRateLimiter>,
    /// Short-lived, single-use node enrollment tokens (ADR-020 WS-1.1).
    pub enrollment_token_service: Arc<temps_config::EnrollmentTokenService>,
    /// Alarm pipeline — used to resolve the node-offline alarm when a node
    /// recovers (offline->active on heartbeat). Optional: absent if
    /// `AlarmService` wasn't available when this state was built.
    pub alarm_service: Option<Arc<temps_monitoring::alarm_service::AlarmService>>,
    /// Audit trail. A node's reported architecture decides where images are
    /// placed, so a change to it is recorded like any other write.
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    /// Where each heartbeat's CPU/memory/disk reading and its disk health
    /// (software RAID and drive SMART, #1618) are stored as `node.*` time
    /// series, so a worker is charted and alerted on exactly like the
    /// control plane. `None` when metrics collection is not wired up; the
    /// heartbeat itself is unaffected.
    pub metrics_store: Option<Arc<dyn temps_metrics::MetricsStore>>,
    /// Moves the record and stored address of a standalone managed service
    /// whose container a heartbeat reports on another overlay address, and
    /// alarms, in the background. `None` when the providers plugin is not
    /// loaded in this process; cluster members are still followed.
    pub service_address_follower: Option<Arc<StandaloneAddressQueue>>,
}

/// Fixed-window rate limiter for the public node-registration endpoint
/// (ADR-020 WS-1.3 / enroll-3). `/internal/nodes/register` is reachable by
/// anyone who can route to the control plane, so we cap attempts per source IP
/// and globally to blunt enrollment DoS and slow brute-force against the join
/// token. In-memory and best-effort — a restart resets the windows.
#[derive(Default)]
pub struct RegistrationRateLimiter {
    inner: std::sync::Mutex<RateLimitState>,
}

#[derive(Default)]
struct RateLimitState {
    per_ip: std::collections::HashMap<std::net::IpAddr, (std::time::Instant, u32)>,
    global: Option<(std::time::Instant, u32)>,
}

impl RegistrationRateLimiter {
    const WINDOW_SECS: u64 = 60;
    const PER_IP_MAX: u32 = 10;
    const GLOBAL_MAX: u32 = 100;

    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `Ok(())` if the attempt is allowed (and records it), or
    /// `Err(retry_after_secs)` if the per-IP or global window is exhausted.
    pub fn check(&self, ip: std::net::IpAddr) -> Result<(), u64> {
        let now = std::time::Instant::now();
        let window = std::time::Duration::from_secs(Self::WINDOW_SECS);
        let mut st = self.inner.lock().unwrap_or_else(|p| p.into_inner());

        // Global window — copy values out so we don't hold overlapping borrows.
        let (mut g_start, mut g_count) = st.global.unwrap_or((now, 0));
        if now.duration_since(g_start) >= window {
            g_start = now;
            g_count = 0;
        }
        if g_count >= Self::GLOBAL_MAX {
            return Err(
                Self::WINDOW_SECS.saturating_sub(now.duration_since(g_start).as_secs()) + 1,
            );
        }

        // Per-IP window.
        let (mut i_start, mut i_count) = st.per_ip.get(&ip).copied().unwrap_or((now, 0));
        if now.duration_since(i_start) >= window {
            i_start = now;
            i_count = 0;
        }
        if i_count >= Self::PER_IP_MAX {
            return Err(
                Self::WINDOW_SECS.saturating_sub(now.duration_since(i_start).as_secs()) + 1,
            );
        }

        // Both windows have headroom — record the attempt.
        st.global = Some((g_start, g_count + 1));
        st.per_ip.insert(ip, (i_start, i_count + 1));

        // Opportunistic prune so the map can't grow unbounded.
        if st.per_ip.len() > 4096 {
            st.per_ip
                .retain(|_, (t, _)| now.duration_since(*t) < window);
        }
        Ok(())
    }
}

#[derive(Deserialize, ToSchema)]
pub struct RegisterNodeApiRequest {
    /// Unique name for this node
    pub name: String,
    /// Registration token (plaintext, will be hashed before storage)
    pub token: String,
    /// Join token to authorize this registration (must match the token generated in Settings)
    pub join_token: Option<String>,
    /// Node's reachable address (e.g., "10.100.0.2" or "192.168.1.50")
    pub address: String,
    /// Private/WireGuard address for inter-node communication
    pub private_address: String,
    /// Public endpoint for WireGuard (e.g., "203.0.113.1:51820")
    pub public_endpoint: Option<String>,
    /// WireGuard public key
    pub wg_public_key: Option<String>,
    /// Node role (default: "worker")
    pub role: Option<String>,
    /// Labels for scheduling (e.g., {"region": "us-east", "gpu": "true"})
    pub labels: Option<serde_json::Value>,
    /// X25519 public key for ECIES certificate encryption (base64-encoded, edge nodes only)
    pub edge_public_key: Option<String>,
    /// Container platform of this node's Docker daemon (`linux/amd64`,
    /// `linux/arm64`). Optional: agents older than multi-arch support omit it
    /// and the value is learned from the first heartbeat instead.
    pub architecture: Option<String>,
    /// The node's *current* token, supplied to prove possession when
    /// re-registering (changing the identity of) a node that already exists.
    /// Optional; only needed to rebind a still-live node. (ADR-020 WS-1.2.)
    pub prior_token: Option<String>,
    /// Node-generated certificate signing request (PEM) for multi-node mTLS
    /// (ADR-020 WS-2.1). When present, the control plane signs it with the
    /// cluster CA and returns the leaf + CA cert. Optional — token-only nodes
    /// (legacy / edge) still register without one.
    pub csr_pem: Option<String>,
    /// IPv4 ranges this machine already uses (ADR 056), so its overlay
    /// allocation avoids them. Absent from older CLIs.
    #[serde(default)]
    pub occupied_ranges: Option<Vec<OccupiedRangeReport>>,
    /// The overlay network name this node uses instead of the cluster's
    /// (ADR 059). `temps join` sends one when the host already has a network
    /// of the cluster's name it does not own. Absent keeps the node's current
    /// name; older CLIs never send it.
    #[serde(default)]
    pub overlay_network_name: Option<String>,
}

/// One IPv4 range a node already uses outside Temps (ADR 056).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OccupiedRangeReport {
    /// IPv4 network, e.g. `172.20.0.0/16`.
    pub cidr: String,
    /// `route` (a host route) or `docker` (a Docker network's subnet).
    pub source: String,
    /// Device name for a route, network name for a Docker network.
    pub name: String,
}

/// Cross-node overlay state reported by the agent (ADR 056).
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct OverlayHeartbeat {
    /// `ready` or `unavailable`.
    pub status: String,
    /// The allocation the agent applied (when `ready`) or tried to.
    pub compute_cidr: Option<String>,
    /// Why the overlay is unavailable, with the fix.
    pub last_error: Option<String>,
}

/// Validate reported occupied ranges: malformed entries are dropped (and
/// logged) rather than failing the heartbeat that carries them, and the rest
/// is normalized and capped by `temps_network::occupied::normalize`.
fn occupied_ranges_from_report(
    node_id: Option<i32>,
    reports: Vec<OccupiedRangeReport>,
) -> Vec<temps_network::occupied::OccupiedRange> {
    use temps_network::occupied::{OccupiedRange, OccupiedSource, MAX_OCCUPIED_RANGES};
    let mut dropped = 0usize;
    let ranges: Vec<OccupiedRange> = reports
        .into_iter()
        // A report far larger than what is stored is not worth parsing.
        .take(MAX_OCCUPIED_RANGES * 4)
        .filter_map(|report| {
            let source = match report.source.as_str() {
                "route" => OccupiedSource::Route,
                "docker" => OccupiedSource::Docker,
                _ => {
                    dropped += 1;
                    return None;
                }
            };
            match report.cidr.parse::<ipnet::Ipv4Net>() {
                Ok(cidr) => Some(OccupiedRange {
                    cidr,
                    source,
                    name: report.name,
                }),
                Err(_) => {
                    dropped += 1;
                    None
                }
            }
        })
        .collect();
    if dropped > 0 {
        warn!(
            ?node_id,
            dropped, "ignored malformed occupied ranges reported by a node"
        );
    }
    temps_network::occupied::normalize(ranges)
}

fn overlay_heartbeat_update(
    node_id: i32,
    overlay: OverlayHeartbeat,
) -> Option<crate::services::node_service::OverlayHeartbeatUpdate> {
    let ready = match overlay.status.as_str() {
        crate::services::node_service::OVERLAY_READY => true,
        crate::services::node_service::OVERLAY_UNAVAILABLE => false,
        other => {
            // Node-supplied: bounded and printable before it reaches a log.
            let status: String = other.chars().filter(|c| !c.is_control()).take(32).collect();
            warn!(node_id, %status, "ignoring an unknown overlay status");
            return None;
        }
    };
    Some(crate::services::node_service::OverlayHeartbeatUpdate {
        ready,
        compute_cidr: overlay
            .compute_cidr
            .and_then(|raw| raw.parse::<ipnet::Ipv4Net>().ok()),
        // Shown in the console and the CLI: no control characters (the
        // service caps the length).
        last_error: overlay.last_error.map(|error| {
            error
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect()
        }),
    })
}

#[derive(Serialize, ToSchema)]
pub struct RegisterNodeResponse {
    pub id: i32,
    pub name: String,
    pub status: String,
    pub message: String,
    /// Whether this node must serve mTLS and reject plaintext agent traffic.
    pub mtls_required: bool,
    /// The signed per-node leaf certificate (PEM) the agent serves as its TLS
    /// server cert. Present only when a `csr_pem` was supplied. (ADR-020 WS-2.1.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cert_pem: Option<String>,
    /// The cluster CA certificate (PEM) the node pins as its trust root.
    /// Present only when a `csr_pem` was supplied. (ADR-020 WS-2.1.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert_pem: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct HeartbeatApiRequest {
    /// Resource capacity/usage info as JSON (cpu_usage, memory_usage, etc.)
    pub capacity: Option<serde_json::Value>,
    /// The node's scheduling labels. Others than its own are only a request
    /// (ADR-124).
    pub labels: Option<serde_json::Value>,
    /// Container inventory for reconciliation (sent on first heartbeat after agent startup).
    /// Each entry has `container_id` and `container_name` of temps-managed containers.
    pub containers: Option<Vec<ContainerInventoryItem>>,
    /// Container platform of this node's Docker daemon (`linux/amd64`,
    /// `linux/arm64`), read from `docker info` by the agent. Absent from
    /// pre-multi-arch agents; the stored value is then left untouched.
    pub architecture: Option<String>,
    /// Per-node DNS resolver health (ADR-024), reported by agents new enough
    /// to have it. `None` means either an older agent binary, or a
    /// heartbeat that raced before the agent's network-sync loop first
    /// ran — a true single-host node with no `compute_cidr` allocation
    /// never touches cluster DNS and always reports `None` here, which is
    /// expected, not stale data. The stored columns are left untouched when
    /// `None`, same treatment as `architecture` above.
    pub dns_resolver: Option<DnsResolverHeartbeat>,
    /// Project slugs this node grants host Docker access to (ADR 045), read
    /// by the agent from its own `TEMPS_DOCKER_SOCKET_PROJECTS`.
    ///
    /// Advisory only: it tells the scheduler where a granted project *may* be
    /// placed. It can never cause a socket to be mounted — that decision is
    /// made by the executing process against its own environment. `None` from
    /// a pre-ADR-045 agent leaves the stored value untouched; an empty array
    /// clears it.
    pub docker_socket_projects: Option<Vec<String>>,
    pub public_ingress: Option<PublicIngressHeartbeat>,
    /// What the node runtime observed of the workload instances assigned to
    /// this node (ADR-055 §7), only those that changed since its last
    /// accepted heartbeat. Sent by agents that advertise the `state_stream`
    /// capability; absent from older agents. A report this control plane
    /// cannot read is dropped (and logged), never the heartbeat.
    #[serde(default, deserialize_with = "lenient_instance_reports")]
    #[schema(value_type = Option<Vec<Object>>)]
    pub instances: Option<Vec<temps_workload::stream::InstanceReport>>,
    /// Software RAID and drive SMART health read by the agent
    /// (`temps_metrics::collector::disk_health::DiskHealthReport`). Kept as raw
    /// JSON here and parsed after the heartbeat is recorded, so a malformed
    /// report from a mismatched agent version costs only the disk metrics,
    /// never the heartbeat that keeps the node online.
    #[schema(value_type = Option<Object>)]
    pub disk_health: Option<serde_json::Value>,
    /// Cross-node overlay state (ADR 056). `None` from older agents leaves the
    /// stored status untouched.
    #[serde(default)]
    pub overlay: Option<OverlayHeartbeat>,
    /// The node's occupied IPv4 ranges (ADR 056), sent when they change.
    #[serde(default)]
    pub occupied_ranges: Option<Vec<OccupiedRangeReport>>,
    /// Deployment ids with a container on this node created without the
    /// node's cluster resolver, so it cannot resolve `*.temps.local` until
    /// redeployed. Empty while cluster DNS is off; absent from older agents,
    /// which leaves the stored value untouched.
    #[serde(default)]
    pub deployments_without_resolver: Option<Vec<i64>>,
    /// The overlay address of each running Temps container on the node, sent
    /// when the set changes. Absent from older agents.
    #[serde(default)]
    pub overlay_addresses: Option<Vec<OverlayAddressReport>>,
    /// When the agent listed `overlay_addresses`, in its own order of
    /// observations. A retry of a heartbeat carries the stamp it was first
    /// sent with. Absent from older agents, whose reports are followed in
    /// arrival order.
    #[serde(default)]
    pub overlay_addresses_observed: Option<temps_service_protocol::ObservationStamp>,
    /// The VXLAN network ID this node's overlay follows (ADR 062): that of
    /// the last peer list it acted on. Absent from older agents, which run
    /// every overlay on 42.
    #[serde(default)]
    pub overlay_vxlan_vni: Option<u32>,
}

/// One running container's overlay address, from a heartbeat.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct OverlayAddressReport {
    pub container_name: String,
    pub ip: String,
}

/// Read `instances`, dropping entries this version cannot decode (a newer
/// agent's condition kind), so a heartbeat is never refused for them.
fn lenient_instance_reports<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<temps_workload::stream::InstanceReport>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<Vec<serde_json::Value>> = Option::deserialize(deserializer)?;
    Ok(raw.map(|entries| {
        entries
            .into_iter()
            .filter_map(|entry| match serde_json::from_value(entry) {
                Ok(report) => Some(report),
                Err(e) => {
                    warn!(
                        "dropped an instance report this control plane cannot read: {}",
                        e
                    );
                    None
                }
            })
            .collect()
    }))
}

/// A reported network ID outside VXLAN's 24 bits is dropped (and logged),
/// not stored: it is what the change gate reads.
fn reported_vxlan_vni(node_id: i32, reported: Option<u32>) -> Option<u32> {
    let vni = reported?;
    if vni == 0 || vni > temps_network::MAX_VXLAN_VNI {
        warn!(
            node_id,
            vni, "ignoring an out-of-range overlay VXLAN network ID"
        );
        return None;
    }
    Some(vni)
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PublicIngressHeartbeat {
    pub running: bool,
    pub last_error: Option<String>,
    pub certificate_count: i64,
    pub route_count: i64,
    pub unsupported_route_count: i64,
    #[serde(default)]
    pub unsupported_reasons: Vec<String>,
}

/// Wire DTO for [`HeartbeatApiRequest::dns_resolver`]. Mirrors
/// `temps_node_agent::network_sync::DnsResolverHeartbeat` field-for-field, but
/// declared separately rather than shared: the agent and control-plane
/// crates don't depend on each other (the agent avoids pulling in
/// `temps-deployments`' sea-orm dependency tree), matching the existing
/// `WirePeerListResponse` pattern in `temps-node-agent::network_sync`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DnsResolverHeartbeat {
    /// `false` when cluster DNS is disabled on the control plane, the
    /// resolver failed to start, or it was shut down. `true` only while a
    /// resolver handle currently exists and cluster DNS is enabled.
    #[serde(default)]
    pub running: bool,
    /// `false` means the resolver's sync or DNS server task crashed. Only
    /// meaningful when `running`.
    #[serde(default)]
    pub tasks_alive: bool,
    #[serde(default)]
    pub last_sync_success_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub consecutive_sync_failures: u32,
    /// Most recent resolver-related error: a sync tick failure, or (when the
    /// resolver never started at all) the startup error itself.
    #[serde(default)]
    pub last_sync_error: Option<String>,
    #[serde(default)]
    pub record_count: i64,
}

/// A container reported by the agent during heartbeat reconciliation.
#[derive(Deserialize, ToSchema)]
pub struct ContainerInventoryItem {
    /// Docker container ID
    pub container_id: String,
    /// Docker container name
    pub container_name: String,
}

#[derive(Serialize, ToSchema)]
pub struct HeartbeatResponse {
    pub status: String,
    pub message: String,
    /// Whether the instance reports in this heartbeat (ADR-055 §7) were
    /// recorded. `false` when it carried none, when recording them failed,
    /// or when this process runs no node state stream: the node must keep
    /// resending them until a heartbeat answers `true`. The heartbeat itself
    /// still succeeds, so a failed ingest never costs the node its liveness.
    /// Absent from older servers, which agents read as `false`.
    pub instances_accepted: bool,
    /// Whether the labels in this heartbeat are not the node's own: they are
    /// used only once an operator approves them (ADR-124). Absent from older
    /// servers, which apply what a heartbeat reports.
    pub labels_pending: bool,
    /// Why the labels in this heartbeat are not kept for approval. Absent when
    /// they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels_refused: Option<String>,
    /// The private server setting: the node stops the calls Temps makes on
    /// its own. Absent from older servers, which have no such setting.
    pub private_server: bool,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct NodeInfoResponse {
    pub id: i32,
    pub name: String,
    pub address: String,
    pub private_address: String,
    pub role: String,
    pub status: String,
    pub labels: serde_json::Value,
    /// Labels the node asks for instead of `labels`, unused until they are
    /// approved (`POST /internal/nodes/{node_id}/labels/approve`). `None` when
    /// it asks for none.
    #[serde(default)]
    pub reported_labels: Option<serde_json::Value>,
    /// Resource capacity/usage metrics from the latest heartbeat
    pub capacity: serde_json::Value,
    pub build_limits: temps_deployer::build_protocol::BuildLimits,
    /// Revision of `build_limits`, to send as `expected_revision` when
    /// saving them (`PUT /internal/nodes/{node_id}/build-limits`).
    pub build_limits_revision: String,
    /// Container platform this node runs (`linux/amd64`, `linux/arm64`).
    /// `None` until an agent that reports it has heartbeated.
    pub architecture: Option<String>,
    pub last_heartbeat: Option<String>,
    pub created_at: String,
    pub public_ingress_enabled: bool,
    pub public_ingress_running: Option<bool>,
    pub public_ingress_last_error: Option<String>,
    pub public_ingress_certificate_count: Option<i32>,
    pub public_ingress_route_count: Option<i32>,
    pub public_ingress_unsupported_route_count: Option<i32>,
    pub public_ingress_unsupported_reasons: Vec<String>,
    /// How long this node keeps serving public traffic from its last
    /// snapshot without reaching the control plane, in seconds, as the
    /// operator set it (ADR-080 D7). `None` is the default.
    pub public_ingress_lease_secs: Option<i32>,
    /// The lease the node is granted with its snapshots: its own, or the
    /// seven-day default.
    pub public_ingress_effective_lease_secs: u64,
    /// This node's subnet of the cluster compute pool, if allocated.
    #[serde(default)]
    pub compute_cidr: Option<String>,
    /// Cross-node overlay (ADR 056): `ready`, `unavailable`, or `None` when
    /// the agent never reported it (older agent, or no heartbeat yet).
    #[serde(default)]
    pub overlay_status: Option<String>,
    /// Why the overlay is unavailable: the colliding range, its owner and the
    /// fixes.
    #[serde(default)]
    pub overlay_last_error: Option<String>,
    /// The last automatic move of this node's allocation, and why.
    #[serde(default)]
    pub overlay_remediation: Option<String>,
    /// Containers on this node that a deployment still uses: a node with
    /// any is drained before it is removed; one with none is removed in one
    /// step. `None` for the control plane, or when it could not be counted.
    #[serde(default)]
    pub serving_containers: Option<u64>,
    /// Sandboxes (any owner) not destroyed on this node (ADR-048). Draining
    /// does not move them: a node with any cannot be removed. `None` for the
    /// control plane, or when they could not be counted.
    #[serde(default)]
    pub live_sandboxes: Option<u64>,
    /// Managed services and cluster members on this node (F-node-2).
    /// Draining does not move them: a node with any cannot be removed. `None`
    /// for the control plane, or when they could not be read.
    #[serde(default)]
    pub hosted_services: Option<Vec<HostedServiceResponse>>,
    /// Why this node gets no deployments although it is online: an almost
    /// full disk, or an address app ports are never published on. `None` when
    /// it can take them, and for nodes that never do (build-only, edge).
    #[serde(default)]
    pub placement_block: Option<NodePlacementBlockResponse>,
}

/// Why an online worker is passed over when deployments are placed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NodePlacementBlockResponse {
    /// `NodeDiskFull` or `NodeAddressNotPrivate`.
    #[schema(example = "NodeDiskFull")]
    pub code: String,
    /// What is wrong with the node and how to fix it.
    pub message: String,
}

impl NodePlacementBlockResponse {
    fn of(node: &temps_entities::nodes::Model) -> Option<Self> {
        // A node that never hosts workloads, or one its operator is draining,
        // takes no deployments for a reason the console already shows.
        if crate::services::node_scheduler::is_build_only_node(node)
            || crate::services::node_scheduler::is_edge_node(node)
            || matches!(node.status.as_str(), "draining" | "drained")
        {
            return None;
        }
        let block = node.placement_block()?;
        Some(Self {
            code: block.code().to_string(),
            message: format!("'{}' {block}", node.name),
        })
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SetNodePublicIngressRequest {
    pub enabled: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SetNodePublicIngressResponse {
    pub node_id: i32,
    pub enabled: bool,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct NodeListResponse {
    pub nodes: Vec<NodeInfoResponse>,
    pub total: usize,
}

/// A container running on a specific node, enriched with project/environment context.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct NodeContainerResponse {
    pub container_id: String,
    pub container_name: String,
    pub image_name: String,
    pub status: String,
    pub created_at: String,
    pub deployment_id: i32,
    pub project_id: i32,
    pub project_name: String,
    pub environment_id: i32,
    pub environment_name: String,
}

impl From<NodeContainerRecord> for NodeContainerResponse {
    fn from(record: NodeContainerRecord) -> Self {
        Self {
            container_id: record.container_id,
            container_name: record.container_name,
            image_name: record.image_name,
            status: record.status,
            created_at: record.created_at,
            deployment_id: record.deployment_id,
            project_id: record.project_id,
            project_name: record.project_name,
            environment_id: record.environment_id,
            environment_name: record.environment_name,
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct NodeContainerListResponse {
    pub containers: Vec<NodeContainerResponse>,
    pub total: usize,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct RemoveNodeResponse {
    pub id: i32,
    pub message: String,
    /// Containers Temps could not confirm were removed from the node before
    /// it was removed (only with `force=true`). They are recorded as
    /// orphaned; remove them on that host by hand if it still exists.
    #[serde(default)]
    pub orphaned_containers: Vec<String>,
    /// Environments (and project defaults) whose target nodes listed the
    /// removed node. Its ID was taken out of each; `target_nodes` holds the
    /// nodes they still target.
    #[serde(default)]
    pub placements_updated: Vec<NodePlacementReference>,
    /// Environments that were still serving from the node when it was
    /// removed as gone (`force=true` on an unreachable node, ADR 057). Their
    /// containers there are recorded as orphaned; one with no replicas on
    /// another node serves nothing until it is redeployed.
    #[serde(default)]
    pub lost_environments: Vec<String>,
    /// Cluster members of managed services that ran on the node, retired with
    /// it when it was removed as gone (`force=true` on an unreachable node,
    /// F-node-8): dropped from their cluster's monitor and deleted. Add a
    /// member on another node to restore each cluster's redundancy.
    #[serde(default)]
    pub retired_members: Vec<String>,
}

/// Query parameters for removing a node.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RemoveNodeQuery {
    /// Remove the node even if containers Temps placed on it could not be
    /// confirmed removed (e.g. the host is gone for good). Those containers
    /// are recorded as orphaned instead of being re-homed. On a node the
    /// control plane can no longer reach (no heartbeat for 90 seconds) this
    /// also covers containers deployments still serve from it:
    /// they are recorded as orphaned too and their environments listed in
    /// `lost_environments` (ADR 057).
    #[serde(default)]
    pub force: bool,
}

/// A managed service on a node, or a member of one, that draining does not
/// move: the node cannot be removed while any remain (F-node-2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HostedServiceResponse {
    pub service_id: i32,
    pub service_name: String,
    /// `postgres`, `redis`, ...
    pub service_type: String,
    /// The cluster member's container on the node; absent for a service that
    /// runs on the node as a whole.
    #[serde(default)]
    pub member: Option<String>,
    /// The member's role in its cluster (`primary`, `replica`, `monitor`).
    #[serde(default)]
    pub member_role: Option<String>,
    /// One line naming it, e.g. `postgres 'orders' (id 4) member
    /// 'orders-node-2' (replica)`.
    pub description: String,
}

impl From<crate::services::hosted_services::NodeHostedService> for HostedServiceResponse {
    fn from(hosted: crate::services::hosted_services::NodeHostedService) -> Self {
        let description = hosted.describe();
        Self {
            service_id: hosted.service_id,
            service_name: hosted.service_name,
            service_type: hosted.service_type,
            member: hosted.member,
            member_role: hosted.member_role,
            description,
        }
    }
}

/// Progress of a node drain operation.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct DrainStatusResponse {
    pub node_id: i32,
    pub node_name: String,
    pub status: String,
    /// Number of containers still on this node
    pub remaining_containers: usize,
    /// Sandboxes (any owner) still on this node. Draining does not move
    /// sandboxes; evict them before removing the node (ADR-048).
    pub remaining_sandboxes: u64,
    /// Replicas taken off this node with no other node to run them, not restored
    /// yet. Undraining the node restores them.
    #[serde(default)]
    pub replica_shortfall: u64,
    /// Whether the source node is empty and safe to remove. Replacement
    /// deployments may still be converging asynchronously on other nodes.
    pub drain_complete: bool,
    /// Can the node be safely removed? Never while it hosts sandboxes or
    /// managed services (`hosted_services`).
    pub can_remove: bool,
    /// Managed services and cluster members still on the node. Draining does
    /// not move them; each has to be moved or deleted before the node can be
    /// removed.
    #[serde(default)]
    pub hosted_services: Vec<HostedServiceResponse>,
    pub message: String,
}

/// Response after undraining (reactivating) a node.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct UndrainNodeResponse {
    pub id: i32,
    pub name: String,
    pub status: String,
    pub message: String,
}

/// Response from `GET /api/internal/edge/routes`.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct EdgeRoutesResponse {
    pub routes: Vec<EdgeRouteEntry>,
    pub version: u64,
    /// Encrypted TLS certificates (present only if the edge node has a public key registered)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificates: Option<EdgeCertificates>,
}

/// Per-node DNS resolver health, as last reported by that node's heartbeat.
/// Part of `GET /api/cluster/dns/status`.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct NodeDnsStatusEntry {
    pub node_id: i32,
    pub node_name: String,
    /// The node's own status field (`active`, `offline`, `draining`, …) —
    /// included so an operator can tell "resolver down" apart from "node
    /// down" at a glance, without a second request.
    pub node_status: String,
    /// `None` = never reported (older agent, or a single-host node that
    /// never allocates a `compute_cidr` and so never touches cluster DNS).
    pub dns_resolver_running: Option<bool>,
    pub dns_resolver_tasks_alive: Option<bool>,
    pub dns_resolver_last_sync_at: Option<String>,
    /// Computed from `dns_resolver_last_sync_at` against "now" server-side —
    /// a raw timestamp makes an operator do the subtraction themselves for
    /// every node; a staleness age is what actually answers "is this
    /// healthy right now". `None` when `dns_resolver_last_sync_at` is `None`.
    pub seconds_since_last_sync: Option<i64>,
    pub dns_resolver_consecutive_failures: i32,
    pub dns_resolver_last_error: Option<String>,
    pub dns_resolver_record_count: Option<i32>,
    /// Whether containers' calls to port 80 of the node's bridge address,
    /// where every `<env>.<project>.temps.local` name points, are served.
    /// The resolver can be healthy while this is `false`: the names resolve
    /// and every call fails. `None` = not reported (older agent, or no
    /// overlay bridge yet).
    pub internal_proxy_listening: Option<bool>,
    /// What containers call, e.g. `10.205.0.1:80`.
    pub internal_proxy_address: Option<String>,
    /// Why the calls are not served, written for the operator; `None` while
    /// they are.
    pub internal_proxy_error: Option<String>,
    /// How the calls are served (ADR-098): `redirect` to the proxy's own
    /// port, the `direct` fallback on port 80, or `down`. `None` from an
    /// older agent.
    pub internal_proxy_mode: Option<InternalRoutingMode>,
    /// The proxy's own listener, e.g. `10.205.0.1:591`, while the agent
    /// holds it.
    pub internal_proxy_listen_address: Option<String>,
    /// Whether the port-80 redirect is in place; `None` from an older agent.
    pub internal_proxy_redirect: Option<InternalRedirectState>,
    /// Why the redirect is missing, also while the fallback serves.
    pub internal_proxy_redirect_error: Option<String>,
}

/// The internal routing state from a heartbeat's `capacity.internal_proxy`;
/// every field `None` when the agent never reported it.
fn internal_proxy_from_capacity(capacity: &serde_json::Value) -> InternalProxyState {
    crate::services::cluster_dns::internal_proxy_state(capacity)
}

/// An internal DNS name two owners publish (ADR-055 §10). The holder's
/// records are served; the other owner's publishes are refused, and any
/// records it had before the conflict was found stay in the zone untouched.
/// Part of `GET /api/cluster/dns/status`.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct DnsNameConflictEntry {
    /// The contested name, normalised (lower case, no trailing dot).
    pub fqdn: String,
    /// Owner whose publish is refused: `environment`, `service_role`,
    /// `service_member`, `node` or `static`.
    pub owner_kind: String,
    pub owner_id: i64,
    /// Owner that holds the name.
    pub holder_kind: String,
    pub holder_id: i64,
    pub first_seen_at: String,
    pub last_seen_at: String,
}

impl From<temps_entities::dns_name_conflicts::Model> for DnsNameConflictEntry {
    fn from(c: temps_entities::dns_name_conflicts::Model) -> Self {
        Self {
            fqdn: c.fqdn,
            owner_kind: c.owner_kind,
            owner_id: c.owner_id,
            holder_kind: c.holder_kind,
            holder_id: c.holder_id,
            first_seen_at: c
                .first_seen_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            last_seen_at: c
                .last_seen_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        }
    }
}

/// Response from `GET /api/cluster/dns/status`.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ClusterDnsStatusResponse {
    /// Whether cluster DNS is currently enabled cluster-wide
    /// (`AppSettings.cluster_dns.enabled`). When `false`, every node's
    /// per-node values below are expected to show `dns_resolver_running:
    /// Some(false)` (or `None` if a node has never reported).
    pub cluster_dns_enabled: bool,
    /// Total `*.temps.local` records currently registered across the whole
    /// cluster (`service_endpoints` row count), independent of any single
    /// node's resolver health.
    pub total_record_count: i64,
    pub nodes: Vec<NodeDnsStatusEntry>,
    /// Names refused because another owner holds them. Empty on a healthy
    /// cluster; each entry needs one side renamed or removed.
    pub name_conflicts: Vec<DnsNameConflictEntry>,
    /// Applications whose running containers were created without the
    /// cluster resolver, so they cannot resolve `*.temps.local` names until
    /// redeployed: a container's nameservers are fixed when it is created.
    /// Empty while cluster DNS is off. Databases are not listed; they do not
    /// look up other services by name.
    pub deployments_without_resolver: Vec<crate::services::DeploymentWithoutResolver>,
    /// Set when the list above could not be computed; the rest of the
    /// response is still accurate.
    pub deployments_without_resolver_error: Option<String>,
}

#[derive(OpenApi)]
#[openapi(
    paths(
        register_node,
        mesh_enroll,
        plane_identity,
        node_heartbeat,
        crate::handlers::network::list_peers,
        crate::handlers::network::register_mesh,
        crate::handlers::network::report_mesh_handshakes,
        admin_list_nodes,
        admin_get_node,
        admin_list_node_containers,
        admin_undrain_node,
        admin_remove_node,
        admin_drain_status,
        crate::handlers::node_labels::approve_node_labels,
        admin_set_node_public_ingress,
        crate::handlers::node_public_ingress::get_public_ingress_settings,
        crate::handlers::node_public_ingress::update_public_ingress_settings,
        crate::handlers::node_public_ingress::update_public_ingress_lease,
        crate::handlers::node_public_ingress::check_public_ingress,
        admin_get_node_build_limits,
        admin_set_node_build_limits,
        cluster_dns_status,
        node_capability,
        crate::handlers::node_transport::get_node_transport,
        crate::handlers::wireguard_mesh::wireguard_mesh_status,
        crate::handlers::wireguard_mesh::enable_wireguard_mesh,
        crate::handlers::wireguard_mesh::disable_wireguard_mesh,
        crate::handlers::wireguard_mesh::set_wireguard_mesh_hub,
        crate::handlers::cluster_network::get_cluster_network,
        crate::handlers::cluster_network::update_cluster_network,
        crate::handlers::cluster_network::change_cluster_network_id,
        crate::handlers::node_pairings::create_node_pairing,
        crate::handlers::node_pairings::list_node_pairings,
        crate::handlers::node_pairings::cancel_node_pairing,
        crate::handlers::host_policy::get_host_policy,
        crate::handlers::node_ssh::node_ssh_host_key,
        crate::handlers::node_ssh::create_node_ssh_enrollment,
        crate::handlers::node_ssh::list_node_ssh_enrollments,
        crate::handlers::node_ssh::get_node_ssh_enrollment,
    ),
    components(schemas(
        temps_deployer::build_protocol::BuildLimits,
        NodeBuildLimitsResponse,
        SetNodeBuildLimitsRequest,
        RegisterNodeApiRequest,
        RegisterNodeResponse,
        MeshEnrollApiRequest,
        MeshEnrollResponse,
        PlaneIdentityResponse,
        HeartbeatApiRequest,
        HeartbeatResponse,
        DnsResolverHeartbeat,
        crate::handlers::network::PeerEntry,
        crate::handlers::network::AllocEntry,
        crate::handlers::network::PeerListResponse,
        crate::handlers::network::WireguardMeshEntry,
        crate::handlers::network::VxlanEntry,
        crate::handlers::network::WireguardMeshSelfEntry,
        crate::handlers::network::WireguardMeshPeerEntry,
        crate::handlers::network::RegisterWireguardMeshRequest,
        crate::handlers::network::RegisterWireguardMeshResponse,
        crate::handlers::network::ReportWireguardHandshakesRequest,
        crate::handlers::network::WireguardHandshakeReport,
        NodeInfoResponse,
        NodeListResponse,
        NodeContainerResponse,
        NodeContainerListResponse,
        UndrainNodeResponse,
        RemoveNodeResponse,
        NodePlacementReference,
        DrainStatusResponse,
        HostedServiceResponse,
        NodeDnsStatusEntry,
        InternalRoutingMode,
        InternalRedirectState,
        DnsNameConflictEntry,
        ClusterDnsStatusResponse,
        crate::services::DeploymentWithoutResolver,
        crate::services::ResolverCoverageHost,
        NodeCapabilityResponse,
        crate::handlers::node_transport::NodeTransportStatus,
        crate::handlers::node_transport::NodeTransportCheck,
        crate::handlers::node_transport::NodeTransportNode,
        crate::handlers::wireguard_mesh::WireguardMeshState,
        crate::handlers::wireguard_mesh::WireguardMeshNodeConnection,
        crate::handlers::wireguard_mesh::WireguardMeshControlPlaneEntry,
        crate::handlers::wireguard_mesh::WireguardMeshNodeStatus,
        crate::handlers::wireguard_mesh::WireguardMeshCheck,
        crate::handlers::wireguard_mesh::WireguardMeshCheckStatus,
        crate::handlers::wireguard_mesh::WireguardMeshStatusResponse,
        crate::handlers::wireguard_mesh::EnableWireguardMeshRequest,
        crate::handlers::wireguard_mesh::SetWireguardMeshHubRequest,
        crate::handlers::wireguard_mesh::WireguardMeshHubTarget,
        crate::handlers::wireguard_mesh::WireguardMeshHub,
        crate::handlers::wireguard_mesh::WireguardMeshLink,
        crate::handlers::wireguard_mesh::WireguardMeshLinkState,
        crate::handlers::cluster_network::ClusterNetworkStatus,
        crate::handlers::cluster_network::ClusterNetworkNode,
        crate::handlers::cluster_network::ClusterNetworkControlPlane,
        crate::handlers::cluster_network::ClusterNetworkReassignment,
        crate::handlers::cluster_network::ClusterNetworkChangeResponse,
        crate::handlers::cluster_network::UpdateClusterNetworkRequest,
        crate::handlers::cluster_network::ClusterNetworkIdChangeResponse,
        crate::services::cluster_network::NetworkIdChange,
        OccupiedRangeReport,
        OverlayAddressReport,
        temps_service_protocol::ObservationStamp,
        OverlayHeartbeat,
        crate::handlers::node_pairings::CreateNodePairingRequest,
        crate::handlers::node_pairings::CreateNodePairingResponse,
        crate::handlers::node_pairings::NodePairingResponse,
        crate::handlers::node_pairings::NodePairingListResponse,
        crate::handlers::host_policy::HostPolicyResponse,
        crate::handlers::host_policy::HostPolicyMachineResponse,
        crate::handlers::host_policy::HostCapabilityStatusResponse,
        crate::handlers::node_ssh::SshHostKeyRequest,
        crate::handlers::node_ssh::SshHostKeyResponse,
        crate::handlers::node_ssh::SshCredentials,
        crate::handlers::node_ssh::CreateSshEnrollmentRequest,
        crate::handlers::node_ssh::NodeSshEnrollmentResponse,
        crate::handlers::node_ssh::NodeSshEnrollmentListResponse,
        crate::handlers::node_labels::ApproveNodeLabelsRequest,
        crate::handlers::node_labels::ApproveNodeLabelsResponse,
        SetNodePublicIngressRequest,
        SetNodePublicIngressResponse,
        crate::handlers::node_public_ingress::PublicIngressSettings,
        crate::handlers::node_public_ingress::PublicIngressInterface,
        crate::handlers::node_public_ingress::PublicIngressCheck,
        crate::handlers::node_public_ingress::PublicIngressCheckStep,
        crate::handlers::node_public_ingress::UpdatePublicIngressSettingsRequest,
        crate::handlers::node_public_ingress::UpdatePublicIngressLeaseRequest,
        temps_core::worker_ingress::AddressScope,
        temps_core::worker_ingress::IngressMode,
    )),
    info(
        title = "Node Registration API",
        description = "Internal API for worker nodes to register and send heartbeats to the control plane.",
        version = "1.0.0"
    )
)]
pub struct NodesApiDoc;

/// Configure agent-facing node routes (bearer token auth via NodeAppState).
/// These are mounted separately from the plugin system.
pub fn configure_routes() -> Router<Arc<NodeAppState>> {
    Router::new()
        .route(
            "/internal/nodes/register",
            // A node that was registered is always audited, also when the
            // worker disconnects while its networking is set up.
            post(register_node).layer(axum::middleware::from_fn(
                temps_core::completed_writes::run_writes_to_completion,
            )),
        )
        // Not on the mesh node API (`is_node_route`): a worker only calls it
        // before it is on the mesh (ADR 055).
        .route(
            "/internal/nodes/mesh-enroll",
            // The pairing it creates is always audited, also when the worker
            // disconnects before the record is written.
            post(mesh_enroll).layer(axum::middleware::from_fn(
                temps_core::completed_writes::run_writes_to_completion,
            )),
        )
        // Unauthenticated, like the two above: `temps join` reads it before
        // it sends the join token (ADR 060).
        .route("/internal/nodes/plane-identity", get(plane_identity))
        .route("/internal/nodes/{node_id}/heartbeat", post(node_heartbeat))
        .route(
            "/internal/nodes/{node_id}/network/peers",
            get(crate::handlers::network::list_peers),
        )
        .route(
            "/internal/nodes/{node_id}/network/wireguard",
            put(crate::handlers::network::register_mesh),
        )
        .route(
            "/internal/nodes/{node_id}/network/wireguard/handshakes",
            put(crate::handlers::network::report_mesh_handshakes),
        )
        .route("/internal/edge/routes", get(edge_routes))
}

/// Configure UI-facing admin node routes (session auth via RequireAuth).
/// These are registered through the plugin system's NodeAdminState.
pub fn configure_admin_routes() -> Router<Arc<NodeAdminState>> {
    Router::new()
        .route(
            "/internal/nodes/{node_id}/build-limits",
            get(admin_get_node_build_limits).put(admin_set_node_build_limits),
        )
        .route("/internal/nodes", get(admin_list_nodes))
        // ADR-135: what each machine's host policy file refuses, read-only.
        .route(
            "/host-policy",
            get(crate::handlers::host_policy::get_host_policy),
        )
        .route(
            "/internal/nodes/{node_id}",
            // A removal retires the node's cluster members one by one, deletes
            // the node and records it. It goes to its end when the client
            // disconnects, so it never stops between two of those.
            get(admin_get_node)
                .delete(admin_remove_node)
                .layer(axum::middleware::from_fn(
                    temps_core::completed_writes::run_writes_to_completion,
                )),
        )
        .route(
            "/internal/nodes/{node_id}/containers",
            get(admin_list_node_containers),
        )
        .route(
            "/internal/nodes/{node_id}/labels/approve",
            post(crate::handlers::node_labels::approve_node_labels),
        )
        .route(
            "/internal/nodes/{node_id}/public-ingress",
            axum::routing::patch(admin_set_node_public_ingress),
        )
        .route(
            "/internal/nodes/{node_id}/public-ingress/settings",
            get(crate::handlers::node_public_ingress::get_public_ingress_settings)
                .put(crate::handlers::node_public_ingress::update_public_ingress_settings),
        )
        .route(
            "/internal/nodes/{node_id}/public-ingress/lease",
            axum::routing::put(crate::handlers::node_public_ingress::update_public_ingress_lease),
        )
        .route(
            "/internal/nodes/{node_id}/public-ingress/check",
            axum::routing::post(crate::handlers::node_public_ingress::check_public_ingress),
        )
        .route(
            "/internal/nodes/{node_id}/drain",
            get(admin_drain_status).delete(admin_undrain_node),
        )
        // Edge analytics proxy routes — forwards queries to edge nodes
        .route(
            "/internal/edge/analytics/overview",
            get(proxy_edge_analytics_overview),
        )
        .route(
            "/internal/edge/analytics/domains",
            get(proxy_edge_analytics_domains),
        )
        .route(
            "/internal/edge/analytics/assets",
            get(proxy_edge_analytics_assets),
        )
        .route(
            "/internal/edge/analytics/timeseries",
            get(proxy_edge_analytics_timeseries),
        )
        .route("/internal/edge/nodes", get(list_edge_nodes))
        .route("/cluster/dns/status", get(cluster_dns_status))
        // ADR-095: the Settings → DNS page.
        .route(
            "/cluster/dns/resolvers",
            get(crate::handlers::cluster_dns::list_dns_resolvers),
        )
        .route(
            "/cluster/dns/records",
            get(crate::handlers::cluster_dns::list_dns_records),
        )
        .route(
            "/cluster/dns/queries",
            get(crate::handlers::cluster_dns::list_dns_queries),
        )
        .route(
            "/cluster/dns/traffic",
            get(crate::handlers::cluster_dns::dns_traffic),
        )
        .route(
            "/cluster/dns/resolve",
            post(crate::handlers::cluster_dns::resolve_dns_name),
        )
        // Literal segment, so it can never be shadowed by the `{node_id}`
        // routes below it.
        .route("/nodes/capability", get(node_capability))
        .route(
            "/nodes/transport",
            get(crate::handlers::node_transport::get_node_transport),
        )
        .route(
            "/nodes/wireguard",
            get(crate::handlers::wireguard_mesh::wireguard_mesh_status)
                .post(crate::handlers::wireguard_mesh::enable_wireguard_mesh)
                .delete(crate::handlers::wireguard_mesh::disable_wireguard_mesh),
        )
        .route(
            "/nodes/wireguard/hub",
            put(crate::handlers::wireguard_mesh::set_wireguard_mesh_hub),
        )
        .route(
            "/settings/cluster-network",
            get(crate::handlers::cluster_network::get_cluster_network)
                .put(crate::handlers::cluster_network::update_cluster_network),
        )
        .route(
            "/settings/cluster-network/network-id",
            post(crate::handlers::cluster_network::change_cluster_network_id),
        )
        .route(
            "/nodes/pairings",
            get(crate::handlers::node_pairings::list_node_pairings)
                .post(crate::handlers::node_pairings::create_node_pairing)
                // A pairing that was created is always audited, also when the
                // console disconnects before the record is written.
                .layer(axum::middleware::from_fn(
                    temps_core::completed_writes::run_writes_to_completion,
                )),
        )
        .route(
            "/nodes/pairings/{pairing_id}",
            delete(crate::handlers::node_pairings::cancel_node_pairing),
        )
        .merge(crate::handlers::node_ssh::configure_ssh_routes())
}

/// Maximum accepted length of an agent-reported platform string.
///
/// `linux/amd64` is 11 chars and the longest realistic value (`linux/arm/v7`)
/// is 12; 64 leaves generous room while keeping an authenticated-but-buggy (or
/// hostile) agent from writing an arbitrarily large blob into a column that is
/// rendered in the admin UI.
const MAX_REPORTED_PLATFORM_LEN: usize = 64;

/// Validate and canonicalize the platform an agent reports.
///
/// This is a system boundary: the value arrives over the network from the
/// agent, is persisted, later compared against image platforms to decide
/// scheduling, and is displayed in the console. We accept only the shape a
/// platform string can legitimately have (`[a-z0-9._/-]`, bounded length),
/// canonicalize spellings (`aarch64` → `arm64`) so comparisons are plain
/// string equality, and drop anything else rather than storing junk that would
/// silently never match any image.
fn normalize_reported_platform(reported: Option<&str>) -> Option<String> {
    let raw = reported?.trim();

    if raw.is_empty() {
        return None;
    }

    if raw.len() > MAX_REPORTED_PLATFORM_LEN {
        warn!(
            length = raw.len(),
            max = MAX_REPORTED_PLATFORM_LEN,
            "Ignoring agent-reported platform: too long"
        );
        return None;
    }

    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
    {
        warn!("Ignoring agent-reported platform: unexpected characters");
        return None;
    }

    Some(temps_deployer::platform::canonicalize_platform(raw))
}

/// Convert the wire DTO into the service-layer request, per the three-layer
/// architecture (handlers never hand their own DTOs to the service layer).
/// `u32`/`i64` wire counters are clamped rather than rejected when they
/// exceed the DB's `i32` columns — the counts involved (DNS records on one
/// node, consecutive sync failures) are nowhere near that range in practice,
/// and a clamp is a better failure mode for a heartbeat than dropping the
/// whole report.
fn dns_resolver_heartbeat_update(
    wire: DnsResolverHeartbeat,
) -> crate::services::node_service::DnsResolverHeartbeatUpdate {
    crate::services::node_service::DnsResolverHeartbeatUpdate {
        running: wire.running,
        tasks_alive: wire.tasks_alive,
        last_sync_success_at: wire.last_sync_success_at,
        consecutive_sync_failures: i32::try_from(wire.consecutive_sync_failures)
            .unwrap_or(i32::MAX),
        last_sync_error: wire.last_sync_error,
        record_count: i32::try_from(wire.record_count).unwrap_or(i32::MAX),
    }
}

// ---------------------------------------------------------------------------
// Node address validation — SSRF guard on registration
// ---------------------------------------------------------------------------

/// Error returned when a node registration supplies a reserved or unparsable address.
#[derive(Debug)]
pub enum NodeAddressError {
    /// The string could not be parsed as a bare IP (or IP with optional port).
    Unparsable { addr: String },
    /// The IP fell into a reserved special-purpose range.
    ReservedRange { addr: String, reason: &'static str },
}

impl std::fmt::Display for NodeAddressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NodeAddressError::Unparsable { addr } => write!(
                f,
                "private_address '{}' could not be parsed as an IP address; \
                 workers must register with a bare IP (e.g. 10.0.5.20 or 10.0.5.20:8443)",
                addr
            ),
            NodeAddressError::ReservedRange { addr, reason } => write!(
                f,
                "private_address '{}' is in a reserved range ({}) and cannot be \
                 registered as a node address",
                addr, reason
            ),
        }
    }
}

/// Validate a worker-supplied `private_address` field.
///
/// Accepts `host` or `host:port` where `host` is a bare IPv4 or IPv6 address.
/// Rejects loopback, link-local, unspecified, multicast, and broadcast.
/// Accepts RFC-1918 private space, unique-local IPv6, and public IPs.
///
/// Workers that use public IPs with a WireGuard underlay are intentionally
/// allowed — the goal is to block dangerous special-purpose ranges, not enforce
/// private-only addressing. Whether deployments can run on a worker at this
/// address is [`refuse_unpublishable_address`]'s question, at registration.
///
/// `pub`: also called from `temps-cli`'s `temps agent --private-address`/
/// `TEMPS_AGENT_PRIVATE_ADDRESS` override resolution, so a manually supplied
/// address gets the identical rejection of dangerous ranges (in particular
/// `0.0.0.0`, which would otherwise silently reproduce the all-interface
/// container-port exposure this whole registration check exists to prevent)
/// that a `temps join`-registered address already gets server-side.
///
/// Returns the bare `IpAddr` with any port suffix stripped (registration
/// tolerates `host:port`/`[ipv6]:port`, matching `node_address_host`'s
/// scheme+port stripping below, but a caller that binds Docker container
/// ports to this address — see `temps-node-agent` — needs the bare host: passing
/// a `host:port` string straight to Docker's `PortBinding.host_ip` is not a
/// valid IP and fails every container creation).
pub fn validate_node_private_address(addr: &str) -> Result<std::net::IpAddr, NodeAddressError> {
    use std::net::IpAddr;

    // Strip an optional port suffix (handles both "10.0.5.20" and "10.0.5.20:8443").
    // For IPv6 with port the form is "[::1]:port", but workers register with bare
    // IPv6 addresses ("fc00::1") or with a port as "[fc00::1]:8443".
    let host = if let Some(stripped) = addr.strip_prefix('[') {
        // Bracketed IPv6 — either "[::1]" or "[::1]:port"
        stripped.split(']').next().unwrap_or(addr)
    } else {
        // Disambiguate by colon count, not by "does the prefix also happen
        // to parse as an IP" -- that heuristic is unsound for unbracketed
        // IPv6: plenty of valid bare addresses (e.g. "2001:db8::1:2") have a
        // last hextet that looks like a "port" AND a prefix that is itself
        // an independently valid IPv6 address, so it would silently
        // truncate them to the wrong host. RFC 3986 requires brackets for
        // an IPv6 host:port, so an unbracketed address is unambiguous by
        // colon count alone: any bare IPv6 address needs at least two
        // colons (minimum form "::"), so exactly one colon can only mean
        // IPv4:port.
        if addr.matches(':').count() == 1 {
            addr.rsplit_once(':')
                .map_or(addr, |(before, _after)| before)
        } else {
            addr
        }
    };

    let ip: IpAddr = host.parse().map_err(|_| NodeAddressError::Unparsable {
        addr: addr.to_string(),
    })?;

    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                return Err(NodeAddressError::ReservedRange {
                    addr: addr.to_string(),
                    reason: "loopback",
                });
            }
            if v4.is_link_local() {
                return Err(NodeAddressError::ReservedRange {
                    addr: addr.to_string(),
                    reason: "link-local / cloud metadata",
                });
            }
            if v4.is_unspecified() {
                return Err(NodeAddressError::ReservedRange {
                    addr: addr.to_string(),
                    reason: "unspecified (0.0.0.0)",
                });
            }
            if v4.is_multicast() {
                return Err(NodeAddressError::ReservedRange {
                    addr: addr.to_string(),
                    reason: "multicast",
                });
            }
            if v4.is_broadcast() {
                return Err(NodeAddressError::ReservedRange {
                    addr: addr.to_string(),
                    reason: "broadcast",
                });
            }
            // Documentation ranges: 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24
            let octets = v4.octets();
            let is_documentation = (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
                || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
                || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113);
            if is_documentation {
                return Err(NodeAddressError::ReservedRange {
                    addr: addr.to_string(),
                    reason: "documentation range (RFC 5737)",
                });
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return Err(NodeAddressError::ReservedRange {
                    addr: addr.to_string(),
                    reason: "loopback (::1)",
                });
            }
            if v6.is_unspecified() {
                return Err(NodeAddressError::ReservedRange {
                    addr: addr.to_string(),
                    reason: "unspecified (::)",
                });
            }
            if v6.is_multicast() {
                return Err(NodeAddressError::ReservedRange {
                    addr: addr.to_string(),
                    reason: "multicast",
                });
            }
            // Link-local: fe80::/10
            let seg = v6.segments();
            if (seg[0] & 0xffc0) == 0xfe80 {
                return Err(NodeAddressError::ReservedRange {
                    addr: addr.to_string(),
                    reason: "link-local (fe80::/10)",
                });
            }
        }
    }

    Ok(ip)
}

/// Why a node was not registered: the CA that signs its certificate is missing.
fn cluster_ca_problem(error: &temps_config::cluster_ca::ClusterCaError) -> Problem {
    error!("Failed to provision cluster CA: {error}");
    if matches!(error, temps_config::cluster_ca::ClusterCaError::KeyDoubted) {
        return problemdetails::new(StatusCode::CONFLICT)
            .with_title("Encryption Key Does Not Fit")
            .with_detail(format!("The node was not registered. {error}."));
    }
    problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
        .with_title("Internal Server Error")
        .with_detail("Failed to provision the cluster certificate authority")
}

fn mtls_agent_address(address: &str) -> String {
    let address = address.trim();
    if address.starts_with("https://") {
        address.to_string()
    } else if let Some(authority) = address.strip_prefix("http://") {
        format!("https://{authority}")
    } else {
        format!("https://{address}")
    }
}

fn node_registration_uses_mtls(cluster_requires_mtls: bool, csr_present: bool) -> bool {
    cluster_requires_mtls || csr_present
}

/// Validate that an api_address is a safe host:port pair.
/// Rejects cloud metadata IPs, loopback, and link-local ranges to prevent SSRF.
fn is_safe_api_address(addr: &str) -> bool {
    // Must be host:port format
    let Some((host, port_str)) = addr.rsplit_once(':') else {
        return false;
    };
    // Port must be a valid number
    if port_str.parse::<u16>().is_err() {
        return false;
    }
    // Reject if host contains path separators (injection attempt)
    if host.contains('/') || host.contains('@') || host.contains('#') {
        return false;
    }
    // Check IP-based addresses against blocklist
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        use std::net::IpAddr;
        match ip {
            IpAddr::V4(v4) => {
                // Block cloud metadata (169.254.169.254), link-local, loopback
                if v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_broadcast()
                    || v4.is_unspecified()
                {
                    return false;
                }
                // Block AWS/GCP/Azure metadata endpoint specifically
                let octets = v4.octets();
                if octets[0] == 169 && octets[1] == 254 {
                    return false;
                }
            }
            IpAddr::V6(v6) => {
                if v6.is_loopback() || v6.is_unspecified() {
                    return false;
                }
            }
        }
    }
    true
}

/// Extract and verify the bearer token from request headers.
pub(crate) fn extract_bearer_token(headers: &HeaderMap) -> Result<String, Problem> {
    let auth_header = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            problemdetails::new(StatusCode::UNAUTHORIZED)
                .with_title("Missing Authorization")
                .with_detail("Bearer token required for node authentication")
        })?;

    let token = auth_header.strip_prefix("Bearer ").ok_or_else(|| {
        problemdetails::new(StatusCode::UNAUTHORIZED)
            .with_title("Invalid Authorization")
            .with_detail("Authorization header must use Bearer scheme")
    })?;

    Ok(token.to_string())
}

/// Request extension set by the control plane's mesh node-API listener
/// (ADR 048 D3, `temps serve`'s `node_api` module) on every request it
/// serves: the TCP peer the connection came from. It is inserted by the
/// listener from the accepted socket, never derived from anything the client
/// sends (headers, body), so its presence proves the request arrived over the
/// mesh listener. The public listeners never set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeApiPeer(pub std::net::SocketAddr);

/// Register a new worker node or reconnect an existing one
#[utoipa::path(
    tag = "Nodes",
    post,
    path = "/internal/nodes/register",
    request_body = RegisterNodeApiRequest,
    responses(
        (status = 201, description = "Node registered successfully", body = RegisterNodeResponse),
        (status = 200, description = "Node reconnected successfully", body = RegisterNodeResponse),
        (status = 400, description = "Validation error", ),
        (status = 409, description = "The server's encryption key does not fit the stored secrets, or the name or an address belongs to another node or to the control plane; the node was not registered"),
        (status = 500, description = "Internal server error", )
    )
)]
async fn register_node(
    State(app_state): State<Arc<NodeAppState>>,
    // The router is served with `into_make_service_with_connect_info`, so the
    // peer address is always present in production; unit tests inject it via a
    // `MockConnectInfo` layer.
    connect_info: ConnectInfo<std::net::SocketAddr>,
    node_api_peer: Option<axum::Extension<NodeApiPeer>>,
    request: Json<RegisterNodeApiRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Every rejection below returns early, so the outcome is reported once
    // here rather than at each exit.
    let telemetry = app_state.telemetry.clone();
    let node_api_peer = node_api_peer.map(|axum::Extension(NodeApiPeer(peer))| peer);
    let result = register_node_inner(State(app_state), connect_info, node_api_peer, request).await;
    if let Err(problem) = &result {
        let title = problem.body.get("title").and_then(|t| t.as_str());
        if let Some(code) = node_join_failure_code(problem.status_code, title) {
            telemetry.report(
                temps_core::telemetry::TelemetryEvent::new(
                    temps_core::telemetry::TelemetryEventKind::WorkerNodeJoinFailed,
                )
                .with_failure(code),
            );
        }
    }
    result
}

/// Titles of the rejections for a missing or unknown join token. Anyone who
/// can reach the endpoint can produce these, so they are not join attempts.
const TITLE_JOIN_TOKEN_REQUIRED: &str = "Join Token Required";
const TITLE_UNKNOWN_ENROLLMENT_TOKEN: &str = "Invalid Enrollment Token";

/// Fixed telemetry label for a rejected node registration, from the response
/// status (and, for token rejections, the fixed title); response details can
/// name nodes, so they are never read. `None` for rejections anyone can
/// trigger against this unauthenticated endpoint -- rate-limited requests and
/// missing or unknown tokens -- so scanners can neither drive outbound
/// telemetry nor drown real join failures. A token that exists but is
/// expired, revoked, exhausted or bound elsewhere is still reported.
fn node_join_failure_code(
    status: StatusCode,
    title: Option<&str>,
) -> Option<temps_core::telemetry::OperationFailureCode> {
    use temps_core::telemetry::OperationFailureCode as Code;
    if matches!(
        title,
        Some(TITLE_JOIN_TOKEN_REQUIRED | TITLE_UNKNOWN_ENROLLMENT_TOKEN)
    ) {
        return None;
    }
    match status {
        StatusCode::TOO_MANY_REQUESTS => None,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Some(Code::Authentication),
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
            Some(Code::InvalidConfiguration)
        }
        StatusCode::NOT_FOUND => Some(Code::NotFound),
        StatusCode::CONFLICT => Some(Code::Conflict),
        StatusCode::SERVICE_UNAVAILABLE => Some(Code::NoEligibleNode),
        StatusCode::GATEWAY_TIMEOUT => Some(Code::Timeout),
        _ => Some(Code::Unknown),
    }
}

/// Give the enrollment token back the use a registration that was refused
/// or undone consumed. Best effort: a failure only means the operator needs a
/// new pairing.
async fn release_token_use(app_state: &NodeAppState, token_id: i32) {
    if let Err(error) = app_state
        .enrollment_token_service
        .release_use(token_id)
        .await
    {
        error!(token_id, %error, "could not give the enrollment token its use back");
    }
}

async fn claim_token_use(
    app_state: &NodeAppState,
    token: &str,
    token_id: Option<i32>,
) -> Result<(), Problem> {
    if token_id.is_some() {
        app_state
            .enrollment_token_service
            .validate_and_consume(token)
            .await
            .map_err(|error| {
                problemdetails::new(StatusCode::FORBIDDEN)
                    .with_title("Enrollment Token Not Usable")
                    .with_detail(error.to_string())
            })?;
    }
    Ok(())
}

/// Why a paired node could not complete its registration, and what to do.
fn pairing_problem(error: &temps_network::mesh::MeshError) -> Problem {
    use temps_network::mesh::MeshError;
    match error {
        MeshError::PairingClosed => problemdetails::new(StatusCode::CONFLICT)
            .with_title("Pairing Closed")
            .with_detail(
                "This pairing is no longer waiting for this node (it was cancelled, expired or \
                 already used). Create a new pairing: bunx @temps-sdk/cli nodes pair create \
                 --address <node-ip>",
            ),
        MeshError::PublicKeyInUse => problemdetails::new(StatusCode::CONFLICT)
            .with_title("WireGuard Key In Use")
            .with_detail(
                "Another cluster member already uses this node's WireGuard key, usually because \
                 the key file was copied from another machine. Delete the node's mesh key, \
                 then create a new pairing.",
            ),
        MeshError::Disabled => problemdetails::new(StatusCode::CONFLICT)
            .with_title("WireGuard Mesh Off")
            .with_detail("The WireGuard mesh was turned off while this node was pairing."),
        other => {
            error!(error = %other, "could not complete a node pairing");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Internal Server Error")
                .with_detail(
                    "Failed to complete the node's pairing; nothing was registered, so running \
                     `temps join --pair` again retries it. See the server logs.",
                )
        }
    }
}

/// Refuse an enrollment from a source IP over its rate limit (ADR-020 WS-1.3
/// / enroll-3), before doing any work: caps attempts per source IP and
/// globally to blunt registration DoS and brute-force against the join token.
fn check_enrollment_rate(
    app_state: &NodeAppState,
    ip: std::net::IpAddr,
    node_name: &str,
) -> Result<(), Problem> {
    if let Err(retry_after) = app_state.rate_limiter.check(ip) {
        warn!(
            ip = %ip,
            retry_after,
            node = %node_name,
            "Node registration rate-limited"
        );
        return Err(problemdetails::new(StatusCode::TOO_MANY_REQUESTS)
            .with_title("Too Many Requests")
            .with_detail(format!(
                "Node registration rate limit exceeded; retry in {}s",
                retry_after
            )));
    }
    Ok(())
}

async fn enrollment_settings(app_state: &NodeAppState) -> Result<AppSettings, Problem> {
    app_state.config_service.get_settings().await.map_err(|e| {
        error!("Failed to read settings for join token validation: {}", e);
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Internal Server Error")
            .with_detail("Failed to validate join token")
    })
}

/// A join token that authorized an enrollment (not yet consumed).
struct AuthorizedEnrollment<'a> {
    join_token: &'a str,
    /// The enrollment token row; `None` for the legacy shared join token.
    token: Option<temps_entities::node_enrollment_tokens::Model>,
    /// The pairing the token was minted for, when the request came from its
    /// reserved mesh address over the node API.
    pairing_source: Option<crate::services::node_service::PairingSource>,
}

/// Enrollment authorization (ADR-020 WS-1.1), shared by registration and
/// mesh enrollment (ADR 055). Prefers a short-lived, single-use enrollment
/// token; falls back to the legacy single shared join token only while it is
/// still enabled. Checks the token's bound name and labels and, for a token
/// minted for a pairing, where the request came from. Consumes nothing.
async fn authorize_enrollment<'a>(
    app_state: &NodeAppState,
    settings: &AppSettings,
    join_token: Option<&'a str>,
    node_name: &str,
    labels: Option<&serde_json::Value>,
    node_api_peer: Option<std::net::IpAddr>,
) -> Result<AuthorizedEnrollment<'a>, Problem> {
    let provided_token = join_token.ok_or_else(|| {
        warn!(
            "Node registration rejected: missing token for node '{}'",
            node_name
        );
        problemdetails::new(StatusCode::FORBIDDEN)
            .with_title(TITLE_JOIN_TOKEN_REQUIRED)
            .with_detail("A token is required to register a node. Generate an enrollment token in Settings > Worker Nodes.")
    })?;

    match app_state
        .enrollment_token_service
        .validate(provided_token)
        .await
    {
        Ok(token_row) => {
            let pairing_source = app_state
                .node_service
                .assert_pairing_source(node_name, token_row.id, node_api_peer)
                .await
                .map_err(Problem::from)?;
            // Enforce a node-name pin if the token was scoped to one node.
            if let Some(ref bound) = token_row.bound_node_name {
                if bound != node_name {
                    warn!(
                        node = %node_name,
                        bound = %bound,
                        "Node registration rejected: enrollment token bound to a different node name"
                    );
                    return Err(problemdetails::new(StatusCode::FORBIDDEN)
                        .with_title("Enrollment Token Mismatch")
                        .with_detail(format!(
                            "This enrollment token is bound to node '{}'",
                            bound
                        )));
                }
            }
            // Enforce a label pin if the token requires specific scheduling
            // labels — every required key/value must be present on the node.
            if let Some(serde_json::Value::Object(required)) = token_row.bound_labels.as_ref() {
                let provided = labels.cloned().unwrap_or_else(|| serde_json::json!({}));
                let provided_obj = provided.as_object();
                let satisfied = required
                    .iter()
                    .all(|(k, v)| provided_obj.and_then(|o| o.get(k)) == Some(v));
                if !satisfied {
                    warn!(
                        node = %node_name,
                        "Node registration rejected: enrollment token requires labels the node did not present"
                    );
                    return Err(problemdetails::new(StatusCode::FORBIDDEN)
                        .with_title("Enrollment Token Label Mismatch")
                        .with_detail(
                            "This enrollment token requires specific node labels that were not provided.",
                        ));
                }
            }
            info!(node = %node_name, "Node authorized via enrollment token");
            Ok(AuthorizedEnrollment {
                join_token: provided_token,
                token: Some(token_row),
                pairing_source,
            })
        }
        Err(temps_config::EnrollmentError::InvalidToken) => {
            // Not a known enrollment token — try the legacy shared join token.
            let legacy_ok = settings.multi_node.legacy_shared_token_enabled
                && match settings.multi_node.join_token_hash {
                    Some(ref stored_hash) => {
                        let provided_hash = sha256_hex(provided_token);
                        constant_time_eq(provided_hash.as_bytes(), stored_hash.as_bytes())
                    }
                    None => false,
                };
            if !legacy_ok {
                warn!(
                    "Node registration rejected: invalid or expired token for node '{}'",
                    node_name
                );
                return Err(problemdetails::new(StatusCode::FORBIDDEN)
                    .with_title(TITLE_UNKNOWN_ENROLLMENT_TOKEN)
                    .with_detail("The provided token is invalid or expired. Generate a new enrollment token in Settings > Worker Nodes."));
            }
            warn!(
                node = %node_name,
                "Node authorized via DEPRECATED legacy shared join token — mint per-node enrollment tokens instead"
            );
            Ok(AuthorizedEnrollment {
                join_token: provided_token,
                token: None,
                pairing_source: None,
            })
        }
        Err(
            e @ (temps_config::EnrollmentError::Expired
            | temps_config::EnrollmentError::Revoked
            | temps_config::EnrollmentError::Exhausted),
        ) => {
            // It matched a real enrollment token that is no longer usable — do
            // NOT silently fall through to the legacy shared token.
            warn!(node = %node_name, "Node registration rejected: {}", e);
            Err(problemdetails::new(StatusCode::FORBIDDEN)
                .with_title("Enrollment Token Not Usable")
                .with_detail(e.to_string()))
        }
        Err(e) => {
            error!("Enrollment token validation error: {}", e);
            Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Internal Server Error")
                .with_detail("Failed to validate enrollment token"))
        }
    }
}

/// Turn cluster DNS on now that the cluster has a worker, unless an operator
/// has decided either way. Best-effort, like the overlay setup above: a
/// failure is logged and the join goes on; the operator can still turn it on
/// in Settings.
async fn enable_cluster_dns_for_worker(
    app_state: &NodeAppState,
    node: &temps_entities::nodes::Model,
    peer: std::net::SocketAddr,
) {
    match app_state
        .config_service
        .enable_cluster_dns_for_worker()
        .await
    {
        Ok(false) => {}
        Ok(true) => {
            info!(
                node_id = node.id,
                node = %node.name,
                "Turned cluster DNS on: the cluster has a worker, and no operator had set it"
            );
            let audit = crate::handlers::audit::ClusterDnsEnabledForWorkerAudit {
                context: AuditContext {
                    // No user made this change; `0` is the convention for an
                    // actor that isn't one.
                    user_id: 0,
                    ip_address: Some(peer.ip().to_string()),
                    user_agent: format!("temps-agent/node-{}", node.id),
                },
                node_id: node.id,
                node_name: node.name.clone(),
            };
            if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
                error!(node_id = node.id, "Failed to create audit log: {}", error);
            }
        }
        Err(error) => warn!(
            node_id = node.id,
            node = %node.name,
            %error,
            "Could not turn cluster DNS on for the new worker; it stays off until an operator enables it in Settings"
        ),
    }
}

/// Refuse a worker whose address app ports are never published on, unless the
/// WireGuard mesh gives it one they are: registered, it would look healthy
/// while every deployment placed on it failed. The address rule is the deploy
/// step's own (`temps_core::node_placement`). Nodes that never host workloads
/// (build-only, edge) may register with any address.
async fn refuse_unpublishable_address(
    node_service: &NodeService,
    node_name: &str,
    role: Option<&str>,
    labels: Option<&serde_json::Value>,
    private_address: &str,
) -> Result<(), Problem> {
    if temps_core::node_placement::address_block(private_address).is_none() {
        return Ok(());
    }
    let no_labels = serde_json::Value::Null;
    let labels = labels.unwrap_or(&no_labels);
    let build_only = labels
        .get(temps_core::node_labels::NODE_ROLE_LABEL)
        .and_then(serde_json::Value::as_str)
        == Some(temps_core::node_labels::BUILDER_NODE_ROLE);
    if build_only {
        return Ok(());
    }
    // A rejoin keeps the role the node was registered with (the request's
    // role only applies to a new node), so an edge node that rejoins without
    // `--role` is still an edge node.
    let stored_role = match node_service.get_by_name(node_name).await {
        Ok(node) => Some(node.role),
        Err(NodeError::NotFound { .. }) => None,
        Err(e) => return Err(Problem::from(e)),
    };
    let role = stored_role.as_deref().or(role).unwrap_or_default();
    if temps_core::node_labels::is_edge_node(role, labels)
        || node_service
            .mesh_enabled(node_name)
            .await
            .map_err(Problem::from)?
    {
        return Ok(());
    }
    warn!(
        node = %node_name,
        %private_address,
        "Node registration rejected: deployments cannot run on a worker at this address"
    );
    Err(problemdetails::new(StatusCode::BAD_REQUEST)
        .with_title("Worker Address Not Private")
        .with_detail(format!(
            "Worker '{node_name}' cannot join with the address '{private_address}': it is not a \
             private address, and app ports are never published outside a private network, so \
             every deployment on it would fail. Instead, {}. The join token was not used.",
            temps_core::node_placement::PRIVATE_ADDRESS_REMEDY
        ))
        .with_value("private_address", private_address))
}

/// The registration's `private_address`, validated and normalized to the
/// bare IP, or why it was refused: a reserved range, or an address that no
/// deployment on the node could publish its ports on.
async fn registration_private_address(
    node_service: &NodeService,
    request: &RegisterNodeApiRequest,
) -> Result<String, Problem> {
    let private_address = validate_node_private_address(request.private_address.trim())
        .map_err(|e| {
            warn!(
                "Node registration rejected: invalid private_address '{}': {}",
                request.private_address.trim(),
                e
            );
            problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Node Address")
                .with_detail(e.to_string())
        })?
        .to_string();
    refuse_unpublishable_address(
        node_service,
        request.name.trim(),
        request.role.as_deref(),
        request.labels.as_ref(),
        &private_address,
    )
    .await?;
    Ok(private_address)
}

/// Records that `node` registered. No user made the request, so the actor is
/// `0`, the convention for one that is not a user. A failed audit write is
/// logged and the registration stands: the node already holds its credential.
async fn audit_node_registered(
    app_state: &NodeAppState,
    node: &temps_entities::nodes::Model,
    peer: std::net::SocketAddr,
) {
    let audit = crate::handlers::audit::NodeRegisteredAudit {
        context: AuditContext {
            user_id: 0,
            ip_address: Some(peer.ip().to_string()),
            user_agent: format!("temps-agent/node-{}", node.id),
        },
        node_id: node.id,
        name: node.name.clone(),
        role: node.role.clone(),
        address: node.address.clone(),
    };
    if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
        error!(node_id = node.id, %error, "a node registered but its audit record failed");
    }
}

async fn register_node_inner(
    State(app_state): State<Arc<NodeAppState>>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    node_api_peer: Option<std::net::SocketAddr>,
    Json(request): Json<RegisterNodeApiRequest>,
) -> Result<impl IntoResponse, Problem> {
    check_enrollment_rate(&app_state, addr.ip(), &request.name)?;
    // Rejected before the enrollment token is touched, so a corrected
    // request can still use it.
    let overlay_network_name = request
        .overlay_network_name
        .as_deref()
        .map(str::trim)
        .map(|name| {
            temps_network::overlay_name::validate_overlay_network_name(name)
                .map(|()| name.to_owned())
                .map_err(|e| {
                    problemdetails::new(StatusCode::BAD_REQUEST)
                        .with_title("Invalid Overlay Network Name")
                        .with_detail(e.to_string())
                })
        })
        .transpose()?;
    let settings = enrollment_settings(&app_state).await?;
    let authorized = authorize_enrollment(
        &app_state,
        &settings,
        request.join_token.as_deref(),
        request.name.trim(),
        request.labels.as_ref(),
        node_api_peer.map(|peer| peer.ip()),
    )
    .await?;
    let provided_token = authorized.join_token;
    // The enrollment token this node registered with, when it was one: a
    // token minted for a node pairing links the pairing to the node.
    let enrollment_token_id = authorized.token.as_ref().map(|token| token.id);

    if settings.multi_node.require_mtls && request.csr_pem.is_none() {
        warn!(
            node = %request.name,
            "Node registration rejected: this cluster requires mTLS but no CSR was supplied"
        );
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Node Certificate Required")
            .with_detail(
                "This cluster requires mTLS. Upgrade the Temps CLI and re-run `temps join` so the worker can generate a key and certificate signing request.",
            ));
    }

    let token_hash = sha256_hex(&request.token);

    // ── Address validation (SSRF guard) ──────────────────────────────────────
    // Reject private_address values in reserved/dangerous ranges before they
    // can be persisted and later used to build health-check URLs. Store the
    // normalized bare IP, not the raw request value: route_table.rs's
    // build_container_backend_addr appends its own port to whatever is
    // stored here (`format!("{private_addr}:{port}")`), so a port-suffixed
    // value persisted verbatim would corrupt every proxy backend address
    // built for this node.
    let private_address = registration_private_address(&app_state.node_service, &request).await?;

    // The `address` field is also user-supplied (used as the deployer agent URL).
    // Extract the host portion and apply the same check.
    {
        let raw_address = request.address.trim();
        // Strip URL scheme if present (e.g. "https://10.0.0.2:3100" -> "10.0.0.2:3100")
        let without_scheme = raw_address
            .strip_prefix("https://")
            .or_else(|| raw_address.strip_prefix("http://"))
            .unwrap_or(raw_address);
        // validate_node_private_address accepts host or host:port
        validate_node_private_address(without_scheme).map_err(|e| {
            warn!(
                "Node registration rejected: invalid address '{}': {}",
                raw_address, e
            );
            problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Node Address")
                .with_detail(e.to_string())
        })?;
    }

    // Encrypt the plaintext token so the control plane can authenticate
    // with the agent for remote deployments
    let token_encrypted = app_state
        .encryption_service
        .encrypt_in("nodes.token_encrypted", request.token.as_bytes())
        .map_err(|e| {
            error!("Failed to encrypt node token: {}", e);
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Internal Server Error")
                .with_detail("Failed to process node registration")
        })?;

    // Every modern CLI supplies a CSR. Treat that as an explicit request for
    // a per-node mTLS identity even while a cluster is in the migration window
    // where CSR-less legacy workers remain allowed. Fresh clusters additionally
    // set `require_mtls`, which rejects clients that cannot supply a CSR.
    let node_uses_mtls =
        node_registration_uses_mtls(settings.multi_node.require_mtls, request.csr_pem.is_some());

    let registered_address = if node_uses_mtls {
        mtls_agent_address(&request.address)
    } else {
        request.address.trim().to_string()
    };

    // Issue the certificate before persisting the node. If CA provisioning or
    // CSR validation fails, enrollment must not leave a ghost HTTPS node that
    // can never start its agent listener.
    let (cert_pem, ca_cert_pem) = if let Some(csr_pem) = request.csr_pem.as_ref() {
        let ca = crate::cluster_ca::ensure_cluster_ca(
            app_state.config_service.as_ref(),
            app_state.encryption_service.as_ref(),
        )
        .await
        .map_err(|e| cluster_ca_problem(&e))?;

        // Server-authoritative SANs: the node's reachable host (the IP the
        // control plane connects to) + its registered name. The worker's own
        // CSR SANs are discarded by sign_node_csr so one worker cannot mint a
        // certificate valid for another cluster identity.
        let mut allowed_sans = vec![request.name.trim().to_string()];
        for address in [&registered_address, &private_address] {
            let host = node_address_host(address);
            if !host.is_empty() && !allowed_sans.contains(&host) {
                allowed_sans.push(host);
            }
        }
        let signed =
            temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, csr_pem, &allowed_sans)
                .map_err(|e| {
                    problemdetails::new(StatusCode::BAD_REQUEST)
                        .with_title("Invalid CSR")
                        .with_detail(format!("Failed to sign certificate signing request: {}", e))
                })?;
        // Claim the token after CSR validation but before reserving addresses.
        // A losing concurrent claim must never create certificate history.
        // A worker that joined outbound only registers under its own mesh
        // address (ADR 055), and a node joining again re-registers under the
        // one it holds (ADR 060); the service re-checks the rest.
        let own = app_state
            .node_service
            .own_mesh_address(
                authorized.pairing_source,
                request.name.trim(),
                &private_address,
                node_api_peer.map(|peer| peer.ip()),
            )
            .await
            .map_err(Problem::from)?;
        claim_token_use(&app_state, provided_token, enrollment_token_id).await?;
        if let Err(error) = app_state
            .node_service
            .reserve_certificate_addresses(&ca.cert_pem, &allowed_sans, request.name.trim(), own)
            .await
        {
            if let Some(token_id) = enrollment_token_id {
                release_token_use(&app_state, token_id).await;
            }
            return Err(Problem::from(error));
        }
        (Some(signed.cert_pem), Some(ca.cert_pem))
    } else {
        (None, None)
    };

    if request.csr_pem.is_none() {
        claim_token_use(&app_state, provided_token, enrollment_token_id).await?;
    }

    let register_request = RegisterNodeRequest {
        name: request.name.trim().to_string(),
        token_hash,
        token_encrypted: Some(token_encrypted),
        address: registered_address,
        private_address,
        public_endpoint: request.public_endpoint,
        wg_public_key: request.wg_public_key,
        role: request.role.unwrap_or_else(|| "worker".to_string()),
        labels: request.labels.unwrap_or(serde_json::json!({})),
        edge_public_key: request.edge_public_key,
        architecture: normalize_reported_platform(request.architecture.as_deref()),
        // Hash the proof-of-possession token (if any) so the service can
        // constant-time compare it against the stored hash. (ADR-020 WS-1.2.)
        prior_token_hash: request.prior_token.as_deref().map(sha256_hex),
        name_bound: authorized
            .token
            .as_ref()
            .is_some_and(|token| token.bound_node_name.is_some()),
    };

    // The service refuses a node claiming the control plane's own identity
    // and links a paired node (ADR 048 D2b) to its pairing, undoing the
    // registration if that fails.
    let context = RegistrationContext {
        pairing_token_id: enrollment_token_id,
        control_plane_hosts: settings
            .external_url
            .as_deref()
            .map(node_address_host)
            .into_iter()
            .collect(),
        node_api_peer: node_api_peer.map(|peer| peer.ip()),
    };
    let node = match app_state
        .node_service
        .register_with_context(register_request, &context)
        .await
    {
        Ok(node) => node,
        Err(error) => {
            // No certificate is returned on registration failure. Restore
            // the token claim so a corrected request can retry enrollment.
            if let Some(token_id) = enrollment_token_id {
                release_token_use(&app_state, token_id).await;
            }
            return Err(Problem::from(error));
        }
    };

    info!(node_id = node.id, name = %node.name, "Node registered successfully");

    // Anonymous telemetry: a worker node joined. Only the non-identifying role
    // label is sent (e.g. "worker") — never the node name, address, or keys.
    app_state.telemetry.report(
        temps_core::telemetry::TelemetryEvent::new(
            temps_core::telemetry::TelemetryEventKind::WorkerNodeJoined,
        )
        .with("role", node.role.clone()),
    );

    // ── Multi-host networking: best-effort overlay setup ──
    //
    // Persist the node's reachable underlay address (private_address is what
    // other nodes will tunnel to via VXLAN), then ask the allocator to
    // assign a compute_cidr from the cluster pool. Both are best-effort —
    // failures here MUST NOT break the join flow. The agent's network_sync
    // loop polls /network/peers indefinitely and will pick up the
    // allocation as soon as it lands, so a transient failure self-heals.
    app_state
        .node_service
        .record_underlay_address(node.id, node.private_address.as_str())
        .await;
    // ADR 056: record what the machine already uses first, so the allocation
    // below avoids it, and move an existing never-applied allocation off it.
    if let Some(name) = overlay_network_name.as_deref() {
        app_state
            .node_service
            .record_overlay_network_name(node.id, name)
            .await;
    }
    if let Some(reports) = request.occupied_ranges {
        let ranges = occupied_ranges_from_report(Some(node.id), reports);
        if let Err(error) = app_state
            .node_service
            .record_occupied_ranges(node.id, ranges)
            .await
        {
            warn!(node_id = node.id, %error, "could not record the node's occupied ranges");
        }
    }
    app_state.node_service.allocate_overlay_cidr(node.id).await;
    app_state
        .node_service
        .remediate_overlay_allocation(node.id)
        .await;
    enable_cluster_dns_for_worker(&app_state, &node, addr).await;
    audit_node_registered(&app_state, &node, addr).await;

    Ok((
        StatusCode::CREATED,
        Json(RegisterNodeResponse {
            id: node.id,
            name: node.name,
            status: node.status,
            message: "Node registered successfully. Send heartbeats to stay active.".to_string(),
            mtls_required: node_uses_mtls,
            cert_pem,
            ca_cert_pem,
        }),
    ))
}

/// Body of `POST /internal/nodes/mesh-enroll` (ADR 055).
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct MeshEnrollApiRequest {
    /// The name the worker will register under.
    pub name: String,
    /// Enrollment token, as for `/internal/nodes/register`.
    pub join_token: Option<temps_core::secret_string::SecretString>,
    /// The worker's base64 WireGuard public key. The private key never
    /// leaves the worker.
    pub wg_public_key: String,
    /// Scheduling labels the worker will register with; checked against the
    /// token's bound labels and carried over to the pairing's token.
    pub labels: Option<serde_json::Value>,
    /// Proof that the worker is the node holding `wg_public_key` under
    /// `name`, sent only when it joins the control plane it already belongs
    /// to (ADR 060): `temps_core::node_pki::rejoin_proof`, an HMAC keyed by
    /// the hash of its current agent token over the name, the key and this
    /// `join_token`. With it the node is updated in place instead of refused
    /// for a key in use. Never stored.
    #[serde(default)]
    pub rejoin_proof: Option<temps_core::secret_string::SecretString>,
}

/// What a worker that joins outbound only needs to bring its end of the mesh
/// up and register over it (ADR 055): a pairing code without its secret.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MeshEnrollResponse {
    /// The pairing created for the worker; `None` when it joins again as the
    /// node it already is (`rejoined_node_id`).
    pub pairing_id: Option<i32>,
    /// The node this worker already is on this control plane, when it proved
    /// it and joins again (ADR 060): it keeps its mesh key and address, and
    /// registering with `join_token` updates that node in place.
    #[serde(default)]
    pub rejoined_node_id: Option<i32>,
    /// With `rejoined_node_id`: `temps_core::node_pki::rejoin_ack` over the
    /// worker's proof, keyed by the node's agent token hash. The worker
    /// checks it before treating this as the control plane it belongs to.
    #[serde(default)]
    pub rejoin_ack: Option<String>,
    /// The name the join token is bound to.
    pub name: String,
    pub control_plane_public_key: String,
    /// `ip:port` the worker dials.
    pub control_plane_endpoint: String,
    /// The control plane's mesh address; the node API listens there.
    pub control_plane_address: String,
    /// The worker's mesh address, reserved for it. It registers under it.
    pub node_address: String,
    pub prefix_len: u8,
    /// The mesh UDP port.
    pub listen_port: u16,
    /// TCP port of the node API on the control plane's mesh address.
    pub node_api_port: u16,
    /// SHA-256 fingerprint of the cluster CA the node API presents.
    pub ca_fingerprint: String,
    /// Single-use join token bound to `name`. A new pairing's is accepted
    /// only over the mesh node API from `node_address`.
    pub join_token: String,
    /// When the pairing and its token expire (RFC 3339).
    pub expires_at: String,
}

/// Enroll a worker on the WireGuard mesh with no address of its own (ADR 055)
///
/// The worker sends its WireGuard public key with a join token; the control
/// plane reserves it a mesh address and answers with what it needs to dial
/// the control plane and register over the mesh node API.
#[utoipa::path(
    tag = "Nodes",
    post,
    path = "/internal/nodes/mesh-enroll",
    request_body = MeshEnrollApiRequest,
    responses(
        (status = 201, description = "Pairing created, or the worker proved it is the node it joins again as; register over the mesh next", body = MeshEnrollResponse),
        (status = 400, description = "Invalid name or WireGuard key"),
        (status = 403, description = "Missing, unknown or unusable join token"),
        (status = 409, description = "Mesh off or not ready, control plane not dialable, key in use (including a node's own key and name without its current agent credential), or too many pairings"),
        (status = 429, description = "Rate limited"),
        (status = 500, description = "Internal server error")
    )
)]
async fn mesh_enroll(
    State(app_state): State<Arc<NodeAppState>>,
    connect_info: ConnectInfo<std::net::SocketAddr>,
    request: Json<MeshEnrollApiRequest>,
) -> Result<impl IntoResponse, Problem> {
    let telemetry = app_state.telemetry.clone();
    let result = mesh_enroll_inner(State(app_state), connect_info, request).await;
    if let Err(problem) = &result {
        let title = problem.body.get("title").and_then(|t| t.as_str());
        if let Some(code) = node_join_failure_code(problem.status_code, title) {
            telemetry.report(
                temps_core::telemetry::TelemetryEvent::new(
                    temps_core::telemetry::TelemetryEventKind::WorkerNodeJoinFailed,
                )
                .with_failure(code),
            );
        }
    }
    result
}

async fn mesh_enroll_inner(
    State(app_state): State<Arc<NodeAppState>>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Json(request): Json<MeshEnrollApiRequest>,
) -> Result<impl IntoResponse, Problem> {
    use crate::services::node_pairing_admin::{
        NodePairingAdminError, NodePairingAdminService, OutboundEnrollmentKind,
    };

    check_enrollment_rate(&app_state, addr.ip(), &request.name)?;
    let name = request.name.trim();
    if !crate::services::node_service::is_valid_node_name(name) {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Node Name")
            .with_detail(format!(
                "Node name '{name}' is invalid: use at most 63 letters, digits, '-', '.' or '_'. \
                 Re-run `temps join` with `--name <name>`."
            )));
    }
    let settings = enrollment_settings(&app_state).await?;
    // Never over the mesh node API (the route is not served there), so a
    // pairing's own token is refused: it cannot start another pairing.
    let authorized = authorize_enrollment(
        &app_state,
        &settings,
        request
            .join_token
            .as_ref()
            .map(temps_core::secret_string::SecretString::expose),
        name,
        request.labels.as_ref(),
        None,
    )
    .await?;
    // The legacy shared token has no use count: on this route it could hold
    // every pending pairing slot forever, one fresh key at a time. Nothing
    // older calls mesh-enroll, so it takes enrollment tokens only.
    if authorized.token.is_none() {
        return Err(problemdetails::new(StatusCode::FORBIDDEN)
            .with_title("Enrollment Token Required")
            .with_detail(
                "Joining without an address needs a single-use node enrollment token, not \
                 the shared join token. Click Create join command in Settings → Worker \
                 Nodes and run the command it shows.",
            ));
    }
    let public_key = request.wg_public_key.trim();
    if !temps_wireguard::mesh::is_valid_public_key(public_key) {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid WireGuard Key")
            .with_detail(
                "wg_public_key is not a base64-encoded 32-byte WireGuard public key. Upgrade the \
                 Temps CLI on the worker and re-run `temps join`.",
            ));
    }
    // Refuse what the pairing would refuse before taking a use of the token.
    check_outbound_enrollment(&app_state).await?;

    let token_id = authorized.token.as_ref().map(|token| token.id);
    claim_token_use(&app_state, authorized.join_token, token_id).await?;
    let service = NodePairingAdminService::new(
        app_state.db.clone(),
        app_state.config_service.clone(),
        app_state.encryption_service.clone(),
        app_state.enrollment_token_service.clone(),
    );
    let enrollment = match service
        .start_outbound(
            name,
            public_key,
            authorized
                .token
                .as_ref()
                .and_then(|token| token.created_by_user_id),
            authorized
                .token
                .as_ref()
                .and_then(|token| token.bound_labels.clone()),
            request
                .rejoin_proof
                .as_ref()
                .map(|proof| crate::services::node_service::RejoinClaim {
                    proof: proof.expose(),
                    join_token: authorized.join_token,
                }),
        )
        .await
    {
        Ok(enrollment) => enrollment,
        Err(error) => {
            // A wrong node credential keeps the use it cost (ADR 060): each
            // guess at a node's credential spends a use of a join token.
            let wrong_credential = matches!(
                error,
                NodePairingAdminError::Rejoin(NodeError::RejoinNotProven {
                    proof_given: true,
                    ..
                })
            );
            if let Some(token_id) = token_id.filter(|_| !wrong_credential) {
                release_token_use(&app_state, token_id).await;
            }
            return Err(match error {
                NodePairingAdminError::Mesh { source, .. } => mesh_enroll_problem(source),
                other => crate::handlers::node_pairings::pairing_problem(other),
            });
        }
    };

    let context = AuditContext {
        // No user: a worker holding a join token. `0` is the codebase's
        // convention for an actor that isn't a user.
        user_id: 0,
        ip_address: Some(addr.ip().to_string()),
        user_agent: "temps-join/mesh-enroll".to_string(),
    };
    let (pairing_id, rejoined_node_id, rejoin_ack) = match &enrollment.kind {
        OutboundEnrollmentKind::Pairing(pairing) => {
            info!(
                node = %name,
                pairing = pairing.id,
                mesh_address = %enrollment.node_address,
                "worker enrolled on the WireGuard mesh with no address of its own"
            );
            let audit = crate::handlers::audit::NodePairingCreatedAudit {
                context,
                pairing_id: pairing.id,
                name: pairing.name.clone(),
                node_endpoint: None,
            };
            if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
                error!(%error, "mesh enrollment created a pairing but its audit record failed");
            }
            (Some(pairing.id), None, None)
        }
        OutboundEnrollmentKind::Rejoin { node_id, ack } => {
            info!(
                node = %name,
                node_id,
                mesh_address = %enrollment.node_address,
                "node joins its control plane again; it registers next to be updated in place"
            );
            let audit = crate::handlers::audit::NodeRejoinStartedAudit {
                context,
                node_id: *node_id,
                name: enrollment.name.clone(),
                mesh_address: enrollment.node_address.to_string(),
            };
            if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
                error!(%error, node_id, "a node started joining again but its audit record failed");
            }
            (None, Some(*node_id), ack.clone())
        }
    };

    let response = MeshEnrollResponse {
        pairing_id,
        rejoined_node_id,
        rejoin_ack,
        name: enrollment.name.clone(),
        control_plane_public_key: enrollment.control_plane_public_key,
        control_plane_endpoint: enrollment.control_plane_endpoint,
        control_plane_address: enrollment.control_plane_address.to_string(),
        node_address: enrollment.node_address.to_string(),
        prefix_len: enrollment.prefix_len,
        listen_port: enrollment.listen_port,
        node_api_port: enrollment.node_api_port,
        ca_fingerprint: enrollment.ca_fingerprint,
        join_token: enrollment.join_token.to_string(),
        expires_at: enrollment.expires_at.to_rfc3339(),
    };
    Ok((
        StatusCode::CREATED,
        // The body carries a join token.
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(response),
    ))
}

/// What identifies this control plane to a worker that already joined one
/// (ADR 060). Both values are public keys' digests or public keys, so they
/// are served without authentication.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PlaneIdentityResponse {
    /// SHA-256 fingerprint (hex) of the cluster CA every worker of this
    /// control plane pins. `None` before the first worker joined.
    pub ca_fingerprint: Option<String>,
    /// The control plane's WireGuard mesh public key. `None` while the mesh
    /// is off or not up yet.
    pub control_plane_wg_public_key: Option<String>,
    /// The cluster's VXLAN network ID (ADR 062), so a join can warn before
    /// spending its token when a device on the host already holds it. Not
    /// secret: it is in every overlay packet. `None` from an older plane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vxlan_vni: Option<u32>,
    /// The cluster's VXLAN UDP port, with `vxlan_vni`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vxlan_port: Option<u16>,
}

/// Identify this control plane to a joining worker (ADR 060)
///
/// `temps join` compares this with the cluster CA and control-plane mesh key
/// in the agent config it finds on the machine, before it sends the join
/// token: the same identity is a re-join of the same control plane, another
/// one is a move to another cluster.
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/internal/nodes/plane-identity",
    responses(
        (status = 200, description = "This control plane's identity", body = PlaneIdentityResponse),
        (status = 429, description = "Rate limited"),
        (status = 500, description = "Internal server error")
    )
)]
async fn plane_identity(
    State(app_state): State<Arc<NodeAppState>>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
) -> Result<impl IntoResponse, Problem> {
    if let Err(retry_after) = app_state.plane_identity_rate_limiter.check(addr.ip()) {
        warn!(ip = %addr.ip(), retry_after, "Plane identity rate-limited");
        return Err(problemdetails::new(StatusCode::TOO_MANY_REQUESTS)
            .with_title("Too Many Requests")
            .with_detail(format!(
                "Control-plane identity rate limit exceeded; retry in {retry_after}s"
            )));
    }
    let settings = app_state
        .config_service
        .get_settings()
        .await
        .map_err(|error| {
            error!(%error, "could not read settings for plane-identity");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Internal Server Error")
                .with_detail("the control plane could not read its settings; see its logs")
        })?;
    let ca_fingerprint = match settings.multi_node.cluster_ca_cert_pem.as_deref() {
        Some(pem) => match temps_core::node_pki::ca_fingerprint_sha256(pem) {
            Ok(fingerprint) => Some(fingerprint),
            Err(error) => {
                error!(%error, "the stored cluster CA certificate cannot be fingerprinted");
                return Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Cluster CA Unreadable")
                    .with_detail(
                        "The control plane's stored cluster CA certificate could not be read; \
                         see its logs.",
                    ));
            }
        },
        None => None,
    };
    let control_plane_wg_public_key =
        match app_state.node_service.published_mesh_control_plane().await {
            Ok(published) => published.map(|control_plane| control_plane.public_key),
            Err(error) => {
                error!(%error, "could not read the control plane's mesh key for plane-identity");
                return Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("WireGuard Mesh Error")
                    .with_detail(
                        "the control plane could not read the WireGuard mesh state; see its logs",
                    ));
            }
        };
    // Best-effort: the join only uses it for a warning.
    let vxlan = match app_state.node_service.cluster_network_config().await {
        Ok(row) => row.and_then(|config| {
            crate::handlers::network::VxlanEntry::from_config(&config)
                .map_err(
                    |reason| warn!(%reason, "invalid cluster VXLAN settings for plane-identity"),
                )
                .ok()
        }),
        Err(error) => {
            warn!(%error, "could not read the cluster VXLAN settings for plane-identity");
            None
        }
    };
    Ok(Json(PlaneIdentityResponse {
        ca_fingerprint,
        control_plane_wg_public_key,
        vxlan_vni: vxlan.map(|entry| entry.vni),
        vxlan_port: vxlan.map(|entry| entry.port),
    }))
}

/// Refuse a mesh enrollment the mesh state cannot take (ADR 055), before a
/// use of the join token is taken.
async fn check_outbound_enrollment(app_state: &NodeAppState) -> Result<(), Problem> {
    use crate::services::node_pairing_admin::NodePairingAdminError;
    let read_error = |error: temps_network::mesh::MeshError| {
        error!(%error, "could not read the WireGuard mesh state for a mesh enrollment");
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("WireGuard Mesh Error")
            .with_detail("the control plane could not read the WireGuard mesh state; see its logs")
    };
    if !app_state
        .node_service
        .mesh_is_enabled()
        .await
        .map_err(read_error)?
    {
        return Err(mesh_enroll_problem(
            temps_network::mesh::MeshError::Disabled,
        ));
    }
    let Some(control_plane) = app_state
        .node_service
        .published_mesh_control_plane()
        .await
        .map_err(read_error)?
    else {
        return Err(crate::handlers::node_pairings::pairing_problem(
            NodePairingAdminError::MeshNotReady,
        ));
    };
    if control_plane.endpoint.is_none() {
        return Err(crate::handlers::node_pairings::pairing_problem(
            NodePairingAdminError::ControlPlaneNotDialable,
        ));
    }
    Ok(())
}

/// Why a worker could not enroll on the mesh (ADR 055), and what to do.
fn mesh_enroll_problem(error: temps_network::mesh::MeshError) -> Problem {
    use temps_network::mesh::MeshError;
    match error {
        MeshError::Disabled => problemdetails::new(StatusCode::CONFLICT)
            .with_title("WireGuard Mesh Off")
            .with_detail(
                "A worker joins with no address of its own over the WireGuard mesh, which is \
                 off on this control plane. Turn it on (Settings > Worker Nodes > Over the \
                 internet) and re-run `temps join`, or join this worker with \
                 `temps join <url> <token> --private-address <worker-ip>`.",
            ),
        MeshError::PublicKeyInUse => problemdetails::new(StatusCode::CONFLICT)
            .with_title("WireGuard Key In Use")
            .with_detail(
                "This worker's WireGuard key already belongs to a cluster member or to a pending \
                 enrollment under another name. If an earlier `temps join` on this worker was \
                 interrupted, re-run it with the same node name to resume that enrollment, or \
                 cancel its pending pairing on the Worker Nodes page (or wait 30 minutes for it \
                 to expire) and re-run `temps join`. If this worker is already a node, remove it on \
                 the Worker Nodes page before joining it again. If its key was copied from \
                 another machine, delete `~/.temps/wireguard` on this worker and re-run \
                 `temps join`.",
            ),
        MeshError::TooManyPairings { limit } => problemdetails::new(StatusCode::CONFLICT)
            .with_title("Too Many Pairings In Progress")
            .with_detail(format!(
                "{limit} workers are already joining. Wait for them to finish, cancel the ones \
                 you no longer need on the Worker Nodes page, or let them expire after 30 \
                 minutes, then re-run `temps join`."
            )),
        MeshError::Exhausted { cidr } => problemdetails::new(StatusCode::CONFLICT)
            .with_title("WireGuard Mesh Pool Full")
            .with_detail(format!(
                "The WireGuard mesh pool {cidr} has no free address for this worker. Remove \
                 nodes you no longer need, cancel pending pairings on the Worker Nodes page, or \
                 move the mesh to a larger pool while no node is on it."
            )),
        MeshError::InvalidPublicKey => problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid WireGuard Key")
            .with_detail(
                "wg_public_key is not a base64-encoded 32-byte WireGuard public key. Upgrade the \
                 Temps CLI on the worker and re-run `temps join`.",
            ),
        other => crate::handlers::node_pairings::problem(other),
    }
}

/// A worker's heartbeat-reported disk health as its `node.*` metric points,
/// labelled with its node id so the per-node disk-health alert rules and the
/// node detail's Disk health card read it exactly like the control plane's
/// own. A malformed report (a mismatched agent version) is logged and yields
/// no points; the heartbeat still succeeds.
fn worker_disk_health_points(
    node_id: i32,
    report: serde_json::Value,
) -> Vec<temps_metrics::MetricPoint> {
    use temps_metrics::collector::disk_health::DiskHealthReport;

    let report: DiskHealthReport = match serde_json::from_value(report) {
        Ok(report) => report,
        Err(e) => {
            warn!(node_id, error = %e, "ignoring malformed disk_health in heartbeat from node {}", node_id);
            return Vec::new();
        }
    };
    let config = temps_metrics::CollectorConfig::new(
        node_id,
        temps_metrics::SourceKind::Node,
        String::new(),
    )
    .with_node_id(node_id);
    report.points(&config, chrono::Utc::now())
}

/// ADR-135 §9: a worker that refuses something different now. Not a
/// guarantee (whoever edits the file can edit this too), but it puts the
/// change in front of the other administrators. Marked as recorded only once
/// the row exists: a write that fails is retried by the next heartbeat. If
/// only the mark fails, that heartbeat records it twice; the policy stored as
/// being recorded before the row is what still shows a node that went back
/// to the recorded one meanwhile.
async fn record_host_policy_change(
    app_state: &NodeAppState,
    node_id: i32,
    addr: std::net::SocketAddr,
    change: crate::services::node_service::NodeHostPolicyChange,
) {
    info!(
        node_id,
        node_name = %change.node_name,
        added = ?change.changes.added_capabilities,
        removed = ?change.changes.removed_capabilities,
        "Node's host policy changed"
    );
    let back_at_recorded = change.back_at_recorded;
    let audit = crate::handlers::audit::NodeHostPolicyChangedAudit {
        context: AuditContext {
            user_id: 0,
            ip_address: Some(addr.ip().to_string()),
            user_agent: format!("temps-agent/node-{}", change.node_id),
        },
        node_id: change.node_id,
        node_name: change.node_name,
        current: change.current,
        changes: change.changes,
    };
    // A node back at the recorded policy keeps the one being recorded as it
    // is: that is the one this event is measured from, until the event is
    // stored.
    if !back_at_recorded {
        if let Err(error) = app_state
            .node_service
            .mark_host_policy_recording(node_id, &audit.current)
            .await
        {
            warn!(node_id, %error, "Could not prepare the record of the node's host policy change; its next heartbeat retries");
            return;
        }
    }
    if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
        error!(
            node_id,
            %error,
            "Could not record the node's host policy change in the audit log; its next heartbeat retries"
        );
        return;
    }
    if let Err(error) = app_state
        .node_service
        .mark_host_policy_recorded(node_id, &audit.current)
        .await
    {
        warn!(node_id, %error, "Could not mark the node's host policy change as recorded; its next heartbeat records it again");
    }
}

/// Receive a heartbeat from a worker node
#[utoipa::path(
    tag = "Nodes",
    post,
    path = "/internal/nodes/{node_id}/heartbeat",
    params(
        ("node_id" = i32, Path, description = "Node ID")
    ),
    request_body = HeartbeatApiRequest,
    responses(
        (status = 200, description = "Heartbeat received", body = HeartbeatResponse),
        (status = 400, description = "Invalid heartbeat payload", ),
        (status = 401, description = "Unauthorized", ),
        (status = 404, description = "Node not found", ),
        (status = 500, description = "Internal server error", )
    )
)]
async fn node_heartbeat(
    State(app_state): State<Arc<NodeAppState>>,
    headers: HeaderMap,
    // Same source as `register_node`: the router is served with
    // `into_make_service_with_connect_info`, so the peer address is always
    // present in production and injected by `MockConnectInfo` in tests. Needed
    // for the architecture-change audit — without it, an operator repointing a
    // daemon and something impersonating the node produce identical records.
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    // The node state stream (ADR-055 §7). Layered onto the node routes by
    // `temps serve`; absent elsewhere, where instance reports are ignored.
    node_state: Option<axum::Extension<Arc<crate::services::NodeStateService>>>,
    Path(node_id): Path<i32>,
    Json(request): Json<HeartbeatApiRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Verify the node's token
    let token = extract_bearer_token(&headers)?;

    // Get the node and verify token hash
    let node = app_state
        .node_service
        .get_by_id(node_id)
        .await
        .map_err(Problem::from)?;

    let token_hash = sha256_hex(&token);
    if !constant_time_eq(node.token_hash.as_bytes(), token_hash.as_bytes()) {
        warn!(node_id, "Invalid heartbeat token");
        return Err(problemdetails::new(StatusCode::UNAUTHORIZED)
            .with_title("Invalid Token")
            .with_detail(format!("Invalid authentication token for node {}", node_id)));
    }

    // Capture previous status before the heartbeat updates it
    let was_offline = node.status == "offline";

    let capacity = request.capacity.unwrap_or(serde_json::json!({}));
    // Kept aside for the metrics series: `capacity` is moved into the request
    // below, and the store is optional, so only pay for the clone when set.
    let metrics_capacity = app_state.metrics_store.as_ref().map(|_| capacity.clone());
    let disk_health = request.disk_health;

    let heartbeat = HeartbeatRequest {
        capacity,
        labels: request.labels,
        architecture: normalize_reported_platform(request.architecture.as_deref()),
        dns_resolver: request.dns_resolver.map(dns_resolver_heartbeat_update),
        docker_socket_projects: request.docker_socket_projects.clone(),
        public_ingress: request
            .public_ingress
            .map(|ingress| {
                crate::services::node_service::PublicIngressHeartbeatUpdate::validated(
                    ingress.running,
                    ingress.last_error,
                    ingress.certificate_count,
                    ingress.route_count,
                    ingress.unsupported_route_count,
                    ingress.unsupported_reasons,
                )
            })
            .transpose()
            .map_err(Problem::from)?,
        overlay: request
            .overlay
            .and_then(|overlay| overlay_heartbeat_update(node_id, overlay)),
        occupied_ranges: request
            .occupied_ranges
            .map(|reports| occupied_ranges_from_report(Some(node_id), reports)),
        deployments_without_resolver: request.deployments_without_resolver,
        overlay_vxlan_vni: reported_vxlan_vni(node_id, request.overlay_vxlan_vni),
    };

    let changes = app_state
        .node_service
        .heartbeat(node_id, heartbeat)
        .await
        .map_err(Problem::from)?;

    // A Docker restart can hand the node's service containers new overlay
    // addresses; move the records that still name the old ones. A failure is
    // logged, not returned: the agent resends the addresses periodically.
    if let Some(addresses) = request.overlay_addresses {
        let observed: Vec<(String, String)> = addresses
            .into_iter()
            .map(|a| (a.container_name, a.ip))
            .collect();
        // Standalone services keep their address in their parameters, not
        // in a member row: the providers plugin follows those.
        // Only addresses inside the node's own overlay subnet, and followed
        // in the background: the acknowledgement does not wait for it, and
        // its deadline cannot cut a move short between record and alarm.
        if let Some(queue) = app_state.service_address_follower.as_ref() {
            let parsed = crate::services::node_service::addresses_within_compute_cidr(
                node_id,
                changes.compute_cidr.as_deref(),
                crate::services::node_service::parse_observed_addresses(&observed),
            );
            // Even empty: it replaces a report still waiting, so an older
            // one never runs after it.
            queue.submit(node_id, parsed, request.overlay_addresses_observed.clone());
        }
        if let Err(error) = app_state
            .node_service
            .follow_member_addresses(node_id, changes.compute_cidr.as_deref(), observed)
            .await
        {
            warn!(node_id, %error, "could not follow the node's container overlay addresses");
        }
    }

    // Only an accepted heartbeat (valid token, known node) reaches the store.
    // Written in a background task so a slow metrics store can never delay the
    // acknowledgement the agent is waiting on. The number of concurrent writes
    // is capped: when the store falls behind the heartbeat rate the sample is
    // skipped (counted and logged), since the node's next heartbeat supersedes
    // it.
    // The worker's disk health (#1618) rides in the same write.
    if let (Some(store), Some(capacity)) = (app_state.metrics_store.clone(), metrics_capacity) {
        let disk_health_points = disk_health
            .map(|report| worker_disk_health_points(node_id, report))
            .unwrap_or_default();
        temps_metrics::node_capacity::spawn_record_heartbeat(
            store,
            node_id,
            capacity,
            disk_health_points,
        );
    } else if disk_health.is_some() {
        tracing::debug!(
            node_id,
            "no metrics store configured; dropping worker disk health report"
        );
    }

    // The architecture decides where images are placed and is supplied by the
    // node itself, so a change is an event an operator may need to explain
    // later — a repointed daemon, or something impersonating the node. The
    // heartbeat is unauthenticated in the user sense (a node token, not a
    // session), hence no user context.
    if let Some(change) = changes.architecture {
        let audit = NodeArchitectureChangedAudit {
            context: AuditContext {
                // No user: this is a node authenticating with its own token,
                // not a session. `0` is the codebase's convention for an
                // actor that isn't a user (see the failed-login audit).
                user_id: 0,
                // The peer that sent the heartbeat. This is the field that
                // separates "an operator repointed this node's daemon" from
                // "something else is reporting as this node" — the reason the
                // change is audited at all.
                ip_address: Some(addr.ip().to_string()),
                user_agent: format!("temps-agent/node-{}", change.node_id),
            },
            node_id: change.node_id,
            node_name: change.node_name,
            from: change.from,
            to: change.to,
        };
        if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log: {}", e);
        }
    }

    if let Some(change) = changes.host_policy {
        record_host_policy_change(&app_state, node_id, addr, change).await;
    }

    // Labels decide placement, so other labels are only a request (ADR-124).
    if let Some(labels) = changes.label_request {
        info!(
            node_id,
            node_name = %node.name,
            changes = labels.changes.len() + labels.omitted,
            "Node asks for other scheduling labels"
        );
        let audit = NodeLabelsRequestedAudit {
            context: AuditContext {
                user_id: 0,
                ip_address: Some(addr.ip().to_string()),
                user_agent: format!("temps-agent/node-{node_id}"),
            },
            node_id,
            node_name: node.name.clone(),
            changes: labels.changes,
            omitted: labels.omitted,
        };
        if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
            error!(node_id, "Failed to create audit log: {}", e);
        }
    }

    // The node just came back: it was offline and this heartbeat flipped it to
    // active. Alert operators (recovery counterpart to the node-offline alert).
    if was_offline {
        info!(node_id, node_name = %node.name, "Node recovered (offline -> active)");
        if let Some(ref alarm_service) = app_state.alarm_service {
            crate::services::node_health::notify_node_recovered(node_id, &node.name, alarm_service)
                .await;
        }
    }

    // Instance reports of the node runtime: written only when they changed.
    // A failure is the plane's to report; the response tells the node
    // whether they were recorded, so it resends what was not on its next
    // beat, and the heartbeat itself still succeeds.
    let instances_accepted = ingest_instance_reports(
        node_state
            .as_ref()
            .map(|axum::Extension(service)| service.as_ref()),
        node_id,
        request.instances.as_deref(),
    )
    .await;

    // Reconcile container state when the agent sends its inventory.
    // This happens on the first heartbeat after agent startup/reconnect.
    if let Some(containers) = request.containers {
        let container_ids: Vec<String> =
            containers.iter().map(|c| c.container_id.clone()).collect();

        info!(
            node_id,
            container_count = container_ids.len(),
            was_offline,
            "Received container inventory from agent, reconciling"
        );

        match app_state
            .node_service
            .reconcile_containers(node_id, &container_ids)
            .await
        {
            Ok(stale_count) => {
                if stale_count > 0 {
                    info!(
                        node_id,
                        stale_count,
                        "Reconciliation: marked {} stale DB record(s) as deleted",
                        stale_count
                    );
                }
            }
            Err(e) => {
                error!(node_id, "Container reconciliation failed: {}", e);
            }
        }
    }

    Ok(Json(HeartbeatResponse::received(
        instances_accepted,
        changes.labels_pending,
        changes.labels_refused,
    )))
}

impl HeartbeatResponse {
    /// The answer to an accepted heartbeat, with the settings a node follows.
    fn received(
        instances_accepted: bool,
        labels_pending: bool,
        labels_refused: Option<String>,
    ) -> Self {
        Self {
            status: "ok".to_string(),
            message: "Heartbeat received".to_string(),
            instances_accepted,
            labels_pending,
            labels_refused,
            private_server: temps_core::outbound::is_private_server(),
        }
    }
}

/// Record a heartbeat's instance reports. `true` only when there were
/// reports and every one was ingested; otherwise the node must not consider
/// them delivered (it suppresses a report it believes delivered until it
/// changes, so an unacknowledged loss would never be resent).
async fn ingest_instance_reports(
    node_state: Option<&crate::services::NodeStateService>,
    node_id: i32,
    reports: Option<&[temps_workload::stream::InstanceReport]>,
) -> bool {
    let Some(reports) = reports.filter(|reports| !reports.is_empty()) else {
        return false;
    };
    let Some(node_state) = node_state else {
        tracing::debug!(
            node_id,
            count = reports.len(),
            "instance reports not recorded: no node state stream in this process"
        );
        return false;
    };
    match node_state.ingest(node_id, reports).await {
        Ok(changed) => {
            if changed > 0 {
                tracing::debug!(node_id, changed, "recorded instance reports");
            }
            true
        }
        Err(e) => {
            warn!(
                node_id,
                count = reports.len(),
                "instance reports were not recorded; the node will resend them: {}",
                e
            );
            false
        }
    }
}

/// Return the route table for edge CDN nodes.
///
/// Lists all active environment domains with their project/environment IDs
/// and whether they serve static files. Edge nodes poll this endpoint to
/// know which domains they should handle.
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/internal/edge/routes",
    responses(
        (status = 200, description = "Edge route table", body = EdgeRoutesResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    )
)]
async fn edge_routes(
    State(app_state): State<Arc<NodeAppState>>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Problem> {
    // Verify bearer token belongs to a registered node
    let token = extract_bearer_token(&headers)?;
    let token_hash = sha256_hex(&token);

    let edge_routes =
        EdgeRouteService::new(app_state.db.clone(), app_state.encryption_service.clone());
    let node = edge_routes
        .node_for_token_hash(&token_hash)
        .await?
        .ok_or_else(|| {
            problemdetails::new(StatusCode::UNAUTHORIZED)
                .with_title("Invalid Token")
                .with_detail("No node found with this token")
        })?;

    // Final auth decision via constant-time compare, consistent with the other
    // node-token handlers (the DB lookup above already matched, but keep the
    // comparison explicit and timing-safe).
    if !constant_time_eq(node.token_hash.as_bytes(), token_hash.as_bytes()) {
        return Err(problemdetails::new(StatusCode::UNAUTHORIZED)
            .with_title("Invalid Token")
            .with_detail("No node found with this token"));
    }

    // WS-3.4 (netiso-6): only an ACTIVE node may pull the route table. A
    // draining/drained/offline node is being retired and must stop receiving
    // fresh routes; a deleted node's row is already gone (so the token won't
    // match at all). Without this gate, a decommissioned node's still-valid
    // token keeps pulling the full edge route table indefinitely. Log the real
    // reason, return an opaque 401.
    if node.status != "active" {
        warn!(
            node_id = node.id,
            node_name = %node.name,
            status = %node.status,
            "Edge routes: rejecting token for non-active node"
        );
        return Err(problemdetails::new(StatusCode::UNAUTHORIZED)
            .with_title("Invalid Token")
            .with_detail("Node is not active"));
    }

    info!(
        "Edge node {} ({}) requested route table",
        node.id, node.name
    );

    let table = edge_routes.route_table(&node).await?;

    // Use a simple counter based on the current timestamp as version
    let version = chrono::Utc::now().timestamp() as u64;

    Ok(Json(EdgeRoutesResponse {
        routes: table.routes,
        version,
        certificates: table.certificates,
    }))
}

/// Synthetic node entry for the control plane itself. The CP is always a
/// scheduling target (`NodeAssignment::Local`), but it is not a row in the
/// `nodes` table; containers placed there are stored with `node_id = NULL`.
/// Surfacing it as node `0` makes those containers visible in the node list /
/// per-node views instead of silently invisible (ADR-020 observability).
fn control_plane_node_response(app_state: &NodeAdminState) -> NodeInfoResponse {
    // The CP self-samples its own host metrics in the 60s health loop (it isn't
    // a worker agent, so it has no heartbeat). Surface them like any node;
    // empty until the first sample lands.
    let (capacity, last_heartbeat) =
        match crate::services::node_health::latest_control_plane_metrics() {
            Some((cap, sampled_at)) => (cap, Some(sampled_at.to_rfc3339())),
            None => (serde_json::json!({}), None),
        };
    NodeInfoResponse {
        id: CONTROL_PLANE_NODE_ID,
        name: "control-plane".to_string(),
        address: "local".to_string(),
        private_address: "127.0.0.1".to_string(),
        role: "control-plane".to_string(),
        status: "active".to_string(),
        labels: serde_json::json!({}),
        reported_labels: None,
        capacity,
        // The control plane is a scheduling target like any node, so it must
        // advertise the platform its own Docker daemon runs — otherwise the
        // console shows every worker's architecture but a blank for the one
        // machine that builds the images.
        //
        // Only the *confirmed* platform: `get_native_platform()` falls back to
        // this binary's architecture, which would show the wrong value to the
        // one person debugging a mixed cluster. The UI renders `None` as
        // "Unknown", which is the honest answer until the daemon answers.
        architecture: app_state.image_builder.discovered_platform(),
        last_heartbeat,
        created_at: chrono::Utc::now().to_rfc3339(),
        build_limits: Default::default(),
        // The control plane has no per-node build limits.
        build_limits_revision: "0".to_string(),
        public_ingress_enabled: false,
        public_ingress_running: None,
        public_ingress_last_error: None,
        public_ingress_certificate_count: None,
        public_ingress_route_count: None,
        public_ingress_unsupported_route_count: None,
        public_ingress_unsupported_reasons: Vec::new(),
        public_ingress_lease_secs: None,
        public_ingress_effective_lease_secs: temps_core::worker_ingress::INGRESS_LEASE_SECS,
        // The control plane's overlay is shown under Cluster network.
        compute_cidr: None,
        overlay_status: None,
        overlay_last_error: None,
        overlay_remediation: None,
        // Never removed, so nothing to count for its removal.
        serving_containers: None,
        live_sandboxes: None,
        hosted_services: None,
        placement_block: None,
    }
}

/// List all registered nodes (admin — session auth via RequireAuth)
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/internal/nodes",
    responses(
        (status = 200, description = "List of nodes", body = NodeListResponse),
        (status = 401, description = "Unauthorized", ),
        (status = 500, description = "Internal server error", )
    ),
    security(("bearer_auth" = []))
)]
async fn admin_list_nodes(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let nodes = app_state
        .node_service
        .list_all()
        .await
        .map_err(Problem::from)?;
    // What is on each node decides how the console offers its removal. A
    // count that cannot be read leaves the field unset (the console then
    // offers the drain-first flow) rather than failing the whole list.
    let serving = match app_state.node_service.serving_container_counts().await {
        Ok(counts) => Some(counts),
        Err(error) => {
            warn!(%error, "could not count the containers serving from each node");
            None
        }
    };
    let sandboxes = match app_state.node_service.live_sandbox_counts().await {
        Ok(counts) => Some(counts),
        Err(error) => {
            warn!(%error, "could not count the live sandboxes on each node");
            None
        }
    };
    let mut hosted = match app_state.node_service.hosted_services_by_node().await {
        Ok(by_node) => Some(by_node),
        Err(error) => {
            warn!(%error, "could not read the managed services on each node");
            None
        }
    };

    let mut node_responses: Vec<NodeInfoResponse> = nodes
        .into_iter()
        .map(|n| NodeInfoResponse {
            placement_block: NodePlacementBlockResponse::of(&n),
            hosted_services: hosted.as_mut().map(|by_node| {
                by_node
                    .remove(&n.id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(HostedServiceResponse::from)
                    .collect()
            }),
            serving_containers: serving
                .as_ref()
                .map(|counts| counts.get(&n.id).map_or(0, |&count| count as u64)),
            live_sandboxes: sandboxes
                .as_ref()
                .map(|counts| counts.get(&n.id).copied().unwrap_or(0)),
            id: n.id,
            name: n.name,
            address: n.address,
            private_address: n.private_address,
            role: n.role,
            status: n.status,
            labels: n.labels,
            reported_labels: n.reported_labels,
            capacity: n.capacity,
            build_limits_revision: crate::services::node_service::build_limits_revision(
                n.build_limits.as_ref(),
            ),
            build_limits: n
                .build_limits
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
            architecture: n.architecture,
            last_heartbeat: n.last_heartbeat.map(|t| t.to_rfc3339()),
            created_at: n.created_at.to_rfc3339(),
            public_ingress_enabled: n.public_ingress_enabled,
            public_ingress_running: n.public_ingress_running,
            public_ingress_last_error: n.public_ingress_last_error,
            public_ingress_certificate_count: n.public_ingress_certificate_count,
            public_ingress_route_count: n.public_ingress_route_count,
            public_ingress_unsupported_route_count: n.public_ingress_unsupported_route_count,
            public_ingress_unsupported_reasons: serde_json::from_value(
                n.public_ingress_unsupported_reasons,
            )
            .unwrap_or_default(),
            public_ingress_lease_secs: n.public_ingress_lease_secs,
            public_ingress_effective_lease_secs:
                temps_core::worker_ingress::granted_ingress_lease_secs(n.public_ingress_lease_secs),
            compute_cidr: n.compute_cidr,
            overlay_status: n.overlay_status,
            overlay_last_error: n.overlay_last_error,
            overlay_remediation: n.overlay_remediation,
        })
        .collect();

    // Always surface the control plane itself as a node so containers it runs
    // (the `Local` scheduling slot, stored with node_id = NULL) are visible.
    node_responses.insert(0, control_plane_node_response(&app_state));

    let total = node_responses.len();
    Ok(Json(NodeListResponse {
        nodes: node_responses,
        total,
    }))
}

/// Get a specific node by ID (admin — session auth via RequireAuth)
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/internal/nodes/{node_id}",
    params(
        ("node_id" = i32, Path, description = "Node ID")
    ),
    responses(
        (status = 200, description = "Node details", body = NodeInfoResponse),
        (status = 401, description = "Unauthorized", ),
        (status = 404, description = "Node not found", ),
        (status = 500, description = "Internal server error", )
    ),
    security(("bearer_auth" = []))
)]
async fn admin_get_node(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Path(node_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    if node_id == CONTROL_PLANE_NODE_ID {
        return Ok(Json(control_plane_node_response(&app_state)));
    }
    let node = app_state
        .node_service
        .get_by_id(node_id)
        .await
        .map_err(Problem::from)?;
    let serving_containers = match app_state
        .node_service
        .serving_container_count(node.id)
        .await
    {
        Ok(count) => Some(count as u64),
        Err(error) => {
            warn!(node_id = node.id, %error, "could not count the containers serving from a node");
            None
        }
    };
    let live_sandboxes = match app_state.node_service.live_sandbox_count(node.id).await {
        Ok(count) => Some(count),
        Err(error) => {
            warn!(node_id = node.id, %error, "could not count the live sandboxes on a node");
            None
        }
    };
    let hosted_services = match app_state.node_service.hosted_services(node.id).await {
        Ok(hosted) => Some(
            hosted
                .into_iter()
                .map(HostedServiceResponse::from)
                .collect(),
        ),
        Err(error) => {
            warn!(node_id = node.id, %error, "could not read the managed services on a node");
            None
        }
    };

    Ok(Json(NodeInfoResponse {
        placement_block: NodePlacementBlockResponse::of(&node),
        serving_containers,
        live_sandboxes,
        hosted_services,
        id: node.id,
        name: node.name,
        address: node.address,
        private_address: node.private_address,
        role: node.role,
        status: node.status,
        labels: node.labels,
        reported_labels: node.reported_labels,
        capacity: node.capacity,
        build_limits_revision: crate::services::node_service::build_limits_revision(
            node.build_limits.as_ref(),
        ),
        build_limits: node
            .build_limits
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default(),
        architecture: node.architecture,
        last_heartbeat: node.last_heartbeat.map(|t| t.to_rfc3339()),
        created_at: node.created_at.to_rfc3339(),
        public_ingress_enabled: node.public_ingress_enabled,
        public_ingress_running: node.public_ingress_running,
        public_ingress_last_error: node.public_ingress_last_error,
        public_ingress_certificate_count: node.public_ingress_certificate_count,
        public_ingress_route_count: node.public_ingress_route_count,
        public_ingress_unsupported_route_count: node.public_ingress_unsupported_route_count,
        public_ingress_unsupported_reasons: serde_json::from_value(
            node.public_ingress_unsupported_reasons,
        )
        .unwrap_or_default(),
        public_ingress_lease_secs: node.public_ingress_lease_secs,
        public_ingress_effective_lease_secs: temps_core::worker_ingress::granted_ingress_lease_secs(
            node.public_ingress_lease_secs,
        ),
        compute_cidr: node.compute_cidr,
        overlay_status: node.overlay_status,
        overlay_last_error: node.overlay_last_error,
        overlay_remediation: node.overlay_remediation,
    }))
}

#[utoipa::path(
    tag = "Nodes",
    patch,
    path = "/internal/nodes/{node_id}/public-ingress",
    operation_id = "admin_set_node_public_ingress",
    request_body = SetNodePublicIngressRequest,
    responses(
        (status = 200, body = SetNodePublicIngressResponse),
        (status = 400, description = "Node is not a worker"),
        (status = 404, description = "Node not found")
    ),
    security(("bearer_auth" = []))
)]
async fn admin_set_node_public_ingress(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Path(node_id): Path<i32>,
    Json(request): Json<SetNodePublicIngressRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let node = app_state
        .node_service
        .set_public_ingress_enabled(node_id, request.enabled)
        .await
        .map_err(Problem::from)?;
    let audit = NodePublicIngressChangedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: None,
            user_agent: "temps-api".to_string(),
        },
        node_id,
        enabled: request.enabled,
    };
    if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
        error!(node_id, %error, "public ingress changed but audit record failed");
    }
    Ok(Json(SetNodePublicIngressResponse {
        node_id: node.id,
        enabled: node.public_ingress_enabled,
    }))
}

/// A worker's effective build limits.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct NodeBuildLimitsResponse {
    pub node_id: i32,
    /// Builds the node runs at once.
    pub concurrency: u16,
    /// How long a build may wait for a free slot, in seconds.
    pub queue_wait_seconds: u32,
    /// How long a build may run, in seconds.
    pub build_timeout_seconds: u32,
    /// True when no limits were saved for the node, so these are the
    /// defaults (and follow a future change of them).
    pub is_default: bool,
    /// Revision of the stored limits. Send it back as `expected_revision`
    /// when saving, so a save made by someone else since this read is not
    /// silently reverted.
    pub revision: String,
}

impl NodeBuildLimitsResponse {
    fn new(node_id: i32, current: crate::services::node_service::NodeBuildLimits) -> Self {
        Self {
            node_id,
            concurrency: current.limits.concurrency,
            queue_wait_seconds: current.limits.queue_wait_seconds,
            build_timeout_seconds: current.limits.build_timeout_seconds,
            is_default: current.is_default,
            revision: current.revision,
        }
    }
}

/// A worker's new build limits.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetNodeBuildLimitsRequest {
    #[serde(flatten)]
    pub limits: temps_deployer::build_protocol::BuildLimits,
    /// The `revision` the limits were read with. When set and the stored
    /// limits have changed since, the save is refused with 409 and nothing
    /// changes. When omitted the save is unconditional (older clients).
    #[serde(default)]
    pub expected_revision: Option<String>,
}

/// Read a worker node's effective build limits, and whether they are the
/// defaults. The control plane (node 0) has no per-node build limits and is
/// answered with a 400 that says so.
#[utoipa::path(
    tag = "Nodes", get, path = "/internal/nodes/{node_id}/build-limits",
    operation_id = "admin_get_node_build_limits",
    params(("node_id" = i32, Path, description = "Worker node ID")),
    responses((status = 200, description = "The worker's effective build limits, and whether they are the defaults", body = NodeBuildLimitsResponse),
        (status = 400, description = "The node is the control plane or not a worker"),
        (status = 401, description = "Unauthorized"), (status = 403, description = "Forbidden"),
        (status = 404, description = "Node not found"),
        (status = 500, description = "Stored limits are invalid or storage failed")),
    security(("bearer_auth" = []))
)]
async fn admin_get_node_build_limits(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Path(node_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    // The same permission as the write: the limits are part of the node's
    // settings, read back to confirm a change.
    permission_guard!(auth, SettingsWrite);
    let current = app_state.node_service.get_build_limits(node_id).await?;
    Ok(Json(NodeBuildLimitsResponse::new(node_id, current)))
}

#[utoipa::path(
    tag = "Nodes", put, path = "/internal/nodes/{node_id}/build-limits",
    operation_id = "admin_set_node_build_limits",
    request_body = SetNodeBuildLimitsRequest,
    params(("node_id" = i32, Path, description = "Worker node ID")),
    responses((status = 200, description = "The saved limits and their new revision", body = NodeBuildLimitsResponse),
        (status = 400, description = "Invalid limits, node role, or the control plane (node 0)"),
        (status = 401, description = "Unauthorized"), (status = 403, description = "Forbidden"),
        (status = 404, description = "Node not found"),
        (status = 409, description = "`expected_revision` is stale: the limits changed since they were read; nothing was saved"),
        (status = 500, description = "Storage failed")),
    security(("bearer_auth" = []))
)]
async fn admin_set_node_build_limits(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Path(node_id): Path<i32>,
    Json(request): Json<SetNodeBuildLimitsRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let limits = request.limits;
    let revision = app_state
        .node_service
        .set_build_limits(node_id, limits, request.expected_revision.as_deref())
        .await?;
    let audit = crate::handlers::audit::NodeBuildLimitsChangedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: None,
            user_agent: "temps-api".into(),
        },
        node_id,
        limits,
    };
    if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
        error!(node_id, %error, "Builder limits saved but audit failed");
    }
    Ok(Json(NodeBuildLimitsResponse::new(
        node_id,
        crate::services::node_service::NodeBuildLimits {
            limits,
            is_default: false,
            revision,
        },
    )))
}

/// Cluster-wide DNS resolver health (ADR-024): whether cluster DNS is
/// enabled, the total record count, and per-node resolver status as last
/// reported by each node's heartbeat. Lets an operator answer "is cluster
/// DNS actually healthy right now" without SSHing into a node to read logs.
///
/// Same permission as the other node visibility endpoints in this file
/// (`admin_list_nodes`, `admin_get_node`) — this is operational/infra
/// visibility, not a new privilege tier.
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/cluster/dns/status",
    responses(
        (status = 200, description = "Cluster DNS resolver health", body = ClusterDnsStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn cluster_dns_status(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);

    // Best-effort, matches `list_peers`: a transient settings-read hiccup
    // must not turn an operational status page into a 500 — default to the
    // safe-to-display side and let the per-node data (which is unaffected)
    // still answer the question.
    let cluster_dns_enabled = match app_state.config_service.get_settings().await {
        Ok(settings) => settings.cluster_dns.enabled,
        Err(e) => {
            warn!(
                "could not read cluster_dns setting: {}; defaulting to disabled",
                e
            );
            false
        }
    };

    let total_record_count = app_state
        .node_service
        .total_dns_record_count()
        .await
        .map_err(Problem::from)?;

    let nodes = app_state
        .node_service
        .list_all()
        .await
        .map_err(Problem::from)?;

    // Best-effort like the setting read above: a Docker or lookup failure
    // costs this list, not the resolver health the page exists for.
    let (deployments_without_resolver, deployments_without_resolver_error) = if cluster_dns_enabled
    {
        match app_state
            .resolver_coverage
            .deployments_without_resolver(&nodes)
            .await
        {
            Ok(list) => (list, None),
            Err(error) => {
                warn!("{}", error);
                (Vec::new(), Some(error.to_string()))
            }
        }
    } else {
        (Vec::new(), None)
    };

    let now = chrono::Utc::now();
    let node_entries = nodes
        .into_iter()
        .map(|n| {
            let proxy = internal_proxy_from_capacity(&n.capacity);
            NodeDnsStatusEntry {
                node_id: n.id,
                node_name: n.name,
                node_status: n.status,
                dns_resolver_running: n.dns_resolver_running,
                dns_resolver_tasks_alive: n.dns_resolver_tasks_alive,
                dns_resolver_last_sync_at: n.dns_resolver_last_sync_at.map(|t| t.to_rfc3339()),
                seconds_since_last_sync: n
                    .dns_resolver_last_sync_at
                    .map(|t| (now - t).num_seconds()),
                dns_resolver_consecutive_failures: n.dns_resolver_consecutive_failures,
                dns_resolver_last_error: n.dns_resolver_last_error,
                dns_resolver_record_count: n.dns_resolver_record_count,
                internal_proxy_listening: proxy.listening,
                internal_proxy_address: proxy.address,
                internal_proxy_error: proxy.error,
                internal_proxy_mode: proxy.mode,
                internal_proxy_listen_address: proxy.proxy_address,
                internal_proxy_redirect: proxy.redirect,
                internal_proxy_redirect_error: proxy.redirect_error,
            }
        })
        .collect();

    let name_conflicts = app_state
        .node_service
        .dns_name_conflicts()
        .await
        .map_err(Problem::from)?
        .into_iter()
        .map(DnsNameConflictEntry::from)
        .collect();

    Ok(Json(ClusterDnsStatusResponse {
        cluster_dns_enabled,
        total_record_count,
        nodes: node_entries,
        name_conflicts,
        deployments_without_resolver,
        deployments_without_resolver_error,
    }))
}

/// Whether this installation can run a workload anywhere, and if not, why.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NodeCapabilityResponse {
    /// Whether the control plane itself may run containers, builds and
    /// managed services (false in the `control-plane` serve profile).
    pub local_workloads: bool,
    /// Worker nodes that are active and heartbeating. Excludes the control
    /// plane, which `local_workloads` already reports.
    pub active_worker_nodes: u32,
    /// Whether a workload can be placed at all.
    pub schedulable: bool,
    /// Why nothing can be placed, when `schedulable` is false. Rendered
    /// verbatim by the client.
    pub reason: Option<String>,
    /// Console path that fixes it: where an operator joins a worker node.
    pub setup_path: String,
    /// Whether *this caller* can act on `setup_path`.
    ///
    /// The capability itself is readable by every authenticated session, but
    /// the remedy is not: the Worker Nodes page needs `SettingsRead` to list
    /// the node inventory and `SettingsWrite` to mint an enrollment token.
    /// Sending a caller without both to that page produces "Failed to load
    /// worker nodes" — an advertised fix that denies the user who followed it.
    /// Clients render a non-admin variant ("ask an administrator") when this
    /// is false rather than a dead link.
    pub can_manage_nodes: bool,
}

/// Whether `auth` can actually add a worker node, not merely learn that one is
/// needed.
///
/// Mirrors the guards the Worker Nodes surfaces already apply —
/// `permission_guard!(auth, SettingsRead)` on the node list in this module and
/// `permission_guard!(auth, SettingsWrite)` on enrollment-token creation — so
/// the console never advertises an action the API would refuse.
fn can_manage_worker_nodes(auth: &temps_auth::AuthContext) -> bool {
    auth.has_permission(&temps_auth::Permission::SettingsRead)
        && auth.has_permission(&temps_auth::Permission::SettingsWrite)
}

/// Report whether this install can schedule workloads.
///
/// A control plane with no local workloads and no joined worker node accepts
/// deploys it can never run. Rather than letting every surface learn that by
/// failing, this endpoint states it up front so the console can render an
/// onboarding state with a link to join a node — and so a client can tell
/// "not set up" apart from "not built", which a 404 or a 500 cannot.
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/nodes/capability",
    operation_id = "NodeCapabilityGet",
    responses(
        (status = 200, description = "Scheduling capability of this install", body = NodeCapabilityResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn node_capability(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
) -> Result<impl IntoResponse, Problem> {
    // Deliberately no permission beyond a session: this answers "can this
    // installation run anything at all", which every user who can open the
    // Projects page needs before they try to deploy. It discloses one
    // boolean, a count and a fixed remedy -- not the node inventory, which
    // stays behind SettingsRead on the list endpoint.
    //
    // Whether the caller can *act* on the remedy is a different question, and
    // one the client cannot answer on its own, so it is reported here.

    let capability = app_state
        .node_scheduler
        .scheduling_capability()
        .await
        .map_err(Problem::from)?;

    Ok(Json(NodeCapabilityResponse {
        local_workloads: capability.local_workloads,
        active_worker_nodes: capability.active_worker_nodes,
        schedulable: capability.schedulable,
        reason: capability.reason,
        setup_path: crate::services::NODE_SETUP_PATH.to_string(),
        can_manage_nodes: can_manage_worker_nodes(&auth),
    }))
}

/// List all containers running on a specific node
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/internal/nodes/{node_id}/containers",
    params(
        ("node_id" = i32, Path, description = "Node ID")
    ),
    responses(
        (status = 200, description = "Containers on this node", body = NodeContainerListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Node not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn admin_list_node_containers(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Path(node_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);

    // Verify the node exists (the synthetic control-plane node, id 0, has no row).
    if node_id != CONTROL_PLANE_NODE_ID {
        let _node = app_state
            .node_service
            .get_by_id(node_id)
            .await
            .map_err(Problem::from)?;
    }

    let on_node = (node_id != CONTROL_PLANE_NODE_ID).then_some(node_id);
    let containers: Vec<NodeContainerResponse> = app_state
        .node_service
        .containers_on_node(on_node)
        .await
        .map_err(|e| match e {
            NodeError::Database(e) => {
                error!("Failed to query containers for node {}: {}", node_id, e);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail("Failed to query node containers")
            }
            other => Problem::from(other),
        })?
        .into_iter()
        .map(NodeContainerResponse::from)
        .collect();

    let total = containers.len();
    Ok(Json(NodeContainerListResponse { containers, total }))
}

/// Create a `RemoteNodeDeployer` for stopping containers on a worker node.
/// Routes through the shared `cluster_ca::build_node_deployer` factory so an
/// `https://` node gets mutual TLS (ADR-020 WS-2.1) rather than a plain-HTTP
/// client the agent would reject under `require_mtls`. Returns `None` if the
/// node has no encrypted token or decryption/build fails (best-effort). A
/// node with no token simply has no remote deployer; every failure is logged
/// with the node's id, because the caller cannot tell it from that case.
pub async fn create_remote_deployer(
    node: &temps_entities::nodes::Model,
    config_service: &ConfigService,
    encryption_service: &temps_core::EncryptionService,
) -> Option<Arc<dyn ContainerDeployer>> {
    let encrypted_token = node.token_encrypted.as_ref()?;
    let decrypted_bytes = match encryption_service.decrypt(encrypted_token) {
        Ok(bytes) => bytes,
        Err(error) => {
            error!(
                node_id = node.id,
                node_name = %node.name,
                %error,
                "cannot create the remote deployer: decrypting the node's token failed"
            );
            return None;
        }
    };
    let token = match String::from_utf8(decrypted_bytes) {
        Ok(token) => token,
        // The error's Display says where the UTF-8 broke, never the bytes.
        Err(error) => {
            error!(
                node_id = node.id,
                node_name = %node.name,
                error = %error.utf8_error(),
                "cannot create the remote deployer: the node's decrypted token is not UTF-8"
            );
            return None;
        }
    };
    match crate::cluster_ca::build_node_deployer(node, token, config_service, encryption_service)
        .await
    {
        Ok(deployer) => Some(Arc::new(deployer)),
        Err(error) => {
            error!(
                node_id = node.id,
                node_name = %node.name,
                %error,
                "cannot create the remote deployer: building its client failed"
            );
            None
        }
    }
}

/// 409 for removing an unreachable node that deployments still serve from:
/// a drain cannot move them while the agent is gone, so say that forcing the
/// removal is the way out and what it takes down (ADR 057).
fn unreachable_node_still_serving_problem(
    node_id: i32,
    node_name: &str,
    serving: usize,
    environments: &[String],
) -> Problem {
    problemdetails::new(StatusCode::CONFLICT)
        .with_title("Unreachable Node Still Serves Deployments")
        .with_detail(format!(
            "Node '{node_name}' was not removed: {serving} container(s) of live deployments are \
             recorded on it ({}), and the control plane cannot reach it, so a drain cannot move \
             them. Start `temps agent` on the node and drain it if the host still exists. If it \
             is gone for good, retry with DELETE /internal/nodes/{node_id}?force=true: the \
             containers are recorded as orphaned, and those of these environments with no \
             replicas on another node stop serving until you redeploy them.",
            if environments.is_empty() {
                "their environments could not be listed".to_string()
            } else {
                environments.join("; ")
            }
        ))
        .with_value("node_id", node_id)
        .with_value("node_name", node_name.to_string())
        .with_value("serving_containers", serving)
        .with_value("serving_environments", environments.to_vec())
        .with_value("force_removes_serving", true)
}

/// 409 for a node removal refused because containers Temps placed on it may
/// still exist there, and removing the node would lose track of them.
fn node_holds_containers_problem(
    node_id: i32,
    node_name: &str,
    unremoved_count: usize,
    unremoved: &[String],
) -> Problem {
    problemdetails::new(StatusCode::CONFLICT)
        .with_title("Node Still Holds Containers")
        .with_detail(format!(
            "Node '{node_name}' was not removed: Temps could not confirm that {} container(s) it \
             placed there are gone ({}). Start `temps agent` on the node so Temps can remove them, \
             or remove them on that host with `docker rm -f`, then retry. If the host is gone for \
             good, retry with DELETE /internal/nodes/{node_id}?force=true: the containers are then \
             recorded as orphaned on '{node_name}' and are not touched again.",
            unremoved_count,
            unremoved.join("; ")
        ))
        .with_value("node_id", node_id)
        .with_value("node_name", node_name.to_string())
        .with_value("unremoved_count", unremoved_count)
        .with_value("unremoved_containers", unremoved.to_vec())
}

/// Write an audit record for a node operation. A failure is logged and never
/// fails the operation, which has already happened.
async fn record_audit(app_state: &NodeAdminState, audit: &dyn AuditOperation, node_id: i32) {
    if let Err(error) = app_state.audit_service.create_audit_log(audit).await {
        error!(node_id, %error, "node operation succeeded but its audit record failed");
    }
}

/// Undrain (reactivate) a node so it can accept new deployments again.
/// Only works for nodes in "draining" or "drained" status.
#[utoipa::path(
    tag = "Nodes",
    delete,
    path = "/internal/nodes/{node_id}/drain",
    params(
        ("node_id" = i32, Path, description = "Node ID")
    ),
    responses(
        (status = 200, description = "Node reactivated", body = UndrainNodeResponse),
        (status = 400, description = "Node not in drainable state"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Node not found"),
    ),
    security(("bearer_auth" = []))
)]
async fn admin_undrain_node(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(node_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let node = app_state
        .node_service
        .get_by_id(node_id)
        .await
        .map_err(Problem::from)?;

    let node_name = node.name.clone();
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };

    let status = run_to_completion(format!("undrain node {node_id}"), async move {
        // As the undrain left it: a node that went offline while draining
        // stops draining, but stays offline.
        let undrained = app_state
            .node_service
            .mark_active(node_id)
            .await
            .map_err(Problem::from)?;
        info!(node_id, node_name = %undrained.name, "Node undrained");

        let audit = NodeUndrainAudit {
            context,
            node_id,
            node_name: undrained.name,
            status: undrained.status.clone(),
        };
        record_audit(&app_state, &audit, node_id).await;
        Ok(undrained.status)
    })
    .await?;
    let message = if status == "active" {
        "Node reactivated and ready to accept new deployments. Replicas a drain left short are \
         restored shortly."
    } else {
        "Drain cancelled. The node is unreachable, so it stays offline until it sends a \
         heartbeat; replicas a drain left short are restored then."
    };
    Ok(Json(UndrainNodeResponse {
        id: node_id,
        name: node_name,
        status,
        message: message.to_string(),
    }))
}

/// Remove a node from the cluster entirely. The node must be drained first so
/// its current containers have been rescheduled. Containers no deployment needs
/// that may still exist on the node (a failed deployment's, ones retired while
/// it was offline, or ones a redeploy replaced while it was unreachable) are
/// removed first; if any cannot be, the removal is refused unless `force=true`,
/// which records them as orphaned.
///
/// The node's ID is taken out of every environment's (and project default's)
/// target nodes, and the response lists them in `placements_updated`. When the
/// node is the only target of a placement the removal is refused with `409`
/// naming those environments, since emptying it would let them run anywhere.
#[utoipa::path(
    tag = "Nodes",
    delete,
    path = "/internal/nodes/{node_id}",
    params(
        ("node_id" = i32, Path, description = "Node ID"),
        RemoveNodeQuery
    ),
    responses(
        (status = 200, description = "Node removed", body = RemoveNodeResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the node running the failover monitor of a cluster with a member here denies dropping it in its host policy (code host_policy_denied); the node was not removed"),
        (status = 404, description = "Node not found"),
        (status = 409, description = "Node still has active containers, live sandboxes, or containers Temps could not confirm were removed (retry with force=true only if the host is gone), or it is the only target node of an environment's placement (`placements` names them; change their target nodes first). With force=true on a node that is gone: a cluster member on it was kept (its failover monitor has not confirmed it is dropped, or the cluster would lose its quorum), or the agent of the node running that monitor is too old to drop it (error_code NODE_AGENT_UPDATE_REQUIRED); `retired_members` lists those already retired. For a node the control plane cannot reach that live deployments still serve from, `force_removes_serving` is set and `serving_environments` names them: force=true removes it anyway (ADR 057)"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn admin_remove_node(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    axum::Extension(metadata): axum::Extension<RequestMetadata>,
    Path(node_id): Path<i32>,
    Query(query): Query<RemoveNodeQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    require_sensitive_action(
        app_state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::RemoveNode { node_id },
    )
    .await?;
    let node = app_state
        .node_service
        .get_by_id(node_id)
        .await
        .map_err(Problem::from)?;

    // Containers no deployment needs may still exist on the node: a failed
    // deployment's container, one retired while the node was offline, or one
    // superseded by a redeploy whose teardown could not reach the node.
    // Remove the ones Temps owns while the node is still reachable; after the
    // node row is gone nothing could address them. Containers a deployment
    // still uses refuse the removal: moving them is the drain's job.
    let remote_deployer = create_remote_deployer(
        &node,
        &app_state.config_service,
        &app_state.encryption_service,
    )
    .await;
    // A node the control plane can no longer reach cannot be drained, so
    // `force` also lets go of what its deployments still serve from it; a
    // reachable node keeps the drain-first rule (ADR 057).
    let serving_containers = if query.force
        && crate::services::node_service::node_is_unreachable(&node, chrono::Utc::now())
    {
        ServingContainers::RecordLost
    } else {
        ServingContainers::Refuse
    };
    let audit_removal =
        |outcome: &str, confirmed_gone: usize, unconfirmed: usize| NodeRemovalAudit {
            context: AuditContext {
                user_id: auth.user_id(),
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            node_id,
            node_name: node.name.clone(),
            force: query.force,
            outcome: outcome.to_string(),
            containers_confirmed_gone: confirmed_gone,
            containers_unconfirmed: unconfirmed,
            placements_updated: Vec::new(),
            lost_environments: Vec::new(),
            node_unreachable: serving_containers == ServingContainers::RecordLost,
            retired_members: Vec::new(),
        };
    // Refused before anything is removed from the host: a placement that
    // names only this node would be left with none. `remove` checks again
    // under the node's row lock.
    let pinned_only_here = app_state
        .node_service
        .placements_pinned_only_to(node_id)
        .await
        .map_err(Problem::from)?;
    if !pinned_only_here.is_empty() {
        record_audit(
            &app_state,
            &audit_removal("refused_only_placement_target", 0, 0),
            node_id,
        )
        .await;
        return Err(Problem::from(NodeError::OnlyPlacementTarget {
            node_id,
            node_name: node.name.clone(),
            placements: pinned_only_here,
        }));
    }

    // An empty active node is removed in one step: the drain's bookkeeping
    // happens here. It is counted first, so a node with workloads is refused
    // without its status flapping; then it is marked draining so nothing is
    // placed on it while it is removed (`remove_with` counts again under the
    // node's row lock), and made active again if the removal does not
    // happen.
    let cordoned = if serving_containers == ServingContainers::Refuse && node.status == "active" {
        let serving = app_state
            .node_service
            .serving_container_count(node_id)
            .await
            .map_err(Problem::from)?;
        if serving > 0 {
            record_audit(
                &app_state,
                &audit_removal("refused_still_serving", 0, 0),
                node_id,
            )
            .await;
            let error = NodeError::StillServing {
                node_id,
                node_name: node.name.clone(),
                count: serving,
            };
            return Err(still_serving_problem(&app_state, &node, query.force, error).await);
        }
        app_state
            .node_service
            .cordon_for_removal(node_id)
            .await
            .map_err(Problem::from)?
    } else {
        false
    };

    let result = async {
        let leftovers = match app_state
            .node_service
            .remove_leftover_containers_with(&node, remote_deployer.as_deref(), serving_containers)
            .await
        {
            Ok(leftovers) => leftovers,
            Err(error) => {
                // A cleanup that stopped partway may already have removed
                // containers from the host; a refusal before it started records
                // zero of each.
                let (outcome, confirmed_gone, unconfirmed) = match &error {
                    NodeError::LeftoverCleanupInterrupted {
                        confirmed_gone,
                        unremoved_count,
                        ..
                    } => ("cleanup_interrupted", *confirmed_gone, *unremoved_count),
                    NodeError::StillServing { .. } => ("refused_still_serving", 0, 0),
                    _ => ("cleanup_failed", 0, 0),
                };
                record_audit(
                    &app_state,
                    &audit_removal(outcome, confirmed_gone, unconfirmed),
                    node_id,
                )
                .await;
                return Err(still_serving_problem(&app_state, &node, query.force, error).await);
            }
        };
        let unremoved_count = leftovers.unremoved_count;
        let confirmed_gone = leftovers.confirmed_gone;
        let unremoved = leftovers.unremoved_report();
        if unremoved_count > 0 && !query.force {
            // Containers may already have been removed from the host above.
            record_audit(
                &app_state,
                &audit_removal(
                    "refused_unconfirmed_containers",
                    confirmed_gone,
                    unremoved_count,
                ),
                node_id,
            )
            .await;
            return Err(node_holds_containers_problem(
                node_id,
                &node.name,
                unremoved_count,
                &unremoved,
            ));
        }

        let node_name = node.name.clone();

        // F-node-8: a host gone for good takes its cluster members with it.
        // They are retired first (dropped from their cluster's monitor, their
        // rows deleted), so the removal below no longer finds them holding
        // the node. A reachable node keeps the move-it-first rule.
        let retired_notes = match retire_lost_node_members(
            app_state.lost_node_members.as_ref(),
            node_id,
            serving_containers,
        )
        .await
        {
            Ok(notes) => notes,
            Err(error) => {
                let outcome = if error.member_kept {
                    "refused_member_kept"
                } else {
                    "member_retirement_failed"
                };
                let mut stopped_audit = audit_removal(outcome, confirmed_gone, unremoved_count);
                stopped_audit.retired_members = describe_retired(&error.retired);
                record_audit(&app_state, &stopped_audit, node_id).await;
                return Err(member_retirement_problem(&error));
            }
        };

        let removal = match app_state
            .node_service
            .remove_with(node_id, serving_containers)
            .await
        {
            Ok(removal) => removal,
            Err(error) => {
                let outcome = match &error {
                    NodeError::OnlyPlacementTarget { .. } => "refused_only_placement_target",
                    NodeError::StillServing { .. } => "refused_still_serving",
                    NodeError::HostsComposeStacks { .. } => "refused_compose_stack_home",
                    NodeError::HostsManagedServices { .. } => "refused_hosts_managed_services",
                    NodeError::ReachableAgain { .. } => "refused_reachable_again",
                    _ => "failed",
                };
                let mut refused_audit = audit_removal(outcome, confirmed_gone, unremoved_count);
                refused_audit.retired_members = retired_notes.clone();
                record_audit(&app_state, &refused_audit, node_id).await;
                let problem = still_serving_problem(&app_state, &node, query.force, error).await;
                return Err(with_retired_members(problem, &retired_notes));
            }
        };
        let placement_notes: Vec<String> = removal
            .placements_updated
            .iter()
            .map(|placement| format!("{placement} now targets {:?}", placement.target_nodes))
            .collect();
        let mut removed_audit = audit_removal("removed", confirmed_gone, unremoved_count);
        removed_audit.placements_updated = placement_notes.clone();
        removed_audit.lost_environments = removal.lost_environments.clone();
        removed_audit.retired_members = retired_notes.clone();
        record_audit(&app_state, &removed_audit, node_id).await;

        info!(
            node_id,
            node_name = %node_name,
            orphaned_containers = unremoved_count,
            "Node removed from cluster"
        );

        let mut message = if unremoved_count == 0 {
            format!("Node '{}' removed from cluster", node_name)
        } else {
            format!(
                "Node '{}' removed from cluster. {} container(s) could not be removed and were \
                 recorded as orphaned on it; if the host still exists, remove them there with \
                 `docker rm -f`: {}",
                node_name,
                unremoved_count,
                unremoved.join("; ")
            )
        };
        if !placement_notes.is_empty() {
            message.push_str(&format!(
                ". Its ID was removed from the target nodes of {} placement(s): {}. A machine \
                 that rejoins gets a new node ID; add it to these placements if they should use it",
                placement_notes.len(),
                placement_notes.join("; ")
            ));
        }
        if !removal.lost_environments.is_empty() {
            message.push_str(&format!(
                ". These environments were still serving from it; any with no replicas on another \
                 node serves nothing until you redeploy it: {}",
                removal.lost_environments.join("; ")
            ));
        }
        if !retired_notes.is_empty() {
            message.push_str(&format!(
                ". Its cluster members were retired with it; add a member on another node to \
                 restore each cluster's redundancy: {}",
                retired_notes.join("; ")
            ));
        }
        Ok::<_, Problem>(Json(RemoveNodeResponse {
            id: node_id,
            message,
            orphaned_containers: unremoved,
            placements_updated: removal.placements_updated,
            lost_environments: removal.lost_environments,
            retired_members: retired_notes,
        }))
    }
    .await;
    if cordoned && result.is_err() {
        if let Err(error) = app_state
            .node_service
            .restore_after_failed_removal(node_id)
            .await
        {
            error!(
                node_id,
                %error,
                "a removal that did not happen left the node draining; undrain it on the Worker \
                 Nodes page"
            );
        }
    }
    result
}

/// Retire the cluster members on `node_id` when it is being removed as gone
/// for good (`serving_containers` is [`ServingContainers::RecordLost`]), and
/// describe each for the response and the audit entry. A reachable node
/// retires nothing: its members are moved first. Each member is retired only
/// while the node is still lost by a fresh read, so a node that came back
/// since the removal looked keeps its members.
async fn retire_lost_node_members(
    lost_node_members: &dyn crate::services::hosted_services::LostNodeMembers,
    node_id: i32,
    serving_containers: ServingContainers,
) -> Result<Vec<String>, crate::services::hosted_services::MemberRetirementError> {
    if serving_containers != ServingContainers::RecordLost {
        return Ok(Vec::new());
    }
    let retired = lost_node_members
        .retire_members_on_lost_node(node_id)
        .await?;
    Ok(describe_retired(&retired))
}

fn describe_retired(retired: &[crate::services::hosted_services::RetiredMember]) -> Vec<String> {
    retired
        .iter()
        .map(crate::services::hosted_services::RetiredMember::describe)
        .collect()
}

/// `problem` for a removal that failed after cluster members were already
/// retired: those stay retired, so the answer names them, each with any
/// manual monitor-drop command, as a successful removal would.
fn with_retired_members(problem: Problem, retired: &[String]) -> Problem {
    if retired.is_empty() {
        problem
    } else {
        problem.with_value("retired_members", retired.to_vec())
    }
}

/// The problem for a removal that stopped because one of the node's cluster
/// members was not retired (F-node-8): the refusal of the node that runs the
/// cluster's monitor, if it refused the drop (403 for its host policy, 409 for
/// an agent to update); 409 when a safety rule kept the member (its node came
/// back, it is the confirmed primary, the cluster would lose quorum); 500 when
/// something failed. The node was not removed; members already retired stay
/// retired and are listed, and removing it again retries the rest.
fn member_retirement_problem(
    error: &crate::services::hosted_services::MemberRetirementError,
) -> Problem {
    let (status, title) = if error.member_kept {
        (StatusCode::CONFLICT, "Cluster Member Kept")
    } else {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cluster Members Not Retired",
        )
    };
    error
        .refusal
        .as_deref()
        .cloned()
        .unwrap_or_else(|| problemdetails::new(status).with_title(title))
        .with_detail(format!(
            "{error}. The node was not removed; remove it again to retry."
        ))
        .with_value("node_id", error.node_id)
        .with_value("retired_members", describe_retired(&error.retired))
}

/// The problem for a failed removal. A [`NodeError::StillServing`] refusal
/// without `force` on a node the control plane cannot reach names what it
/// serves and says `force` removes it anyway (ADR 057); everything else maps
/// as usual. With `force` already set the node was reachable when the
/// removal looked under its row lock, so the drain-first refusal stands.
/// Reachability is read again here: the handler's copy of the node may
/// predate a heartbeat.
async fn still_serving_problem(
    app_state: &NodeAdminState,
    node: &temps_entities::nodes::Model,
    force: bool,
    error: NodeError,
) -> Problem {
    let NodeError::StillServing { count, .. } = &error else {
        return Problem::from(error);
    };
    if force {
        return Problem::from(error);
    }
    let unreachable = match app_state.node_service.get_by_id(node.id).await {
        Ok(current) => {
            crate::services::node_service::node_is_unreachable(&current, chrono::Utc::now())
        }
        Err(_) => false,
    };
    if !unreachable {
        return Problem::from(error);
    }
    match app_state.node_service.serving_environments(node.id).await {
        Ok(environments) => {
            unreachable_node_still_serving_problem(node.id, &node.name, *count, &environments)
        }
        Err(lookup) => {
            warn!(node_id = node.id, error = %lookup, "could not list the environments serving from an unreachable node");
            unreachable_node_still_serving_problem(node.id, &node.name, *count, &[])
        }
    }
}

/// Get the drain status for a node, including migration progress.
///
/// Returns container counts and whether the drain is complete.
/// Can be polled to track drain progress.
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/internal/nodes/{node_id}/drain",
    params(
        ("node_id" = i32, Path, description = "Node ID")
    ),
    responses(
        (status = 200, description = "Drain status", body = DrainStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Node not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn admin_drain_status(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Path(node_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    // Check drain completion first — this may transition the node to "drained"
    let _ = app_state
        .node_service
        .check_drain_complete(node_id)
        .await
        .map_err(Problem::from)?;

    // Re-fetch the node to get the potentially updated status
    let node = app_state
        .node_service
        .get_by_id(node_id)
        .await
        .map_err(Problem::from)?;

    let containers = app_state
        .node_service
        .list_containers_for_node(node_id)
        .await
        .map_err(Problem::from)?;

    let remaining_sandboxes = app_state
        .node_service
        .live_sandbox_count(node_id)
        .await
        .map_err(Problem::from)?;

    let serving_containers = app_state
        .node_service
        .serving_container_count(node_id)
        .await
        .map_err(Problem::from)?;

    let replica_shortfall = app_state
        .node_service
        .replicas_awaiting_restore(node_id)
        .await
        .map_err(Problem::from)?;

    let hosted = app_state
        .node_service
        .hosted_services(node_id)
        .await
        .map_err(Problem::from)?;

    let unreachable = crate::services::node_service::node_is_unreachable(&node, chrono::Utc::now());
    Ok(Json(drain_status_hosting(
        node_id,
        node.name,
        node.status,
        DrainCounts {
            remaining_containers: containers.len(),
            serving_containers,
            remaining_sandboxes,
            replica_shortfall,
        },
        unreachable,
        hosted,
    )))
}

/// What is still on a node, for [`drain_status`].
#[derive(Debug, Clone, Copy)]
struct DrainCounts {
    /// Containers recorded on the node and not deleted.
    remaining_containers: usize,
    /// Those a deployment still uses: what removing it would take away.
    serving_containers: usize,
    remaining_sandboxes: u64,
    /// Replicas taken off the node with nowhere else to go, not restored yet.
    replica_shortfall: u64,
}

/// Drain progress of a node from what is still on it. Draining moves
/// containers, never sandboxes (ADR-048): a node still hosting sandboxes
/// cannot be removed, and the message says how to clear them. A drain on a
/// node the control plane cannot reach never finishes, and the message says
/// so instead of reporting progress (ADR 057). An active node the control
/// plane reaches with nothing serving from it is removed in one step, with
/// no drain first.
#[cfg(test)]
fn drain_status(
    node_id: i32,
    node_name: String,
    status: String,
    counts: DrainCounts,
    unreachable: bool,
) -> DrainStatusResponse {
    drain_status_hosting(node_id, node_name, status, counts, unreachable, Vec::new())
}

/// [`drain_status`] of a node that also hosts `hosted` managed services or
/// cluster members (F-node-2). Draining does not move them, so the node is
/// never removable while any remain, and the message names each one.
fn drain_status_hosting(
    node_id: i32,
    node_name: String,
    status: String,
    counts: DrainCounts,
    unreachable: bool,
    hosted: Vec<crate::services::hosted_services::NodeHostedService>,
) -> DrainStatusResponse {
    let hosted_blocker =
        crate::services::hosted_services::hosted_services_blocker(&node_name, &hosted);
    let mut response = drain_progress(node_id, node_name, status, counts, unreachable);
    if let Some(blocker) = hosted_blocker {
        // Sandboxes are named first: their message already says the node
        // cannot be removed. Otherwise a node that would be removable says
        // what still holds it, and one still draining says so up front.
        if response.remaining_sandboxes == 0 && response.can_remove {
            response.message = blocker;
        } else {
            response.message = format!("{} {blocker}", response.message);
        }
        response.can_remove = false;
    }
    response.hosted_services = hosted
        .into_iter()
        .map(HostedServiceResponse::from)
        .collect();
    response
}

/// Drain progress from the containers and sandboxes on the node alone.
fn drain_progress(
    node_id: i32,
    node_name: String,
    status: String,
    counts: DrainCounts,
    unreachable: bool,
) -> DrainStatusResponse {
    let DrainCounts {
        remaining_containers,
        serving_containers,
        remaining_sandboxes,
        replica_shortfall,
    } = counts;
    let is_draining = status == "draining";
    let is_drained = status == "drained";
    let drain_complete = is_drained || (is_draining && remaining_containers == 0);
    let empty_active = status == "active" && !unreachable && serving_containers == 0;
    let can_remove = remaining_sandboxes == 0
        && (drain_complete || (status == "offline" && remaining_containers == 0) || empty_active);

    let message =
        if remaining_sandboxes > 0 && (drain_complete || status == "offline" || empty_active) {
            format!(
                "Node '{node_name}' still hosts {remaining_sandboxes} sandbox(es). Draining does \
             not move sandboxes: destroy them from the node's Sandboxes tab or with \
             `bunx @temps-sdk/cli sandbox nodes evict {node_name}`, then remove the node."
            )
        } else if drain_complete && replica_shortfall > 0 {
            format!(
                "Drain complete, but {replica_shortfall} replica(s) had no other node to run on, \
             so their deployments are running short. Undrain node '{node_name}' to restore \
             them, or add a node and redeploy before removing it."
            )
        } else if drain_complete {
            format!(
                "Drain complete. Node '{node_name}' has no remaining containers and can be safely \
             removed."
            )
        } else if is_draining && unreachable {
            format!(
            "Draining cannot finish: node '{node_name}' has stopped sending heartbeats, so its \
             {remaining_containers} container(s) cannot be moved. Start `temps agent` on it, or \
             if the host is gone for good, remove the node anyway; the environments serving \
             from it stop until you redeploy them."
        )
        } else if is_draining {
            format!(
                "Draining: {remaining_containers} container(s) still on node '{node_name}'. \
             Workloads are being migrated."
            )
        } else if empty_active {
            format!(
                "Node '{node_name}' is active with nothing serving from it; it can be removed \
             without draining it first."
            )
        } else if status == "active" && serving_containers > 0 {
            format!(
                "Node '{node_name}' is active and {serving_containers} container(s) still serve \
             from it; drain it before removing it."
            )
        } else {
            format!("Node '{node_name}' is {status} (not draining)")
        };

    DrainStatusResponse {
        node_id,
        node_name,
        status,
        remaining_containers,
        remaining_sandboxes,
        replica_shortfall,
        drain_complete,
        can_remove,
        hosted_services: Vec::new(),
        message,
    }
}

// ---------------------------------------------------------------------------
// Edge analytics proxy — forwards queries from dashboard to edge nodes
// ---------------------------------------------------------------------------

/// Query params for edge analytics proxy endpoints.
#[derive(Deserialize, ToSchema)]
pub struct EdgeAnalyticsQuery {
    /// ISO 8601 start time
    pub since: Option<String>,
    /// ISO 8601 end time
    pub until: Option<String>,
    /// Max results
    pub limit: Option<u32>,
    /// Time bucket in minutes (for timeseries)
    pub bucket: Option<u32>,
    /// Filter by domain
    pub domain: Option<String>,
    /// Filter by edge node ID (omit to query all edge nodes)
    pub node_id: Option<i32>,
}

/// Edge node info for the dashboard.
#[derive(Serialize, ToSchema)]
pub struct EdgeNodeInfo {
    pub id: i32,
    pub name: String,
    pub status: String,
    pub region: Option<String>,
    pub api_address: Option<String>,
    pub last_heartbeat: Option<String>,
}

fn edge_nodes_problem(error: NodeError) -> Problem {
    match error {
        NodeError::Database(e) => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Database Error")
            .with_detail(format!("Failed to query edge nodes: {}", e)),
        other => Problem::from(other),
    }
}

/// List all edge nodes.
async fn list_edge_nodes(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);

    let edge_nodes = app_state
        .node_service
        .edge_nodes()
        .await
        .map_err(edge_nodes_problem)?;

    let nodes: Vec<EdgeNodeInfo> = edge_nodes
        .into_iter()
        .map(|n| {
            let region = n
                .labels
                .get("region")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let api_address = n
                .labels
                .get("api_address")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            EdgeNodeInfo {
                id: n.id,
                name: n.name,
                status: n.status,
                region,
                api_address,
                last_heartbeat: n.last_heartbeat.map(|t| t.to_string()),
            }
        })
        .collect();

    Ok(Json(nodes))
}

/// Proxy an analytics query to edge node(s) and return the result.
/// If `node_id` is specified, queries that specific edge node.
/// Otherwise queries all active edge nodes and merges results.
async fn proxy_edge_query(
    app_state: &NodeAdminState,
    query: &EdgeAnalyticsQuery,
    endpoint: &str,
) -> Result<serde_json::Value, Problem> {
    // Find the target edge node(s)
    let edge_nodes = app_state
        .node_service
        .active_edge_nodes(query.node_id)
        .await
        .map_err(edge_nodes_problem)?;

    if edge_nodes.is_empty() {
        return Ok(serde_json::json!([]));
    }

    let client = temps_core::http_client::client_builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| {
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("HTTP Client Error")
                .with_detail(format!("{}", e))
        })?;

    let mut results = Vec::new();

    for node in &edge_nodes {
        let api_address = match node.labels.get("api_address").and_then(|v| v.as_str()) {
            Some(addr) => {
                // Replace 0.0.0.0 with 127.0.0.1 — 0.0.0.0 is a listen address, not routable
                addr.replace("0.0.0.0", "127.0.0.1")
            }
            None => {
                warn!(
                    "Edge node {} has no api_address in labels, skipping",
                    node.id
                );
                continue;
            }
        };

        // Validate api_address is a safe host:port — reject internal/metadata IPs (SSRF protection)
        if !is_safe_api_address(&api_address) {
            warn!(
                "Edge node {} has unsafe api_address '{}', skipping (SSRF protection)",
                node.id, api_address
            );
            continue;
        }

        // Decrypt the node's token to authenticate with its API
        let token = match &node.token_encrypted {
            Some(encrypted) => match app_state.encryption_service.decrypt_string(encrypted) {
                Ok(t) => t,
                Err(e) => {
                    warn!("Failed to decrypt token for edge node {}: {}", node.id, e);
                    continue;
                }
            },
            None => continue,
        };

        // Build query string
        let mut url = format!("http://{}/edge/analytics/{}", api_address, endpoint);
        let mut params = Vec::new();
        if let Some(ref since) = query.since {
            params.push(format!("since={}", urlencoding::encode(since)));
        }
        if let Some(ref until) = query.until {
            params.push(format!("until={}", urlencoding::encode(until)));
        }
        if let Some(limit) = query.limit {
            params.push(format!("limit={}", limit));
        }
        if let Some(bucket) = query.bucket {
            params.push(format!("bucket={}", bucket));
        }
        if let Some(ref domain) = query.domain {
            params.push(format!("domain={}", urlencoding::encode(domain)));
        }
        if !params.is_empty() {
            url = format!("{}?{}", url, params.join("&"));
        }

        match client
            .get(&url)
            .header("Authorization", format!("Bearer {}", token))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(body) = resp.json::<serde_json::Value>().await {
                    let region = node
                        .labels
                        .get("region")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    results.push(serde_json::json!({
                        "node_id": node.id,
                        "node_name": node.name,
                        "region": region,
                        "data": body,
                    }));
                }
            }
            Ok(resp) => {
                warn!("Edge node {} returned {}", node.id, resp.status());
            }
            Err(e) => {
                warn!("Failed to query edge node {}: {}", node.id, e);
            }
        }
    }

    Ok(serde_json::Value::Array(results))
}

async fn proxy_edge_analytics_overview(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Query(query): Query<EdgeAnalyticsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let results = proxy_edge_query(&app_state, &query, "overview").await?;
    Ok(Json(results))
}

async fn proxy_edge_analytics_domains(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Query(query): Query<EdgeAnalyticsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let results = proxy_edge_query(&app_state, &query, "domains").await?;
    Ok(Json(results))
}

async fn proxy_edge_analytics_assets(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Query(query): Query<EdgeAnalyticsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let results = proxy_edge_query(&app_state, &query, "assets").await?;
    Ok(Json(results))
}

async fn proxy_edge_analytics_timeseries(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<NodeAdminState>>,
    Query(query): Query<EdgeAnalyticsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let results = proxy_edge_query(&app_state, &query, "timeseries").await?;
    Ok(Json(results))
}

/// Problem type of the `409` refusing to remove a node that still hosts
/// sandboxes (ADR-048).
pub const NODE_HOSTS_SANDBOXES_PROBLEM_TYPE: &str = "https://temps.sh/probs/node-hosts-sandboxes";

/// Detail for [`NodeError::HasLiveSandboxes`], with copy-pasteable commands
/// for the node in question.
fn node_hosts_sandboxes_detail(error: &NodeError, node_name: &str) -> String {
    format!(
        "{error}. See them on the node's Sandboxes tab or with \
         `bunx @temps-sdk/cli sandbox nodes show {node_name}`; destroy them all with \
         `bunx @temps-sdk/cli sandbox nodes evict {node_name}`."
    )
}

impl From<EdgeRouteError> for Problem {
    fn from(error: EdgeRouteError) -> Self {
        match error {
            EdgeRouteError::TokenLookup { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail("Failed to verify edge token")
            }
            EdgeRouteError::Query { what, .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(format!("Failed to query {what}"))
            }
        }
    }
}

impl From<NodeError> for Problem {
    fn from(error: NodeError) -> Self {
        match error {
            NodeError::OnlyPlacementTarget {
                node_id,
                ref node_name,
                ref placements,
            } => {
                let placements = serde_json::to_value(placements).unwrap_or_default();
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Node Is The Only Target Of A Placement")
                    .with_detail(error.to_string())
                    .with_value("node_id", node_id)
                    .with_value("node_name", node_name.clone())
                    .with_value("placements", placements)
            }
            NodeError::LabelRequestChanged { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Label Request Changed")
                .with_detail(error.to_string()),
            NodeError::NotFound { ref name } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Node Not Found")
                .with_detail(format!("Node '{}' not found", name)),
            NodeError::NotFoundById { node_id } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Node Not Found")
                .with_detail(format!("Node with id {} not found", node_id)),
            NodeError::ControlPlaneHasNoBuildLimits { node_id } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Control Plane Has No Build Limits")
                    .with_detail(error.to_string())
                    .with_value("node_id", node_id)
            }
            NodeError::StaleRevision(ref stale) => {
                temps_core::revision::stale_revision_problem(stale)
            }
            NodeError::InvalidStoredBuildLimits { node_id, .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Stored Build Limits Invalid")
                    .with_detail(error.to_string())
                    .with_value("node_id", node_id)
            }
            NodeError::AlreadyExists { ref name } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Node Already Exists")
                .with_detail(format!("Node '{}' already exists", name)),
            NodeError::HasLiveSandboxes {
                node_id,
                ref node_name,
                count,
            } => problemdetails::new(StatusCode::CONFLICT)
                .with_type(NODE_HOSTS_SANDBOXES_PROBLEM_TYPE)
                .with_title("Node Hosts Sandboxes")
                .with_detail(node_hosts_sandboxes_detail(&error, node_name))
                .with_value("node_id", node_id)
                .with_value("node_name", node_name.clone())
                .with_value("live_sandboxes", count),
            NodeError::LeftoverCleanupInterrupted {
                node_id,
                ref node_name,
                confirmed_gone,
                unremoved_count,
                ..
            } => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Node Container Cleanup Interrupted")
                .with_detail(error.to_string())
                .with_value("node_id", node_id)
                .with_value("node_name", node_name.clone())
                .with_value("containers_confirmed_gone", confirmed_gone)
                .with_value("containers_unconfirmed", unremoved_count),
            NodeError::HostsManagedServices {
                node_id,
                ref node_name,
                ref services,
            } => {
                let services = serde_json::to_value(services).unwrap_or_default();
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Node Hosts Managed Services")
                    .with_detail(error.to_string())
                    .with_value("node_id", node_id)
                    .with_value("node_name", node_name.clone())
                    .with_value("services", services)
            }
            NodeError::ReachableAgain {
                node_id,
                ref node_name,
            } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Node Reachable Again")
                .with_detail(error.to_string())
                .with_value("node_id", node_id)
                .with_value("node_name", node_name.clone()),
            NodeError::StillServing {
                node_id,
                ref node_name,
                count,
            } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Node Has Active Containers")
                .with_detail(error.to_string())
                .with_value("node_id", node_id)
                .with_value("node_name", node_name.clone())
                .with_value("serving_containers", count),
            NodeError::HostsComposeStacks {
                node_id,
                ref node_name,
                count,
                ..
            } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Node Holds Compose Stack Data")
                .with_detail(error.to_string())
                .with_value("node_id", node_id)
                .with_value("node_name", node_name.clone())
                .with_value("compose_stacks", count),
            NodeError::IdentityConflict {
                ref name,
                node_id,
                ref status,
                ref suggested_name,
            } => {
                let detail = error.to_string();
                let problem = problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Node Identity Conflict")
                    .with_detail(detail)
                    .with_value("node_name", name.clone())
                    .with_value("node_id", node_id)
                    .with_value("node_status", status.clone());
                match suggested_name {
                    Some(suggested) => problem.with_value("suggested_name", suggested.clone()),
                    None => problem,
                }
            }
            NodeError::IdentityClaimed {
                ref claimed,
                ref owner,
            } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Node Identity Already Claimed")
                .with_detail(format!(
                    "Identity '{}' is already held by node '{}'; a node cannot register under \
                     another node's name or address",
                    claimed, owner
                )),
            NodeError::RejoinNotProven {
                node_id,
                ref node_name,
                proof_given,
            } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("WireGuard Key In Use")
                .with_detail(format!(
                    "{error}. Nothing was changed on the control plane. If this machine is node \
                     '{node_name}', run `sudo temps join` so its agent config (agent.json) is \
                     read and its credential sent with the join; a join that cannot tell the \
                     control plane at the URL is the one it belongs to does not send it. If \
                     this machine only copied that node's key, delete its `wireguard` key \
                     directory and re-run `temps join`. To replace the node, remove \
                     '{node_name}' on the Worker Nodes page first."
                ))
                .with_value("node_id", node_id)
                .with_value("node_name", node_name.clone())
                .with_value("proof_given", proof_given),
            NodeError::Validation { ref message } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Validation Error")
                .with_detail(message.clone()),
            NodeError::NoCompatibleNode { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("No Compatible Node")
                .with_detail(error.to_string()),
            NodeError::InsufficientCompatibleNodes { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Insufficient Compatible Nodes")
                    .with_detail(error.to_string())
            }
            // 409, not 501: the capability exists in the product, it is this
            // process that is configured not to provide it, and the fix
            // (join a worker node) is stated in the error's own message.
            NodeError::LocalWorkloadsDisabled { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Local Workloads Disabled")
                .with_detail(error.to_string()),
            NodeError::PlacementConstraintsUnsatisfied { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Placement Constraints Unsatisfied")
                    .with_detail(error.to_string())
            }
            NodeError::WorkersBlocked { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("No Worker Can Take Deployments")
                .with_detail(error.to_string()),
            NodeError::DedicatedNodesNotPinned { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Only Dedicated Nodes Available")
                .with_detail(error.to_string()),
            // Reuses the platform's existing worker-node problem rather than
            // inventing a second "nowhere to put this" shape: the remedy is
            // the same page, and the console already renders this error code
            // as an actionable onboarding state.
            NodeError::DockerSocketNotSchedulable { .. } => {
                temps_core::worker_node_required_problem(error.to_string())
            }
            NodeError::ControlPlaneIdentity { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Control Plane Identity")
                .with_detail(error.to_string()),
            NodeError::MeshIdentityReserved { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Mesh Address Reserved")
                .with_detail(error.to_string()),
            NodeError::PairingSourceRefused { .. } => problemdetails::new(StatusCode::FORBIDDEN)
                .with_title("Pairing Token Outside The Mesh")
                .with_detail(error.to_string()),
            NodeError::Pairing { ref source, .. } => pairing_problem(source),
            NodeError::MeshSettings { ref source, .. } => {
                error!("Failed to read mesh settings in node operation: {}", source);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail(error.to_string())
            }
            NodeError::Database(ref e) => {
                error!("Database error in node operation: {}", e);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail("An internal error occurred")
            }
            NodeError::DnsRegistry(ref e) => {
                error!("DNS registry error in node operation: {}", e);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail("An internal error occurred")
            }
        }
    }
}

#[cfg(test)]
mod join_telemetry_tests {
    use super::*;
    use temps_core::telemetry::OperationFailureCode as Code;

    #[test]
    fn join_failures_map_status_to_fixed_codes() {
        assert_eq!(
            node_join_failure_code(StatusCode::FORBIDDEN, Some("Enrollment Token Not Usable")),
            Some(Code::Authentication)
        );
        assert_eq!(
            node_join_failure_code(StatusCode::BAD_REQUEST, None),
            Some(Code::InvalidConfiguration)
        );
        assert_eq!(
            node_join_failure_code(StatusCode::CONFLICT, None),
            Some(Code::Conflict)
        );
        assert_eq!(
            node_join_failure_code(StatusCode::INTERNAL_SERVER_ERROR, None),
            Some(Code::Unknown)
        );
    }

    #[test]
    fn rejections_anyone_can_trigger_are_not_reported() {
        assert_eq!(
            node_join_failure_code(StatusCode::TOO_MANY_REQUESTS, None),
            None
        );
        assert_eq!(
            node_join_failure_code(StatusCode::FORBIDDEN, Some(TITLE_JOIN_TOKEN_REQUIRED)),
            None
        );
        assert_eq!(
            node_join_failure_code(StatusCode::FORBIDDEN, Some(TITLE_UNKNOWN_ENROLLMENT_TOKEN)),
            None
        );
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_registration_says_that_the_encryption_key_does_not_fit() {
        use axum::http::StatusCode;
        use temps_config::cluster_ca::ClusterCaError;
        let problem = super::cluster_ca_problem(&ClusterCaError::KeyDoubted);
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert!(problem.body["detail"]
            .to_string()
            .contains("original encryption_key file"));

        let failed = ClusterCaError::Pki("10.0.0.1 is unreachable".to_string());
        let problem = super::cluster_ca_problem(&failed);
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!problem.body["detail"].to_string().contains("10.0.0.1"));
    }

    #[test]
    fn a_reported_network_id_outside_24_bits_is_dropped() {
        assert_eq!(super::reported_vxlan_vni(1, None), None);
        assert_eq!(super::reported_vxlan_vni(1, Some(0)), None);
        assert_eq!(super::reported_vxlan_vni(1, Some(16_777_216)), None);
        assert_eq!(super::reported_vxlan_vni(1, Some(42)), Some(42));
        assert_eq!(
            super::reported_vxlan_vni(1, Some(16_777_215)),
            Some(16_777_215)
        );
    }

    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use sea_orm::{DatabaseBackend, EntityTrait, MockDatabase};
    use temps_entities::{deployment_containers, nodes};
    use tower::ServiceExt;

    #[test]
    fn internal_proxy_state_is_read_from_the_heartbeat_capacity() {
        let held = serde_json::json!({
            "cpu_cores": 44,
            "internal_proxy": {
                "address": "10.205.0.1:80",
                "listening": false,
                "error": "another program already listens on 10.205.0.1:80",
                "attempts": 7,
            },
        });
        let proxy = internal_proxy_from_capacity(&held);
        assert_eq!(
            (proxy.listening, proxy.address, proxy.error, proxy.mode),
            (
                Some(false),
                Some("10.205.0.1:80".to_string()),
                Some("another program already listens on 10.205.0.1:80".to_string()),
                None,
            )
        );

        let serving = serde_json::json!({
            "internal_proxy": {"address": "10.205.0.1:80", "listening": true, "error": null},
        });
        let proxy = internal_proxy_from_capacity(&serving);
        assert_eq!(
            (proxy.listening, proxy.address, proxy.error),
            (Some(true), Some("10.205.0.1:80".to_string()), None)
        );

        // An ADR-098 agent serving through the fallback says why.
        let fallback = serde_json::json!({
            "internal_proxy": {
                "address": "10.205.0.1:80",
                "listening": true,
                "mode": "direct",
                "proxy_address": "10.205.0.1:591",
                "redirect": "missing",
                "redirect_error": "nft (nftables) is not installed on this worker",
            },
        });
        let proxy = internal_proxy_from_capacity(&fallback);
        assert_eq!(proxy.mode, Some(InternalRoutingMode::Direct));
        assert_eq!(proxy.redirect, Some(InternalRedirectState::Missing));
        assert_eq!(proxy.proxy_address.as_deref(), Some("10.205.0.1:591"));
        assert!(proxy.redirect_error.unwrap().contains("nftables"));

        // An agent from before this field, or a malformed value: unknown,
        // never "not listening".
        for unknown in [
            serde_json::json!({"cpu_cores": 2}),
            serde_json::json!({"internal_proxy": "yes"}),
            serde_json::Value::Null,
        ] {
            assert_eq!(
                internal_proxy_from_capacity(&unknown),
                InternalProxyState::default()
            );
        }
    }

    // ── Removing containers a node removal would lose track of ──────────

    mod container_removal {
        use super::super::node_holds_containers_problem;
        use crate::services::node_service::{
            describe_unremoved_container, remove_owned_container, ContainerRemovalError,
        };
        use axum::http::StatusCode;
        use mockall::mock;
        use std::collections::HashMap;

        mock! {
            Deployer {}
            #[async_trait::async_trait]
            impl temps_deployer::ContainerDeployer for Deployer {
        async fn exec_in_container(
            &self, container_id: &str, _command: Vec<String>, _timeout: std::time::Duration,
        ) -> Result<temps_deployer::ExecResult, temps_deployer::DeployerError> {
            Err(temps_deployer::DeployerError::ExecFailed { container_id: container_id.to_string(), reason: "exec is not scripted by this test deployer".to_string() })
        }

                async fn deploy_container(&self, request: temps_deployer::DeployRequest) -> Result<temps_deployer::DeployResult, temps_deployer::DeployerError>;
                async fn start_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
                async fn stop_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
                async fn pause_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
                async fn resume_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
                async fn remove_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
                async fn get_container_info(&self, container_id: &str) -> Result<temps_deployer::ContainerInfo, temps_deployer::DeployerError>;
                async fn get_container_stats(&self, container_id: &str) -> Result<temps_deployer::ContainerStats, temps_deployer::DeployerError>;
                async fn list_containers(&self) -> Result<Vec<temps_deployer::ContainerInfo>, temps_deployer::DeployerError>;
                async fn get_container_logs(&self, container_id: &str) -> Result<String, temps_deployer::DeployerError>;
                async fn stream_container_logs(&self, container_id: &str) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, temps_deployer::DeployerError>;
                async fn image_exists(&self, image_name: &str) -> Result<bool, temps_deployer::DeployerError>;
            }
        }

        fn labelled(project_id: &str) -> temps_deployer::ContainerInfo {
            temps_deployer::ContainerInfo {
                labels: HashMap::from([
                    ("sh.temps.managed".to_string(), "true".to_string()),
                    ("sh.temps.project_id".to_string(), project_id.to_string()),
                ]),
                ..Default::default()
            }
        }

        #[tokio::test]
        async fn an_owned_container_is_removed() {
            let mut deployer = MockDeployer::new();
            deployer
                .expect_get_container_info()
                .returning(|_| Ok(labelled("7")));
            deployer
                .expect_remove_container()
                .withf(|id| id == "failed-app")
                .times(1)
                .returning(|_| Ok(()));

            assert!(remove_owned_container(&deployer, "failed-app", 7)
                .await
                .is_ok());
        }

        #[tokio::test]
        async fn a_container_already_gone_counts_as_removed() {
            let mut deployer = MockDeployer::new();
            deployer.expect_get_container_info().returning(|id| {
                Err(temps_deployer::DeployerError::ContainerNotFound(
                    id.to_string(),
                ))
            });
            deployer.expect_remove_container().never();

            assert!(remove_owned_container(&deployer, "gone", 7).await.is_ok());
        }

        #[tokio::test]
        async fn a_container_of_another_project_is_left_in_place() {
            let mut deployer = MockDeployer::new();
            deployer
                .expect_get_container_info()
                .returning(|_| Ok(labelled("8")));
            deployer.expect_remove_container().never();

            let error = remove_owned_container(&deployer, "reused-id", 7)
                .await
                .expect_err("ownership mismatch must refuse");
            assert!(
                matches!(
                    &error,
                    ContainerRemovalError::NotOwned { container_id, project_id: 7 }
                        if container_id == "reused-id"
                ),
                "{error:?}"
            );
            assert!(error.to_string().contains("project 7"), "{error}");
        }

        #[tokio::test]
        async fn an_unreachable_agent_is_reported_not_assumed() {
            let mut deployer = MockDeployer::new();
            deployer.expect_get_container_info().returning(|_| {
                Err(temps_deployer::DeployerError::NetworkError(
                    "connection refused".to_string(),
                ))
            });
            deployer.expect_remove_container().never();

            let error = remove_owned_container(&deployer, "stranded", 7)
                .await
                .expect_err("an unreachable agent confirms nothing");
            assert!(
                matches!(&error, ContainerRemovalError::Inspect { container_id, .. } if container_id == "stranded"),
                "{error:?}"
            );
            assert!(error.to_string().contains("connection refused"), "{error}");
        }

        #[test]
        fn refusing_removal_names_each_container_and_both_remedies() {
            let container = temps_entities::deployment_containers::Model {
                id: 1,
                deployment_id: 42,
                container_id: "abc123".to_string(),
                container_name: "app-42".to_string(),
                container_port: Some(3000),
                health_state: "unknown".to_string(),
                health_checked_at: None,
                health_detail: None,
                host_port: None,
                image_name: None,
                status: Some("retired".to_string()),
                service_name: None,
                created_at: chrono::Utc::now(),
                deployed_at: chrono::Utc::now(),
                ready_at: None,
                deleted_at: Some(chrono::Utc::now()),
                node_id: Some(5),
                exit_code: None,
                exit_reason: None,
                oom_killed: None,
                error_message: None,
                finished_at: None,
                started_at: None,
                cpu_limit_cores: None,
                port_bindings: None,
            };
            let line =
                describe_unremoved_container(&container, 9, "the node's agent cannot be reached");
            assert!(line.contains("'app-42' (abc123)"), "{line}");
            assert!(line.contains("deployment 42 in project 9"), "{line}");
            assert!(line.contains("status retired"), "{line}");

            let problem =
                node_holds_containers_problem(5, "worker-b", 1, std::slice::from_ref(&line));
            assert_eq!(problem.status_code, StatusCode::CONFLICT);
            let body = serde_json::to_string(&problem.body).unwrap();
            assert!(body.contains("was not removed"), "{body}");
            assert!(body.contains("temps agent"), "{body}");
            assert!(body.contains("force=true"), "{body}");
            assert_eq!(
                problem.body.get("unremoved_containers"),
                Some(&serde_json::json!([line]))
            );
        }
    }

    /// F-node-8: removing a gone host retires its cluster members.
    mod lost_node_member_retirement {
        use super::super::{
            member_retirement_problem, retire_lost_node_members, with_retired_members,
        };
        use crate::handlers::wireguard_mesh::admin_test_support::RecordingLostNodeMembers;
        use crate::services::hosted_services::RetiredMember;
        use crate::services::node_service::NodeError;
        use crate::services::node_service::ServingContainers;
        use axum::http::StatusCode;
        use temps_core::problemdetails::Problem;

        fn retired(member: &str, monitor_drop_error: Option<&str>) -> RetiredMember {
            RetiredMember {
                service_id: 7,
                service_name: "orders".to_string(),
                member: member.to_string(),
                monitor_drop_error: monitor_drop_error.map(str::to_string),
            }
        }

        #[tokio::test]
        async fn a_forced_removal_of_a_gone_host_retires_and_names_its_members() {
            let members = RecordingLostNodeMembers {
                retired: vec![
                    retired("orders-node-2", None),
                    retired(
                        "orders-node-3",
                        Some("the monitor did not answer within 20s"),
                    ),
                ],
                ..Default::default()
            };

            let notes = retire_lost_node_members(&members, 4, ServingContainers::RecordLost)
                .await
                .expect("retired");

            assert_eq!(*members.asked.lock().unwrap(), vec![4]);
            assert_eq!(notes.len(), 2, "{notes:?}");
            assert!(notes[0].contains("'orders-node-2'"), "{}", notes[0]);
            assert!(
                notes[0].contains("dropped from its cluster's monitor"),
                "{}",
                notes[0]
            );
            assert!(
                notes[1].contains("did not answer within 20s"),
                "{}",
                notes[1]
            );
            assert!(
                notes[1].contains("pg_autoctl drop node --force --name orders-node-3"),
                "{}",
                notes[1]
            );
        }

        /// A reachable node moves its members first; its removal never
        /// retires them.
        #[tokio::test]
        async fn a_reachable_node_retires_nothing() {
            let members = RecordingLostNodeMembers {
                retired: vec![retired("orders-node-2", None)],
                ..Default::default()
            };

            let notes = retire_lost_node_members(&members, 4, ServingContainers::Refuse)
                .await
                .expect("nothing to do");

            assert!(notes.is_empty());
            assert!(members.asked.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_failed_retirement_stops_the_removal_with_a_500_naming_the_node() {
            let members = RecordingLostNodeMembers {
                fail: true,
                ..Default::default()
            };

            let error = retire_lost_node_members(&members, 4, ServingContainers::RecordLost)
                .await
                .expect_err("refused");
            let problem = member_retirement_problem(&error);

            assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
            let body = serde_json::to_string(&problem.body).unwrap();
            assert!(body.contains("Cluster Members Not Retired"), "{body}");
            assert!(body.contains("monitor lookup failed"), "{body}");
            assert!(body.contains("was not removed"), "{body}");
            assert_eq!(problem.body.get("node_id"), Some(&serde_json::json!(4)));
        }

        /// A node that heartbeats again partway through keeps the members
        /// not yet retired: the removal stops with a 409 that names the
        /// member kept and lists the ones already retired.
        #[tokio::test]
        async fn a_node_that_came_back_mid_retirement_keeps_the_rest_with_a_409() {
            let members = RecordingLostNodeMembers {
                retired: vec![retired("orders-node-2", None)],
                fail: true,
                kept: true,
                ..Default::default()
            };

            let error = retire_lost_node_members(&members, 4, ServingContainers::RecordLost)
                .await
                .expect_err("kept");
            let problem = member_retirement_problem(&error);

            assert_eq!(problem.status_code, StatusCode::CONFLICT);
            let body = serde_json::to_string(&problem.body).unwrap();
            assert!(body.contains("Cluster Member Kept"), "{body}");
            assert!(body.contains("reachable again"), "{body}");
            assert!(body.contains("was not removed"), "{body}");
            let listed = problem.body.get("retired_members").expect("listed");
            assert!(listed.to_string().contains("orders-node-2"), "{listed}");
        }

        /// The node running a cluster's monitor refused to drop the member: the
        /// removal answers that refusal, not a 500, with the members already
        /// retired and that the node was not removed.
        #[tokio::test]
        async fn a_refused_monitor_drop_answers_the_refusal() {
            let refusal = temps_core::error_builder::conflict()
                .title("Node Agent Update Required")
                .detail("replaced")
                .value("error_code", "NODE_AGENT_UPDATE_REQUIRED")
                .value("node", "worker-b")
                .build();
            let members = RecordingLostNodeMembers {
                retired: vec![retired("orders-node-2", None)],
                fail: true,
                kept: true,
                refusal: Some(refusal),
                ..Default::default()
            };

            let error = retire_lost_node_members(&members, 4, ServingContainers::RecordLost)
                .await
                .expect_err("refused");
            let problem = member_retirement_problem(&error);

            assert_eq!(problem.status_code, StatusCode::CONFLICT);
            assert_eq!(problem.body["title"], "Node Agent Update Required");
            assert_eq!(problem.body["error_code"], "NODE_AGENT_UPDATE_REQUIRED");
            assert_eq!(problem.body["node"], "worker-b");
            assert_eq!(problem.body["node_id"], 4);
            let detail = problem.body["detail"].as_str().unwrap_or_default();
            assert!(detail.contains("was not removed"), "{detail}");
            assert!(problem.body["retired_members"]
                .to_string()
                .contains("orders-node-2"));
        }

        /// Members retired before the removal itself was refused stay
        /// retired: the refusal names them, with their manual monitor-drop
        /// command, and says nothing of retirement when there were none.
        #[test]
        fn a_refusal_after_retirement_names_the_members_retired() {
            let refusal = || {
                Problem::from(NodeError::ReachableAgain {
                    node_id: 4,
                    node_name: "worker-4".to_string(),
                })
            };
            let notes = vec![
                "postgres 'orders' (id 4) member 'orders-node-2': run `pg_autoctl drop node \
                 --force` on the monitor"
                    .to_string(),
            ];

            let problem = with_retired_members(refusal(), &notes);

            assert_eq!(problem.status_code, StatusCode::CONFLICT);
            assert_eq!(
                problem.body.get("retired_members"),
                Some(&serde_json::json!(notes))
            );
            assert!(!with_retired_members(refusal(), &[])
                .body
                .contains_key("retired_members"));
        }
    }

    // ── Admin routes: who may call them ─────────────────────────────────

    fn admin_router(db: MockDatabase) -> Router {
        use crate::handlers::wireguard_mesh::admin_test_support::node_admin_state;
        configure_admin_routes().with_state(node_admin_state(Arc::new(db.into_connection())))
    }

    #[tokio::test]
    async fn listing_a_nodes_containers_needs_a_caller_with_settings_read() {
        use crate::handlers::wireguard_mesh::admin_test_support::{mock_db, outsider, send};
        let uri = "/internal/nodes/4/containers";

        let (status, _, _) = send(admin_router(mock_db()), "GET", uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _, body) =
            send(admin_router(mock_db()), "GET", uri, None, Some(outsider())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn the_control_plane_container_list_answers_a_settings_reader() {
        use crate::handlers::wireguard_mesh::admin_test_support::{mock_db, send, settings_reader};
        let db = mock_db().append_query_results(vec![Vec::<deployment_containers::Model>::new()]);

        let (status, _, body) = send(
            admin_router(db),
            "GET",
            "/internal/nodes/0/containers",
            None,
            Some(settings_reader()),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 0, "{body}");
    }

    /// `GET /internal/nodes/{id}/build-limits` (#2049): the PUT's
    /// permission, the effective limits with whether they are defaults, and
    /// an explicit 400 for the control plane instead of "not found".
    #[tokio::test]
    async fn build_limits_read_needs_settings_write() {
        use crate::handlers::wireguard_mesh::admin_test_support::{mock_db, send, settings_reader};
        let uri = "/internal/nodes/1/build-limits";
        let (status, _, _) = send(admin_router(mock_db()), "GET", uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, body) = send(
            admin_router(mock_db()),
            "GET",
            uri,
            None,
            Some(settings_reader()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn build_limits_read_reports_defaults_and_saved_values() {
        use crate::handlers::wireguard_mesh::admin_test_support::{admin, mock_db, send};
        let uri = "/internal/nodes/1/build-limits";

        let db = mock_db().append_query_results(vec![vec![sample_node()]]);
        let (status, _, body) = send(admin_router(db), "GET", uri, None, Some(admin())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["node_id"], 1);
        assert_eq!(body["concurrency"], 1);
        assert_eq!(body["queue_wait_seconds"], 300);
        assert_eq!(body["build_timeout_seconds"], 1800);
        assert_eq!(body["is_default"], true, "{body}");
        assert_eq!(body["revision"], "0", "{body}");

        let mut saved = sample_node();
        saved.build_limits = Some(serde_json::json!({
            "concurrency": 4,
            "queue_wait_seconds": 60,
            "build_timeout_seconds": 900,
            "_version": 3,
        }));
        let db = mock_db().append_query_results(vec![vec![saved]]);
        let (status, _, body) = send(admin_router(db), "GET", uri, None, Some(admin())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["concurrency"], 4);
        assert_eq!(body["queue_wait_seconds"], 60);
        assert_eq!(body["build_timeout_seconds"], 900);
        assert_eq!(body["is_default"], false, "{body}");
        assert_eq!(body["revision"], "3", "the stored `_version`");
    }

    #[tokio::test]
    async fn the_control_plane_has_no_build_limits_rather_than_being_missing() {
        use crate::handlers::wireguard_mesh::admin_test_support::{admin, mock_db, send};
        for method in ["GET", "PUT"] {
            let body = (method == "PUT").then(|| {
                serde_json::json!({
                    "concurrency": 2,
                    "queue_wait_seconds": 60,
                    "build_timeout_seconds": 900
                })
            });
            let (status, _, problem) = send(
                admin_router(mock_db()),
                method,
                "/internal/nodes/0/build-limits",
                body,
                Some(admin()),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method}: {problem}");
            let detail = problem["detail"].as_str().unwrap_or_default();
            assert!(detail.contains("control plane"), "{method}: {detail}");
            assert!(!detail.contains("not found"), "{method}: {detail}");
        }
    }

    #[tokio::test]
    async fn a_non_worker_node_has_no_build_limits() {
        use crate::handlers::wireguard_mesh::admin_test_support::{admin, mock_db, send};
        let mut edge = sample_node();
        edge.role = "edge".to_string();
        let db = mock_db().append_query_results(vec![vec![edge]]);
        let (status, _, body) = send(
            admin_router(db),
            "GET",
            "/internal/nodes/1/build-limits",
            None,
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    #[tokio::test]
    async fn listing_edge_nodes_needs_a_caller_with_settings_read() {
        use crate::handlers::wireguard_mesh::admin_test_support::{mock_db, outsider, send};
        let uri = "/internal/edge/nodes";

        let (status, _, _) = send(admin_router(mock_db()), "GET", uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _, body) =
            send(admin_router(mock_db()), "GET", uri, None, Some(outsider())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    // ── Drain status and node removal with sandboxes (ADR-048) ──────────

    #[test]
    fn a_drained_node_with_sandboxes_cannot_be_removed() {
        let status = drain_status(
            4,
            "worker-4".into(),
            "drained".into(),
            counts(0, 0, 2),
            false,
        );
        assert!(status.drain_complete);
        assert!(!status.can_remove);
        assert_eq!(status.remaining_sandboxes, 2);
        assert!(
            status
                .message
                .contains("`bunx @temps-sdk/cli sandbox nodes evict worker-4`"),
            "{}",
            status.message
        );
    }

    #[test]
    fn an_offline_node_with_sandboxes_cannot_be_removed() {
        let status = drain_status(
            4,
            "worker-4".into(),
            "offline".into(),
            counts(0, 0, 1),
            false,
        );
        assert!(!status.can_remove);
        assert!(status.message.contains("still hosts 1 sandbox(es)"));
    }

    #[test]
    fn an_empty_drained_or_offline_node_can_be_removed() {
        for node_status in ["drained", "offline"] {
            let status = drain_status(
                4,
                "worker-4".into(),
                node_status.into(),
                counts(0, 0, 0),
                false,
            );
            assert!(status.can_remove, "{node_status}");
        }
        let draining = drain_status(
            4,
            "worker-4".into(),
            "draining".into(),
            counts(0, 0, 0),
            false,
        );
        assert!(draining.drain_complete && draining.can_remove);
    }

    fn counts(remaining: usize, serving: usize, sandboxes: u64) -> DrainCounts {
        DrainCounts {
            remaining_containers: remaining,
            serving_containers: serving,
            remaining_sandboxes: sandboxes,
            replica_shortfall: 0,
        }
    }

    #[test]
    fn a_node_still_draining_cannot_be_removed() {
        let draining = drain_status(
            4,
            "worker-4".into(),
            "draining".into(),
            counts(3, 3, 0),
            false,
        );
        assert!(!draining.drain_complete && !draining.can_remove);
        assert!(draining.message.contains("3 container(s)"));
    }

    /// An active node with nothing serving from it needs no drain first; one
    /// with workloads does, and says how many.
    #[test]
    fn an_empty_active_node_can_be_removed_and_a_busy_one_cannot() {
        // Leftover containers no deployment uses do not hold it: the removal
        // cleans them up.
        let empty = drain_status(
            4,
            "worker-4".into(),
            "active".into(),
            counts(2, 0, 0),
            false,
        );
        assert!(empty.can_remove && !empty.drain_complete);
        assert!(
            empty.message.contains("without draining"),
            "{}",
            empty.message
        );

        let busy = drain_status(
            4,
            "worker-4".into(),
            "active".into(),
            counts(3, 2, 0),
            false,
        );
        assert!(!busy.can_remove);
        assert!(busy.message.contains("2 container(s)"), "{}", busy.message);

        let sandboxes = drain_status(
            4,
            "worker-4".into(),
            "active".into(),
            counts(0, 0, 1),
            false,
        );
        assert!(!sandboxes.can_remove);
        assert!(
            sandboxes.message.contains("1 sandbox(es)"),
            "{}",
            sandboxes.message
        );

        // An unreachable node keeps the force flow (ADR 057).
        let gone = drain_status(4, "worker-4".into(), "active".into(), counts(0, 0, 0), true);
        assert!(!gone.can_remove);
    }

    fn ha_member(node_id: i32) -> crate::services::hosted_services::NodeHostedService {
        crate::services::hosted_services::NodeHostedService {
            node_id,
            service_id: 12,
            service_name: "orders-db".to_string(),
            service_type: "postgres".to_string(),
            member: Some("orders-db-node-2".to_string()),
            member_role: Some("replica".to_string()),
        }
    }

    /// F-node-2: a drained node with an HA member still on it is not
    /// removable, and the status names the member and how to move it.
    #[test]
    fn a_drained_node_with_an_ha_member_cannot_be_removed() {
        let drained = drain_status_hosting(
            4,
            "worker-4".into(),
            "drained".into(),
            counts(0, 0, 0),
            false,
            vec![ha_member(4)],
        );
        assert!(drained.drain_complete);
        assert!(!drained.can_remove);
        assert_eq!(drained.hosted_services.len(), 1);
        assert_eq!(
            drained.hosted_services[0].description,
            "postgres 'orders-db' (id 12) member 'orders-db-node-2' (replica)"
        );
        assert!(
            drained.message.contains("member 'orders-db-node-2'")
                && drained.message.contains("Members tab"),
            "{}",
            drained.message
        );
        assert!(
            !drained.message.contains("can be safely"),
            "{}",
            drained.message
        );

        // Empty of members it is removable again, with the usual message.
        let empty = drain_status_hosting(
            4,
            "worker-4".into(),
            "drained".into(),
            counts(0, 0, 0),
            false,
            Vec::new(),
        );
        assert!(empty.can_remove && empty.hosted_services.is_empty());

        // An offline node and an empty active one are held the same way.
        for (status, unreachable) in [("offline", true), ("active", false)] {
            let held = drain_status_hosting(
                4,
                "worker-4".into(),
                status.into(),
                counts(0, 0, 0),
                unreachable,
                vec![ha_member(4)],
            );
            assert!(!held.can_remove, "{status}");
        }
    }

    /// Still draining, the status says up front which members it will not
    /// move; with sandboxes too, the sandbox message comes first.
    #[test]
    fn a_draining_node_names_the_members_it_will_not_move() {
        let draining = drain_status_hosting(
            4,
            "worker-4".into(),
            "draining".into(),
            counts(2, 2, 0),
            false,
            vec![ha_member(4)],
        );
        assert!(draining.message.starts_with("Draining: 2 container(s)"));
        assert!(
            draining.message.contains("orders-db-node-2"),
            "{}",
            draining.message
        );

        let sandboxes = drain_status_hosting(
            4,
            "worker-4".into(),
            "drained".into(),
            counts(0, 0, 1),
            false,
            vec![ha_member(4)],
        );
        assert!(!sandboxes.can_remove);
        assert!(
            sandboxes.message.contains("sandbox"),
            "{}",
            sandboxes.message
        );
        assert!(
            sandboxes.message.contains("orders-db-node-2"),
            "{}",
            sandboxes.message
        );
    }

    /// A drain whose node stopped heartbeating can never move its
    /// containers; the status says so and points at removing it anyway.
    #[test]
    fn a_drain_on_an_unreachable_node_says_it_cannot_finish() {
        let stuck = drain_status(
            4,
            "worker-4".into(),
            "draining".into(),
            counts(1, 1, 0),
            true,
        );
        assert!(!stuck.drain_complete && !stuck.can_remove);
        assert!(stuck.message.contains("cannot finish"), "{}", stuck.message);
        assert!(
            stuck.message.contains("remove the node anyway"),
            "{}",
            stuck.message
        );
    }

    #[tokio::test]
    async fn removing_a_node_with_sandboxes_is_a_typed_conflict_naming_the_node() {
        let problem = Problem::from(NodeError::HasLiveSandboxes {
            node_id: 4,
            node_name: "worker-4".into(),
            count: 2,
        });
        let response = problem.into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["type"], NODE_HOSTS_SANDBOXES_PROBLEM_TYPE);
        assert_eq!(body["node_id"], 4);
        assert_eq!(body["node_name"], "worker-4");
        assert_eq!(body["live_sandboxes"], 2);
        let detail = body["detail"].as_str().expect("detail");
        assert!(
            detail.contains("`bunx @temps-sdk/cli sandbox nodes evict worker-4`"),
            "{detail}"
        );
        assert!(
            detail.contains("`bunx @temps-sdk/cli sandbox nodes show worker-4`"),
            "{detail}"
        );
        assert!(!detail.contains("<node>"), "{detail}");
    }

    // ── Capability: who can act on the advertised remedy ────────────────

    fn sample_user() -> temps_entities::users::Model {
        temps_entities::users::Model {
            id: 1,
            name: "Test User".to_string(),
            email: "user@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// An admin follows "Add worker node" to a page that works.
    #[test]
    fn capability_lets_an_admin_add_a_worker_node() {
        let auth = temps_auth::AuthContext::new_session(sample_user(), temps_auth::Role::Admin);
        assert!(can_manage_worker_nodes(&auth));
    }

    /// A regular project user can see *that* a worker node is needed — that is
    /// why the endpoint needs no permission — but must not be handed an action
    /// that lands on "Failed to load worker nodes".
    #[test]
    fn capability_does_not_offer_a_regular_user_an_action_they_cannot_take() {
        for role in [
            temps_auth::Role::User,
            temps_auth::Role::Reader,
            temps_auth::Role::ApiReader,
        ] {
            let auth = temps_auth::AuthContext::new_session(sample_user(), role.clone());
            assert!(
                !can_manage_worker_nodes(&auth),
                "role {role} must not be offered the add-worker-node action"
            );
        }
    }

    /// Read-only settings access is not enough: minting an enrollment token is
    /// a `SettingsWrite` operation, so the page would half-work.
    #[test]
    fn capability_requires_settings_write_not_just_read() {
        let auth = temps_auth::AuthContext::new_api_key(
            sample_user(),
            None,
            Some(vec![temps_auth::Permission::SettingsRead]),
            "read-only".to_string(),
            7,
        );
        assert!(!can_manage_worker_nodes(&auth));

        let auth = temps_auth::AuthContext::new_api_key(
            sample_user(),
            None,
            Some(vec![
                temps_auth::Permission::SettingsRead,
                temps_auth::Permission::SettingsWrite,
            ]),
            "node-admin".to_string(),
            8,
        );
        assert!(can_manage_worker_nodes(&auth));
    }

    fn sample_node() -> nodes::Model {
        nodes::Model {
            architecture: None,
            id: 1,
            name: "worker-1".to_string(),
            token_hash: sha256_hex("test-token"),
            token_encrypted: None,
            address: "https://10.100.0.2:3100".to_string(),
            private_address: "10.100.0.2".to_string(),
            public_endpoint: None,
            wg_public_key: None,
            role: "worker".to_string(),
            status: "active".to_string(),
            labels: serde_json::json!({}),
            capacity: serde_json::json!({}),
            last_heartbeat: Some(chrono::Utc::now()),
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

    /// What this thread logged while the guard from [`CapturedLogs::install`] lives.
    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLogs {
        fn install(&self) -> tracing::subscriber::DefaultGuard {
            tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_ansi(false)
                    .with_writer(self.clone())
                    .finish(),
            )
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// A worker whose token cannot be used loses its deployer: the operator has
    /// to be able to find out which node and why, without the token in the log.
    #[tokio::test]
    async fn a_node_token_that_cannot_be_used_is_logged_with_the_node_and_without_the_token() {
        let encryption =
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap();
        let config = config_service_with(temps_config::AppSettings::default());
        let undecryptable = "stored-token-ciphertext";
        let not_text = encryption.encrypt(&[0xff, 0xfe, 0xfd]).unwrap();

        for (token, failure) in [
            (
                undecryptable.to_string(),
                "decrypting the node's token failed",
            ),
            (not_text.clone(), "the node's decrypted token is not UTF-8"),
        ] {
            let mut node = sample_node();
            node.id = 42;
            node.token_encrypted = Some(token);

            let logs = CapturedLogs::default();
            let deployer = {
                let _guard = logs.install();
                create_remote_deployer(&node, &config, &encryption).await
            };

            assert!(deployer.is_none());
            let text = logs.text();
            assert!(text.contains("ERROR"), "{text}");
            assert!(text.contains("node_id=42"), "{text}");
            assert!(text.contains("worker-1"), "{text}");
            assert!(text.contains(failure), "{text}");
            assert!(!text.contains(undecryptable), "{text}");
            assert!(!text.contains(&not_text), "{text}");
        }
    }

    /// A node with no stored token is a normal state, not a failure.
    #[tokio::test]
    async fn a_node_without_a_token_has_no_deployer_and_logs_nothing() {
        let encryption =
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap();
        let config = config_service_with(temps_config::AppSettings::default());

        let logs = CapturedLogs::default();
        let deployer = {
            let _guard = logs.install();
            create_remote_deployer(&sample_node(), &config, &encryption).await
        };

        assert!(deployer.is_none());
        assert_eq!(logs.text(), "");
    }

    fn make_app(db: sea_orm::DatabaseConnection) -> axum::Router {
        make_app_with_settings(db, temps_config::AppSettings::default())
    }

    fn make_app_with_settings(
        db: sea_orm::DatabaseConnection,
        settings: AppSettings,
    ) -> axum::Router {
        let db = Arc::new(db);
        let config_service = config_service_with(settings);
        let encryption_service = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        // The enrollment-token service gets its OWN mock DB that returns no
        // matching token (-> InvalidToken), so the register tests exercise the
        // legacy-shared-token fallback path while the main `db` keeps its own
        // node-flow query sequence intact.
        let test_db_for_enrollment = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![
                    Vec::<temps_entities::node_enrollment_tokens::Model>::new(),
                ])
                .into_connection(),
        );
        make_app_with_enrollment(
            db,
            config_service,
            encryption_service,
            test_db_for_enrollment,
        )
    }

    /// A `ConfigService` whose settings are `settings`.
    fn config_service_with(
        settings: temps_config::AppSettings,
    ) -> Arc<temps_config::ConfigService> {
        // Create a separate mock DB for ConfigService that returns settings
        let settings_json = settings.to_json();
        let config_db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![temps_entities::settings::Model {
                id: 1,
                data: settings_json,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }]])
            .into_connection();
        Arc::new(temps_config::ConfigService::new(
            test_server_config(),
            Arc::new(config_db),
        ))
    }

    fn test_server_config() -> Arc<temps_config::ServerConfig> {
        Arc::new(temps_config::ServerConfig {
            address: "127.0.0.1:3000".to_string(),
            database_url: "postgres://test".to_string(),
            tls_address: None,
            console_address: "127.0.0.1:0".to_string(),
            console_admin_address: None,
            console_ingress_address: None,
            admin_allowed_ips: Vec::new(),
            admin_allowed_hosts: Vec::new(),
            admin_trust_forwarded_for: false,
            data_dir: std::path::PathBuf::from("/tmp/temps-test"),
            auth_secret: "test-secret".to_string(),
            encryption_key: "test-key".to_string(),
            api_base_url: "/api".to_string(),
            postgres_max_connections: None,
            postgres_min_connections: None,
            postgres_connect_timeout_secs: None,
            postgres_acquire_timeout_secs: None,
            postgres_idle_timeout_secs: None,
            postgres_max_lifetime_secs: None,
            clickhouse_url: None,
            clickhouse_database: None,
            clickhouse_user: None,
            clickhouse_password: None,
            docker_extra_networks: Vec::new(),
        })
    }

    /// [`make_app_with_settings`] with the enrollment-token service on
    /// `enrollment_db`, for tests that register with an enrollment token.
    fn make_app_with_enrollment(
        db: Arc<sea_orm::DatabaseConnection>,
        config_service: Arc<temps_config::ConfigService>,
        encryption_service: Arc<temps_core::EncryptionService>,
        test_db_for_enrollment: Arc<sea_orm::DatabaseConnection>,
    ) -> axum::Router {
        make_app_with_audit(
            db,
            config_service,
            encryption_service,
            test_db_for_enrollment,
            Arc::new(RecordingAuditLogger::default()),
        )
    }

    fn make_app_with_audit(
        db: Arc<sea_orm::DatabaseConnection>,
        config_service: Arc<temps_config::ConfigService>,
        encryption_service: Arc<temps_core::EncryptionService>,
        test_db_for_enrollment: Arc<sea_orm::DatabaseConnection>,
        audit_service: Arc<dyn temps_core::AuditLogger>,
    ) -> axum::Router {
        let node_service = Arc::new(NodeService::new(db.clone()));
        let app_state = Arc::new(NodeAppState {
            node_service,
            db,
            config_service,
            encryption_service,
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            rate_limiter: Arc::new(RegistrationRateLimiter::new()),
            plane_identity_rate_limiter: Arc::new(RegistrationRateLimiter::new()),
            enrollment_token_service: Arc::new(temps_config::EnrollmentTokenService::new(
                test_db_for_enrollment,
            )),
            alarm_service: None,
            audit_service,
            metrics_store: None,
            service_address_follower: None,
        });
        // The production router is served with connect info; tests use `oneshot`
        // (no peer address), so inject a mock so the `ConnectInfo` extractor
        // resolves.
        let mock_peer: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        configure_routes()
            .layer(axum::extract::connect_info::MockConnectInfo(mock_peer))
            .with_state(app_state)
    }

    fn settings_with_join_token() -> temps_config::AppSettings {
        let mut settings = temps_config::AppSettings::default();
        settings.multi_node.join_token_hash = Some(sha256_hex("test-join-token"));
        // Most registration tests exercise the explicit legacy migration mode;
        // mTLS enforcement has dedicated tests below.
        settings.multi_node.require_mtls = false;
        settings
    }

    // ── Agent-reported platform sanitization ────────────────────────────

    /// Captures audit operations so tests can assert one was written.
    #[derive(Default)]
    struct RecordingAuditLogger {
        operations: std::sync::Mutex<Vec<String>>,
        /// Each operation with the payload it would store.
        payloads: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::audit::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.operations
                .lock()
                .unwrap()
                .push(operation.operation_type());
            self.payloads
                .lock()
                .unwrap()
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

    /// A node's architecture decides where images are placed and is supplied
    /// by the node itself, so a change to it is auditable — a repointed daemon
    /// looks identical to something impersonating the node.
    #[test]
    fn test_architecture_change_is_an_auditable_operation() {
        use temps_core::audit::AuditOperation;

        let audit = NodeArchitectureChangedAudit {
            context: AuditContext {
                user_id: 0,
                ip_address: Some("10.100.0.7".to_string()),
                user_agent: "temps-agent/node-7".to_string(),
            },
            node_id: 7,
            node_name: "worker-arm".to_string(),
            from: Some("linux/amd64".to_string()),
            to: "linux/arm64".to_string(),
        };

        assert_eq!(
            audit.operation_type(),
            "NODE_ARCHITECTURE_CHANGED".to_string()
        );
        let serialized = AuditOperation::serialize(&audit).expect("serializes");
        // Both sides of the transition have to be in the record, or it can't
        // answer "what changed" months later.
        assert!(serialized.contains("linux/amd64"), "got: {serialized}");
        assert!(serialized.contains("linux/arm64"), "got: {serialized}");
        assert!(serialized.contains("worker-arm"), "got: {serialized}");
        // The peer address is what distinguishes an operator repointing the
        // daemon from something else reporting as this node.
        assert!(
            serialized.contains("10.100.0.7"),
            "the peer address must be recorded: {serialized}"
        );
    }

    #[test]
    fn test_normalize_reported_platform_canonicalizes_spellings() {
        // `docker info` kernel spellings become the OCI ones, so later
        // comparisons are plain string equality.
        assert_eq!(
            normalize_reported_platform(Some("linux/x86_64")).as_deref(),
            Some("linux/amd64")
        );
        assert_eq!(
            normalize_reported_platform(Some("linux/aarch64")).as_deref(),
            Some("linux/arm64")
        );
        assert_eq!(
            normalize_reported_platform(Some("  Linux/ARM64  ")).as_deref(),
            Some("linux/arm64")
        );
        // Bare architecture: Linux is the only OS Temps deploys containers on.
        assert_eq!(
            normalize_reported_platform(Some("arm64")).as_deref(),
            Some("linux/arm64")
        );
    }

    #[test]
    fn test_normalize_reported_platform_rejects_junk() {
        // Absent / blank means "not reported", never an empty platform.
        assert_eq!(normalize_reported_platform(None), None);
        assert_eq!(normalize_reported_platform(Some("")), None);
        assert_eq!(normalize_reported_platform(Some("   ")), None);

        // This is a network boundary: an authenticated-but-hostile agent must
        // not be able to write markup, control characters, or an unbounded
        // blob into a column the admin console renders.
        assert_eq!(
            normalize_reported_platform(Some("<script>alert(1)</script>")),
            None
        );
        assert_eq!(normalize_reported_platform(Some("linux/amd64\n\rX")), None);
        assert_eq!(
            normalize_reported_platform(Some("linux/amd64; DROP TABLE")),
            None
        );
        assert_eq!(
            normalize_reported_platform(Some(&"a".repeat(MAX_REPORTED_PLATFORM_LEN + 1))),
            None
        );
    }

    #[test]
    fn test_normalize_reported_platform_passes_through_unknown_architectures() {
        // A platform we don't know about must survive verbatim rather than be
        // coerced to amd64 — it has to fail a comparison, not fake a match.
        assert_eq!(
            normalize_reported_platform(Some("linux/riscv64")).as_deref(),
            Some("linux/riscv64")
        );
    }

    #[test]
    fn test_heartbeat_api_request_deserializes_without_dns_resolver_field() {
        // Older agent binaries never send `dns_resolver` at all — the field
        // must default to `None` rather than fail deserialization, same
        // treatment as every other optional heartbeat field.
        let json = r#"{"capacity": {"cpu_percent": 10}}"#;
        let req: HeartbeatApiRequest = serde_json::from_str(json).unwrap();
        assert!(req.dns_resolver.is_none());
    }

    #[test]
    fn the_heartbeat_answer_carries_the_private_server_setting() {
        for private in [true, false] {
            let _setting = temps_core::outbound::testing::private_server(private);
            let answer = HeartbeatResponse::received(true, false, None);
            assert_eq!(
                serde_json::to_value(answer).unwrap()["private_server"],
                private
            );
        }
    }

    #[test]
    fn test_heartbeat_instance_reports_are_optional_and_unreadable_ones_are_dropped() {
        let old: HeartbeatApiRequest = serde_json::from_str(r#"{"capacity": {}}"#).unwrap();
        assert!(old.instances.is_none());

        let json = r#"{
            "capacity": {"node_capabilities": ["state_stream"]},
            "instances": [
                {"instance_id": 4, "phase": "running", "conditions": []},
                {"instance_id": "not-a-number", "phase": "running"},
                {"instance_id": 5, "phase": "failed", "exit_code": 2}
            ]
        }"#;
        let req: HeartbeatApiRequest = serde_json::from_str(json).unwrap();
        let reports = req.instances.expect("instances must deserialize");
        let ids: Vec<i64> = reports.iter().map(|r| r.instance_id).collect();
        assert_eq!(ids, vec![4, 5]);
        assert_eq!(reports[1].exit_code, Some(2));
    }

    #[test]
    fn test_heartbeat_api_request_deserializes_dns_resolver_field() {
        let json = r#"{
            "capacity": {},
            "dns_resolver": {
                "running": true,
                "tasks_alive": false,
                "last_sync_success_at": null,
                "consecutive_sync_failures": 3,
                "last_sync_error": "sync tick failed: connection refused",
                "record_count": 12
            }
        }"#;
        let req: HeartbeatApiRequest = serde_json::from_str(json).unwrap();
        let dns = req.dns_resolver.expect("dns_resolver must deserialize");
        assert!(dns.running);
        assert!(!dns.tasks_alive);
        assert!(dns.last_sync_success_at.is_none());
        assert_eq!(dns.consecutive_sync_failures, 3);
        assert_eq!(
            dns.last_sync_error.as_deref(),
            Some("sync tick failed: connection refused")
        );
        assert_eq!(dns.record_count, 12);
    }

    #[test]
    fn test_dns_resolver_heartbeat_update_converts_wire_to_service_dto() {
        let wire = DnsResolverHeartbeat {
            running: true,
            tasks_alive: true,
            last_sync_success_at: None,
            consecutive_sync_failures: 5,
            last_sync_error: Some("boom".to_string()),
            record_count: 100,
        };
        let update = dns_resolver_heartbeat_update(wire);
        assert!(update.running);
        assert!(update.tasks_alive);
        assert_eq!(update.consecutive_sync_failures, 5);
        assert_eq!(update.last_sync_error.as_deref(), Some("boom"));
        assert_eq!(update.record_count, 100);
    }

    /// A wire counter that somehow exceeds `i32::MAX` must clamp rather than
    /// silently wrap or panic — the heartbeat is best-effort telemetry, not
    /// something worth dropping the whole report over.
    #[test]
    fn test_dns_resolver_heartbeat_update_clamps_oversized_counters() {
        let wire = DnsResolverHeartbeat {
            running: true,
            tasks_alive: true,
            last_sync_success_at: None,
            consecutive_sync_failures: u32::MAX,
            last_sync_error: None,
            record_count: i64::MAX,
        };
        let update = dns_resolver_heartbeat_update(wire);
        assert_eq!(update.consecutive_sync_failures, i32::MAX);
        assert_eq!(update.record_count, i32::MAX);
    }

    #[test]
    fn test_no_compatible_node_maps_to_conflict() {
        let problem: Problem = NodeError::NoCompatibleNode {
            image_platforms: "linux/arm64".to_string(),
            local_platform: "linux/amd64".to_string(),
        }
        .into();
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
    }

    #[test]
    fn test_registration_rate_limiter_blocks_per_ip_and_is_per_ip_scoped() {
        let rl = RegistrationRateLimiter::new();
        let ip1: std::net::IpAddr = "10.0.0.1".parse().unwrap();

        // The per-IP window allows PER_IP_MAX attempts...
        for _ in 0..RegistrationRateLimiter::PER_IP_MAX {
            assert!(rl.check(ip1).is_ok());
        }
        // ...and rejects the next one with a retry-after hint.
        let retry = rl.check(ip1).unwrap_err();
        assert!(retry > 0 && retry <= RegistrationRateLimiter::WINDOW_SECS + 1);

        // A different source IP has its own independent window.
        let ip2: std::net::IpAddr = "10.0.0.2".parse().unwrap();
        assert!(rl.check(ip2).is_ok());
    }

    /// A registration request body for `name` at `private_address`.
    fn register_body(name: &str, private_address: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "token": "test-token",
            "join_token": "test-join-token",
            "address": format!("https://{private_address}:3100"),
            "private_address": private_address,
        })
    }

    async fn post_register(app: Router, body: &serde_json::Value) -> axum::response::Response {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/nodes/register")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn test_register_node_rejects_the_control_plane_external_host_as_name() {
        // A worker named after the control plane's host would get a cluster-CA
        // leaf valid for it. Refused before any database work.
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let mut settings = settings_with_join_token();
        settings.external_url = Some("https://Temps.Example.com/".to_string());
        let app = make_app_with_settings(db, settings);

        let response = post_register(app, &register_body("temps.example.com", "10.100.0.2")).await;

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["title"], "Control Plane Identity");
        assert!(problem["detail"]
            .as_str()
            .unwrap()
            .contains("'temps.example.com' is the control plane's host"));
    }

    #[tokio::test]
    async fn test_register_node_rejects_the_control_plane_mesh_address() {
        // Mesh-paired nodes verify the control plane at its mesh address
        // against the cluster CA, so no worker may hold that address as a SAN.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![
                crate::handlers::wireguard_mesh::admin_test_support::network_config(true, true),
            ]])
            .into_connection();
        let app = make_app_with_settings(db, settings_with_join_token());

        let response = post_register(app, &register_body("worker-9", "10.201.0.1")).await;

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(problem["detail"]
            .as_str()
            .unwrap()
            .contains("'10.201.0.1' is the control plane's mesh address"));
    }

    #[tokio::test]
    async fn test_register_node_rejects_an_address_in_the_mesh_pool_while_the_mesh_is_off() {
        // The pool is reserved before the mesh exists: a leaf signed now for
        // 10.201.x.x would still be valid once those addresses are assigned.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![
                crate::handlers::wireguard_mesh::admin_test_support::network_config(false, false),
            ]])
            .into_connection();
        let app = make_app_with_settings(db, settings_with_join_token());

        let response = post_register(app, &register_body("worker-9", "10.201.7.7")).await;

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["title"], "Mesh Address Reserved");
        let detail = problem["detail"].as_str().unwrap();
        assert!(detail.contains("'10.201.7.7'"), "{detail}");
        assert!(detail.contains("10.201.0.0/16"), "{detail}");
    }

    /// An enrollment token row for a pairing of the node `name`.
    fn pairing_token(id: i32, name: &str) -> temps_entities::node_enrollment_tokens::Model {
        let now = chrono::Utc::now();
        temps_entities::node_enrollment_tokens::Model {
            id,
            token_hash: sha256_hex("pairing-join-token"),
            max_uses: 1,
            used_count: 0,
            expires_at: now + chrono::Duration::minutes(30),
            bound_node_name: Some(name.to_string()),
            bound_labels: None,
            created_by_user_id: None,
            revoked_at: None,
            ca_fingerprint: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// A registration of `edge-1` redeeming a pairing's enrollment token,
    /// arriving with `node_api_peer` (as the mesh listener sets it) or
    /// without it (any other listener). Returns the response and the SQL the
    /// enrollment-token service ran.
    async fn register_with_pairing_token(
        node_api_peer: Option<std::net::SocketAddr>,
        node_name: &str,
    ) -> (axum::response::Response, Vec<String>) {
        let token_id = 41;
        let now = chrono::Utc::now();
        let pairing = temps_entities::node_pairings::Model {
            id: 5,
            pairing_id: "pairing-id".into(),
            name: "edge-1".into(),
            node_endpoint: Some("10.100.0.2:51820".into()),
            mesh_address: "10.201.0.7".into(),
            secret_encrypted: "secret".into(),
            enrollment_token_id: token_id,
            public_key: Some("a2V5LWZvci10aGUtcGFpcmVkLW5vZGUtMzItYnl0ZXM=".into()),
            status: "key_received".into(),
            last_error: None,
            last_rejection: None,
            last_attempt_at: None,
            key_received_at: Some(now),
            expires_at: now + chrono::Duration::minutes(30),
            node_id: None,
            created_by_user_id: None,
            dialing_until: None,
            created_at: now,
            updated_at: now,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![pairing]])
            .into_connection();
        let enrollment_db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![pairing_token(token_id, "edge-1")]])
                .into_connection(),
        );
        let encryption_service = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let mut app = make_app_with_enrollment(
            Arc::new(db),
            config_service_with(settings_with_join_token()),
            encryption_service,
            enrollment_db.clone(),
        );
        if let Some(peer) = node_api_peer {
            app = app.layer(axum::Extension(NodeApiPeer(peer)));
        }
        let mut body = register_body(node_name, "10.100.0.2");
        body["join_token"] = serde_json::json!("pairing-join-token");
        let response = post_register(app, &body).await;
        let log = Arc::try_unwrap(enrollment_db)
            .map(|db| {
                db.into_transaction_log()
                    .into_iter()
                    .map(|transaction| format!("{transaction:?}"))
                    .collect()
            })
            .unwrap_or_default();
        (response, log)
    }

    async fn problem_of(response: axum::response::Response) -> serde_json::Value {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn test_a_pairing_token_is_refused_on_the_public_api() {
        // ADR 048: a leaked pairing code only pairs from the pairing's
        // address. Its token reaching the public register endpoint, from
        // anywhere, is refused before consumption, so the real node can still pair.
        let (response, log) = register_with_pairing_token(None, "edge-1").await;

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let problem = problem_of(response).await;
        assert_eq!(problem["title"], "Pairing Token Outside The Mesh");
        let detail = problem["detail"].as_str().unwrap();
        assert!(detail.contains("pairing 'edge-1' (id 5)"), "{detail}");
        assert!(detail.contains("outside the mesh node API"), "{detail}");
        assert!(detail.contains("10.201.0.7"), "{detail}");
        assert!(
            log.iter().all(|sql| !sql.contains("UPDATE")),
            "a refused source must never consume a token: {log:?}"
        );
    }

    #[tokio::test]
    async fn a_wrong_name_from_a_leaked_pairing_code_does_not_consume_it() {
        for peer in [None, Some("10.201.0.7:40100".parse().unwrap())] {
            let (response, log) = register_with_pairing_token(peer, "wrong-name").await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(!log.is_empty());
            assert!(log.iter().all(|sql| !sql.contains("UPDATE")), "{log:?}");
        }
    }

    #[tokio::test]
    async fn test_a_pairing_token_is_refused_from_another_mesh_member() {
        let peer: std::net::SocketAddr = "10.201.0.9:40100".parse().unwrap();
        let (response, _) = register_with_pairing_token(Some(peer), "edge-1").await;

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let problem = problem_of(response).await;
        let detail = problem["detail"].as_str().unwrap();
        assert!(detail.contains("from mesh address 10.201.0.9"), "{detail}");
        assert!(detail.contains("(10.201.0.7)"), "{detail}");
    }

    #[tokio::test]
    async fn certificate_reservation_failure_restores_enrollment_token() {
        let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let mut settings = settings_with_join_token();
        settings.multi_node.cluster_ca_cert_pem = Some(ca.cert_pem);
        settings.multi_node.cluster_ca_key_encrypted =
            Some(encryption.encrypt(ca.key_pem.as_bytes()).unwrap());
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<temps_entities::node_pairings::Model>::new()])
                // A pool change has reserved the address before the certificate
                // reservation obtains its lock. No certificate can leave the request.
                .append_query_results(vec![vec![
                    crate::handlers::wireguard_mesh::admin_test_support::network_config(
                        false, false,
                    ),
                ]])
                .into_connection(),
        );
        let enrollment_db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![pairing_token(41, "edge-1")]])
                .append_query_results(vec![vec![pairing_token(41, "edge-1")]])
                .append_query_results(vec![vec![pairing_token(41, "edge-1")]])
                .append_exec_results(vec![
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1
                    };
                    2
                ])
                .into_connection(),
        );
        let app = make_app_with_enrollment(
            db,
            config_service_with(settings),
            encryption,
            enrollment_db.clone(),
        );
        let csr = temps_core::node_pki::generate_node_keypair_csr("edge-1", &["10.201.7.7".into()])
            .unwrap();
        let mut body = register_body("edge-1", "10.201.7.7");
        body["join_token"] = serde_json::json!("pairing-join-token");
        body["csr_pem"] = serde_json::json!(csr.csr_pem);
        let response = post_register(app, &body).await;
        assert!(!response.status().is_success());
        let problem = problem_of(response).await;
        assert!(
            problem["detail"]
                .as_str()
                .unwrap()
                .contains("reserved mesh pool"),
            "{problem}"
        );
        let log = Arc::try_unwrap(enrollment_db)
            .unwrap()
            .into_transaction_log();
        assert!(!log.is_empty());
        assert!(
            log.iter()
                .any(|sql| format!("{sql:?}").contains("used_count = used_count - 1")),
            "{log:?}"
        );
    }

    #[tokio::test]
    async fn a_losing_token_claim_never_reserves_certificate_addresses() {
        let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let mut settings = settings_with_join_token();
        settings.multi_node.cluster_ca_cert_pem = Some(ca.cert_pem);
        settings.multi_node.cluster_ca_key_encrypted =
            Some(encryption.encrypt(ca.key_pem.as_bytes()).unwrap());
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<temps_entities::node_pairings::Model>::new()])
                .into_connection(),
        );
        let enrollment_db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![pairing_token(41, "edge-1")]])
                .append_query_results(vec![vec![pairing_token(41, "edge-1")]])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let app = make_app_with_enrollment(
            db.clone(),
            config_service_with(settings),
            encryption,
            enrollment_db,
        );
        let csr = temps_core::node_pki::generate_node_keypair_csr("edge-1", &["10.100.0.2".into()])
            .unwrap();
        let mut body = register_body("edge-1", "10.100.0.2");
        body["join_token"] = serde_json::json!("pairing-join-token");
        body["csr_pem"] = serde_json::json!(csr.csr_pem);
        let response = post_register(app, &body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            problem_of(response).await["title"],
            "Enrollment Token Not Usable"
        );
        let log = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert_eq!(
            log.len(),
            1,
            "only the source check may reach the node DB: {log:?}"
        );
        assert!(!format!("{log:?}").contains("cluster_certificate_addresses"));
    }

    #[tokio::test]
    async fn test_register_node_success() {
        let node = sample_node();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // Control-plane identity guard: the mesh is off, the addresses
            // are outside its pool, and no member or pairing holds them
            .append_query_results(vec![vec![
                crate::handlers::wireguard_mesh::admin_test_support::network_config(false, false),
            ]])
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .append_query_results(vec![Vec::<temps_entities::node_pairings::Model>::new()])
            // Check for duplicate name (returns empty)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            // Identity guard: name/address not claimed by another node
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            // Insert returns the new node
            .append_query_results(vec![vec![node.clone()]])
            .into_connection();

        let app = make_app_with_settings(db, settings_with_join_token());
        let body = serde_json::json!({
            "name": "worker-1",
            "token": "test-token",
            "join_token": "test-join-token",
            "address": "https://10.100.0.2:3100",
            "private_address": "10.100.0.2"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/register")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
    }

    /// A router for which registering `node` over the shared join token
    /// succeeds, recording to `audit`, and that registration.
    fn registration_of(
        node: &nodes::Model,
        audit: Arc<dyn temps_core::AuditLogger>,
    ) -> (axum::Router, Request<Body>) {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![
                crate::handlers::wireguard_mesh::admin_test_support::network_config(false, false),
            ]])
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .append_query_results(vec![Vec::<temps_entities::node_pairings::Model>::new()])
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .append_query_results(vec![vec![node.clone()]])
            .into_connection();
        let app = make_app_with_audit(
            Arc::new(db),
            config_service_with(settings_with_join_token()),
            Arc::new(
                temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
            ),
            // No enrollment token matches, so the shared join token is used.
            Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(vec![
                        Vec::<temps_entities::node_enrollment_tokens::Model>::new(),
                    ])
                    .into_connection(),
            ),
            audit,
        );
        let body = serde_json::json!({
            "name": "worker-1",
            "token": "test-token",
            "join_token": "test-join-token",
            "address": "https://10.100.0.2:3100",
            "private_address": "10.100.0.2"
        });
        let request = Request::builder()
            .method("POST")
            .uri("/internal/nodes/register")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        (app, request)
    }

    /// A node that registers is recorded in the audit trail, as an event the
    /// security notifications announce, naming the node and not its token.
    #[tokio::test]
    async fn a_registered_node_is_audited_without_its_token() {
        let node = sample_node();
        let audit = Arc::new(RecordingAuditLogger::default());
        let (app, request) = registration_of(&node, audit.clone());

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
        let payloads = audit.payloads.lock().unwrap().clone();
        let (operation, payload) = payloads
            .iter()
            .find(|(operation, _)| operation == "NODE_REGISTERED")
            .expect("the registration is audited");
        assert!(!payload.contains("test-token"), "{payload}");
        assert!(!payload.contains("test-join-token"), "{payload}");
        let event = temps_core::security_events::classify_security_event(operation, None, payload)
            .unwrap()
            .expect("a registered node is a security event");
        assert_eq!(event.rule.key, "worker_node_enrolled");
        let details: Vec<String> = event
            .details
            .iter()
            .map(|(label, value)| format!("{label}: {value}"))
            .collect();
        assert_eq!(
            details,
            vec![
                format!("Node: {}", node.name),
                format!("Node ID: {}", node.id),
                format!("Role: {}", node.role),
                format!("Node address: {}", node.address),
            ]
        );
    }

    /// An audit writer that says when it was reached and stores the record
    /// only once released.
    #[derive(Default)]
    struct GatedAudit {
        reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
        stored: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for GatedAudit {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::audit::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.reached.notify_one();
            self.release.notified().await;
            self.stored.notify_one();
            Ok(())
        }
    }

    mod mesh_enroll_disconnect;

    /// The node is stored before its record is: a worker that disconnects in
    /// between does not leave a node that joined without one.
    #[tokio::test]
    async fn a_registration_is_audited_after_the_worker_disconnects() {
        let audit = Arc::new(GatedAudit::default());
        let (app, request) = registration_of(&sample_node(), audit.clone());
        let mut response = Box::pin(app.oneshot(request));
        tokio::select! {
            response = &mut response => panic!("answered before its record: {response:?}"),
            _ = audit.reached.notified() => {}
        }

        drop(response);
        audit.release.notify_one();

        tokio::time::timeout(std::time::Duration::from_secs(5), audit.stored.notified())
            .await
            .expect("the record is stored although the worker left");
    }

    #[tokio::test]
    async fn test_register_node_rejects_missing_csr_when_mtls_is_required() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let mut settings = settings_with_join_token();
        settings.multi_node.require_mtls = true;
        let app = make_app_with_settings(db, settings);
        let body = serde_json::json!({
            "name": "worker-1",
            "token": "test-token",
            "join_token": "test-join-token",
            "address": "http://10.100.0.2:3100",
            "private_address": "10.100.0.2"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/register")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let problem: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(problem["title"], "Node Certificate Required");
    }

    #[tokio::test]
    async fn test_register_node_blocked_without_join_token_configured() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        // Default settings — no join token configured
        let app = make_app(db);

        let body = serde_json::json!({
            "name": "worker-1",
            "token": "test-token",
            "address": "https://10.100.0.2:3100",
            "private_address": "10.100.0.2"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/register")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_register_node_empty_name_returns_400() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let app = make_app_with_settings(db, settings_with_join_token());

        let body = serde_json::json!({
            "name": "",
            "token": "test-token",
            "join_token": "test-join-token",
            "address": "https://10.100.0.2:3100",
            "private_address": "10.100.0.2"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/register")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    // ── The edge route table ────────────────────────────────────────────

    const EDGE_TOKEN: &str = "edge-node-token";

    fn node_holding_edge_token(status: &str) -> nodes::Model {
        nodes::Model {
            token_hash: sha256_hex(EDGE_TOKEN),
            status: status.to_string(),
            ..sample_node()
        }
    }

    async fn get_edge_routes(
        db: sea_orm::DatabaseConnection,
        token: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder().uri("/internal/edge/routes");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = make_app(db)
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn edge_routes_without_a_token_is_401() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let (status, _) = get_edge_routes(db, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn edge_routes_with_an_unknown_token_is_401() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<nodes::Model>::new()])
            .into_connection();
        let (status, body) = get_edge_routes(db, Some(EDGE_TOKEN)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["title"], "Invalid Token");
        assert_eq!(body["detail"], "No node found with this token");
    }

    /// The final decision is the constant-time compare, not the query.
    #[tokio::test]
    async fn edge_routes_refuses_a_row_whose_hash_does_not_match() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![sample_node()]])
            .into_connection();
        let (status, body) = get_edge_routes(db, Some(EDGE_TOKEN)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["detail"], "No node found with this token");
    }

    /// A draining or drained node's token still matches but must stop pulling
    /// routes (WS-3.4). The mock scripts no route queries: reaching them fails.
    #[tokio::test]
    async fn edge_routes_refuses_a_node_that_is_not_active() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![node_holding_edge_token("draining")]])
            .into_connection();
        let (status, body) = get_edge_routes(db, Some(EDGE_TOKEN)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["detail"], "Node is not active");
    }

    #[tokio::test]
    async fn edge_routes_reports_a_failed_token_lookup_without_the_database_message() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("secret-host down".to_string())])
            .into_connection();
        let (status, body) = get_edge_routes(db, Some(EDGE_TOKEN)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["title"], "Database Error");
        assert_eq!(body["detail"], "Failed to verify edge token");
    }

    #[tokio::test]
    async fn edge_routes_names_the_table_it_could_not_read() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![node_holding_edge_token("active")]])
            .append_query_errors([sea_orm::DbErr::Custom("secret-host down".to_string())])
            .into_connection();
        let (status, body) = get_edge_routes(db, Some(EDGE_TOKEN)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["title"], "Database Error");
        assert_eq!(body["detail"], "Failed to query environment domains");
    }

    #[tokio::test]
    async fn edge_routes_serves_the_table_to_an_active_node() {
        use temps_entities::{
            custom_routes, environment_domains, environments, project_custom_domains, settings,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![node_holding_edge_token("active")]])
            .append_query_results([Vec::<(
                environment_domains::Model,
                Option<environments::Model>,
            )>::new()])
            .append_query_results([Vec::<settings::Model>::new()])
            .append_query_results([Vec::<environments::Model>::new()])
            .append_query_results([Vec::<custom_routes::Model>::new()])
            .append_query_results([Vec::<project_custom_domains::Model>::new()])
            .into_connection();
        let (status, body) = get_edge_routes(db, Some(EDGE_TOKEN)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["routes"], serde_json::json!([]));
        assert!(body["version"].is_u64());
        assert!(
            body.get("certificates").is_none(),
            "a worker receives no certificates: {body}"
        );
    }

    #[test]
    fn edge_node_query_failures_keep_their_detail() {
        let problem = edge_nodes_problem(NodeError::Database(sea_orm::DbErr::Custom(
            "connection lost".to_string(),
        )));
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let body = serde_json::to_value(&problem.body).unwrap();
        assert_eq!(body["title"], "Database Error");
        assert_eq!(
            body["detail"],
            "Failed to query edge nodes: Custom Error: connection lost"
        );
    }

    #[test]
    fn a_container_record_keeps_every_field_in_the_response() {
        let response = NodeContainerResponse::from(NodeContainerRecord {
            container_id: "cid".to_string(),
            container_name: "cname".to_string(),
            image_name: "image".to_string(),
            status: "running".to_string(),
            created_at: "2026-01-01T00:00:00+00:00".to_string(),
            deployment_id: 8,
            project_id: 3,
            project_name: "project".to_string(),
            environment_id: 4,
            environment_name: "production".to_string(),
        });
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            serde_json::json!({
                "container_id": "cid",
                "container_name": "cname",
                "image_name": "image",
                "status": "running",
                "created_at": "2026-01-01T00:00:00+00:00",
                "deployment_id": 8,
                "project_id": 3,
                "project_name": "project",
                "environment_id": 4,
                "environment_name": "production"
            })
        );
    }

    #[tokio::test]
    async fn test_heartbeat_missing_auth_returns_401() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let app = make_app(db);

        let body = serde_json::json!({ "capacity": {} });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/1/heartbeat")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_heartbeat_wrong_token_returns_401() {
        let node = sample_node();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // get_by_id returns the node
            .append_query_results(vec![vec![node]])
            .into_connection();

        let app = make_app(db);

        let body = serde_json::json!({ "capacity": {} });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/1/heartbeat")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer wrong-token")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn test_node_error_to_problem_not_found() {
        let problem: Problem = NodeError::NotFound {
            name: "worker-x".to_string(),
        }
        .into();
        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
    }

    #[test]
    fn test_node_error_to_problem_not_found_by_id() {
        let problem: Problem = NodeError::NotFoundById { node_id: 42 }.into();
        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
    }

    #[test]
    fn test_node_error_to_problem_already_exists() {
        let problem: Problem = NodeError::AlreadyExists {
            name: "worker-1".to_string(),
        }
        .into();
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
    }

    #[test]
    fn test_node_error_to_problem_validation() {
        let problem: Problem = NodeError::Validation {
            message: "bad input".to_string(),
        }
        .into();
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn invalid_public_ingress_heartbeat_maps_to_bad_request() {
        let error = crate::services::node_service::PublicIngressHeartbeatUpdate::validated(
            true,
            None,
            -1,
            0,
            0,
            Vec::new(),
        )
        .expect_err("negative ingress count must be rejected");
        let problem: Problem = error.into();
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_register_node_with_valid_join_token_succeeds() {
        let node = sample_node();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // Control-plane identity guard: the mesh is off, the addresses
            // are outside its pool, and no member or pairing holds them
            .append_query_results(vec![vec![
                crate::handlers::wireguard_mesh::admin_test_support::network_config(false, false),
            ]])
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .append_query_results(vec![Vec::<temps_entities::node_pairings::Model>::new()])
            .append_query_results(vec![Vec::<nodes::Model>::new()]) // duplicate name
            .append_query_results(vec![Vec::<nodes::Model>::new()]) // identity guard
            .append_query_results(vec![vec![node.clone()]])
            .into_connection();

        let mut settings = temps_config::AppSettings::default();
        settings.multi_node.join_token_hash = Some(sha256_hex("valid-join-token"));
        settings.multi_node.require_mtls = false;

        let app = make_app_with_settings(db, settings);
        let body = serde_json::json!({
            "name": "worker-1",
            "token": "test-token",
            "join_token": "valid-join-token",
            "address": "https://10.100.0.2:3100",
            "private_address": "10.100.0.2"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/register")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn test_register_node_with_invalid_join_token_returns_403() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();

        let mut settings = temps_config::AppSettings::default();
        settings.multi_node.join_token_hash = Some(sha256_hex("correct-token"));

        let app = make_app_with_settings(db, settings);
        let body = serde_json::json!({
            "name": "worker-1",
            "token": "test-token",
            "join_token": "wrong-token",
            "address": "https://10.100.0.2:3100",
            "private_address": "10.100.0.2"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/register")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_register_node_missing_join_token_when_required_returns_403() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();

        let mut settings = temps_config::AppSettings::default();
        settings.multi_node.join_token_hash = Some(sha256_hex("some-token"));

        let app = make_app_with_settings(db, settings);
        let body = serde_json::json!({
            "name": "worker-1",
            "token": "test-token",
            "address": "https://10.100.0.2:3100",
            "private_address": "10.100.0.2"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/register")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    // Note: admin_list_nodes and admin_get_node use RequireAuth (session auth)
    // and are tested through the plugin system's auth middleware integration.
    // The agent-facing routes (register, heartbeat) are tested above with bearer tokens.

    // ── Heartbeat with container reconciliation ──────────────────

    #[tokio::test]
    async fn test_heartbeat_with_container_inventory_triggers_reconciliation() {
        // Setup: node is "offline", has 2 containers in DB, agent reports only 1
        let mut node = sample_node();
        node.status = "offline".to_string();
        node.token_hash = sha256_hex("test-token");

        let mut reactivated_node = node.clone();
        reactivated_node.status = "active".to_string();

        // Container tracked in DB: container-1 and container-2
        let c1 = deployment_containers::Model {
            id: 1,
            deployment_id: 10,
            container_id: "abc123def".to_string(),
            container_name: "app-1".to_string(),
            container_port: Some(8080),
            health_state: "unknown".to_string(),
            health_checked_at: None,
            health_detail: None,
            host_port: Some(30001),
            image_name: Some("myapp:latest".to_string()),
            status: Some("running".to_string()),
            service_name: None,
            created_at: chrono::Utc::now(),
            deployed_at: chrono::Utc::now(),
            ready_at: Some(chrono::Utc::now()),
            deleted_at: None,
            node_id: Some(1),
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: None,
            cpu_limit_cores: None,
            port_bindings: None,
        };
        let c2 = deployment_containers::Model {
            id: 2,
            deployment_id: 11,
            container_id: "ghost456def".to_string(),
            container_name: "app-2".to_string(),
            container_port: Some(8080),
            health_state: "unknown".to_string(),
            health_checked_at: None,
            health_detail: None,
            host_port: Some(30002),
            image_name: Some("myapp:latest".to_string()),
            status: Some("running".to_string()),
            service_name: None,
            created_at: chrono::Utc::now(),
            deployed_at: chrono::Utc::now(),
            ready_at: Some(chrono::Utc::now()),
            deleted_at: None,
            node_id: Some(1),
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: None,
            cpu_limit_cores: None,
            port_bindings: None,
        };
        let mut c2_updated = c2.clone();
        c2_updated.status = Some("removed".to_string());
        c2_updated.deleted_at = Some(chrono::Utc::now());

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // heartbeat: find_by_id (get node to verify token)
            .append_query_results(vec![vec![node.clone()]])
            // heartbeat: find_by_id again (inside heartbeat() method)
            .append_query_results(vec![vec![node.clone()]])
            // heartbeat: update (reactivate offline -> active)
            .append_query_results(vec![vec![reactivated_node]])
            // reconcile: list_containers_for_node
            .append_query_results(vec![vec![c1.clone(), c2.clone()]])
            // reconcile: update ghost container (c2) -> deleted
            .append_query_results(vec![vec![c2_updated]])
            .into_connection();

        let app = make_app(db);

        // Agent reports only container abc123def (ghost456def is missing)
        let body = serde_json::json!({
            "capacity": { "cpu_percent": 25.0 },
            "containers": [
                { "container_id": "abc123def", "container_name": "app-1" }
            ]
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/1/heartbeat")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-token")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_heartbeat_without_containers_skips_reconciliation() {
        // Normal heartbeat without container inventory — no reconciliation
        let mut node = sample_node();
        node.token_hash = sha256_hex("test-token");

        let updated_node = node.clone();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // heartbeat: find_by_id (verify token)
            .append_query_results(vec![vec![node.clone()]])
            // heartbeat: find_by_id (inside heartbeat())
            .append_query_results(vec![vec![node]])
            // heartbeat: update
            .append_query_results(vec![vec![updated_node]])
            .into_connection();

        let app = make_app(db);
        let body = serde_json::json!({
            "capacity": { "cpu_percent": 50.0 }
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/1/heartbeat")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-token")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    /// The audit operations one heartbeat from a node carrying `stored` labels
    /// and reporting `reported` (`None`: reports no labels) leaves behind.
    async fn heartbeat_label_audits(
        stored: serde_json::Value,
        reported: Option<serde_json::Value>,
    ) -> Vec<String> {
        let mut node = sample_node();
        node.token_hash = sha256_hex("test-token");
        node.labels = stored;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // The token check, the heartbeat's read, its locked read when labels
            // are reported, and its write.
            .append_query_results((0..4).map(|_| vec![node.clone()]))
            .into_connection();
        let audit = Arc::new(RecordingAuditLogger::default());
        let app = make_app_with_audit(
            Arc::new(db),
            config_service_with(AppSettings::default()),
            Arc::new(
                temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
            ),
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            audit.clone(),
        );
        let mut body = serde_json::json!({ "capacity": {} });
        if let Some(reported) = reported {
            body["labels"] = reported;
        }
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/1/heartbeat")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-token")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let operations = audit.operations.lock().unwrap().clone();
        operations
    }

    #[tokio::test]
    async fn a_heartbeat_that_asks_for_other_labels_is_audited() {
        assert_eq!(
            heartbeat_label_audits(
                serde_json::json!({ "region": "eu" }),
                Some(serde_json::json!({ "region": "eu", "temps.sh/role": "builder" })),
            )
            .await,
            ["NODE_LABELS_REQUESTED"]
        );
    }

    /// Every heartbeat carries the labels, so only a change may be recorded.
    #[tokio::test]
    async fn a_heartbeat_with_the_same_or_no_labels_is_not_audited() {
        let stored = serde_json::json!({ "region": "eu" });
        for reported in [Some(stored.clone()), None] {
            assert!(heartbeat_label_audits(stored.clone(), reported)
                .await
                .is_empty());
        }
    }

    fn running_report(instance_id: i64) -> temps_workload::stream::InstanceReport {
        temps_workload::stream::InstanceReport {
            instance_id,
            phase: "running".to_string(),
            exit_code: None,
            started_at: None,
            finished_at: None,
            conditions: Vec::new(),
            published_ports: Vec::new(),
        }
    }

    struct AcceptingAudit;

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for AcceptingAudit {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    /// A node state service whose plane runs over `db`.
    fn node_state_over(db: sea_orm::DatabaseConnection) -> crate::services::NodeStateService {
        let service = crate::services::NodeStateService::new();
        service.set_plane(Arc::new(temps_workload_plane::WorkloadPlane::new(
            Arc::new(db),
            temps_workload_plane::NodeDriver(None),
            Arc::new(temps_workload_plane::NoEnvSource),
            Arc::new(AcceptingAudit),
            temps_workload_plane::PlaneConfig::new("heartbeat-ack-test"),
        )));
        service
    }

    #[tokio::test]
    async fn instance_reports_are_acknowledged_only_when_recorded() {
        let reports = [running_report(4)];

        // Nothing to acknowledge.
        assert!(!ingest_instance_reports(None, 1, None).await);
        assert!(!ingest_instance_reports(None, 1, Some(&[])).await);
        // No node state stream in this process: not recorded.
        assert!(!ingest_instance_reports(None, 1, Some(&reports)).await);
        // A stream without a running plane: not recorded.
        let without_plane = crate::services::NodeStateService::new();
        assert!(!ingest_instance_reports(Some(&without_plane), 1, Some(&reports)).await);

        // The plane fails to read the reported instances: not recorded.
        let failing = node_state_over(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors(vec![sea_orm::DbErr::Custom("connection reset".into())])
                .into_connection(),
        );
        assert!(!ingest_instance_reports(Some(&failing), 1, Some(&reports)).await);

        // The plane reads them (none changed): recorded.
        let recording = node_state_over(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<temps_entities::workload_instances::Model>::new()])
                .into_connection(),
        );
        assert!(ingest_instance_reports(Some(&recording), 1, Some(&reports)).await);
    }

    #[tokio::test]
    async fn test_heartbeat_reports_unrecorded_instances_as_not_accepted() {
        // This app has no node state stream, so the reports cannot be
        // recorded: the heartbeat succeeds, the reports are not acknowledged.
        let mut node = sample_node();
        node.token_hash = sha256_hex("test-token");
        let updated_node = node.clone();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node.clone()]])
            .append_query_results(vec![vec![node]])
            .append_query_results(vec![vec![updated_node]])
            .into_connection();

        let app = make_app(db);
        let body = serde_json::json!({
            "capacity": { "cpu_percent": 50.0 },
            "instances": [{ "instance_id": 4, "phase": "running", "conditions": [] }]
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/1/heartbeat")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-token")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let ack: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(ack["status"], "ok");
        assert_eq!(ack["instances_accepted"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn test_heartbeat_with_empty_inventory_marks_all_stale() {
        // Agent reports zero containers — all DB containers should be marked deleted
        let mut node = sample_node();
        node.token_hash = sha256_hex("test-token");

        let updated_node = node.clone();

        let c1 = deployment_containers::Model {
            id: 1,
            deployment_id: 10,
            container_id: "orphan-1".to_string(),
            container_name: "app-1".to_string(),
            container_port: Some(8080),
            health_state: "unknown".to_string(),
            health_checked_at: None,
            health_detail: None,
            host_port: Some(30001),
            image_name: Some("myapp:latest".to_string()),
            status: Some("running".to_string()),
            service_name: None,
            created_at: chrono::Utc::now(),
            deployed_at: chrono::Utc::now(),
            ready_at: Some(chrono::Utc::now()),
            deleted_at: None,
            node_id: Some(1),
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: None,
            cpu_limit_cores: None,
            port_bindings: None,
        };
        let mut c1_updated = c1.clone();
        c1_updated.status = Some("removed".to_string());
        c1_updated.deleted_at = Some(chrono::Utc::now());

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // heartbeat: find_by_id (verify token)
            .append_query_results(vec![vec![node.clone()]])
            // heartbeat: find_by_id (inside heartbeat())
            .append_query_results(vec![vec![node]])
            // heartbeat: update
            .append_query_results(vec![vec![updated_node]])
            // reconcile: list_containers_for_node
            .append_query_results(vec![vec![c1]])
            // reconcile: update orphan-1 -> deleted
            .append_query_results(vec![vec![c1_updated]])
            .into_connection();

        let app = make_app(db);
        let body = serde_json::json!({
            "capacity": { "cpu_percent": 10.0 },
            "containers": []
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/1/heartbeat")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-token")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    // ── Security fix tests ────────────────────────────────────

    #[test]
    fn test_constant_time_eq_with_sha256_hashes() {
        let hash1 = sha256_hex("test-token");
        let hash2 = sha256_hex("test-token");
        let hash3 = sha256_hex("wrong-token");
        assert!(constant_time_eq(hash1.as_bytes(), hash2.as_bytes()));
        assert!(!constant_time_eq(hash1.as_bytes(), hash3.as_bytes()));
    }

    #[test]
    fn test_is_safe_api_address_valid() {
        assert!(is_safe_api_address("10.0.0.5:3200"));
        assert!(is_safe_api_address("192.168.1.100:8080"));
        assert!(is_safe_api_address("edge-node.example.com:3200"));
    }

    #[test]
    fn test_is_safe_api_address_blocks_metadata() {
        // AWS/GCP/Azure metadata endpoint
        assert!(!is_safe_api_address("169.254.169.254:80"));
        // Link-local range
        assert!(!is_safe_api_address("169.254.1.1:80"));
    }

    #[test]
    fn test_is_safe_api_address_blocks_loopback() {
        assert!(!is_safe_api_address("127.0.0.1:3200"));
        assert!(!is_safe_api_address("127.0.0.2:8080"));
    }

    #[test]
    fn test_is_safe_api_address_blocks_injection() {
        // Path injection attempt
        assert!(!is_safe_api_address("evil.com/admin#:3200"));
        // @ injection
        assert!(!is_safe_api_address("user@internal:3200"));
    }

    #[test]
    fn test_is_safe_api_address_rejects_missing_port() {
        assert!(!is_safe_api_address("10.0.0.5"));
        assert!(!is_safe_api_address("example.com"));
    }

    #[test]
    fn test_is_safe_api_address_rejects_invalid_port() {
        assert!(!is_safe_api_address("10.0.0.5:notaport"));
    }

    #[test]
    fn test_is_safe_api_address_blocks_unspecified() {
        assert!(!is_safe_api_address("0.0.0.0:3200"));
    }

    // ── validate_node_private_address ─────────────────────────────────────

    #[test]
    fn test_validate_node_private_address_rejects_loopback() {
        let err = validate_node_private_address("127.0.0.1").unwrap_err();
        assert!(
            matches!(err, NodeAddressError::ReservedRange { .. }),
            "127.0.0.1 must be rejected as loopback"
        );
    }

    #[test]
    fn test_validate_node_private_address_rejects_link_local_metadata() {
        // AWS/GCP/Azure metadata endpoint and the broader link-local range
        let err = validate_node_private_address("169.254.169.254").unwrap_err();
        assert!(
            matches!(err, NodeAddressError::ReservedRange { .. }),
            "169.254.169.254 must be rejected as link-local"
        );
    }

    #[test]
    fn test_validate_node_private_address_rejects_unspecified() {
        let err = validate_node_private_address("0.0.0.0").unwrap_err();
        assert!(
            matches!(err, NodeAddressError::ReservedRange { .. }),
            "0.0.0.0 must be rejected as unspecified"
        );
    }

    #[test]
    fn test_validate_node_private_address_rejects_multicast() {
        let err = validate_node_private_address("224.0.0.1").unwrap_err();
        assert!(
            matches!(err, NodeAddressError::ReservedRange { .. }),
            "224.0.0.1 must be rejected as multicast"
        );
    }

    #[test]
    fn test_validate_node_private_address_accepts_rfc1918_with_port() {
        // RFC-1918 private space with port suffix — typical worker registration
        assert!(
            validate_node_private_address("10.0.5.20:8443").is_ok(),
            "10.0.5.20:8443 must be accepted (RFC-1918 with port)"
        );
    }

    #[test]
    fn test_validate_node_private_address_strips_port_from_returned_ip() {
        // Regression guard: a caller that binds Docker container ports to
        // this address (temps-node-agent) needs the bare host, since Docker's
        // PortBinding.host_ip is not a valid IP with a port suffix attached
        // -- every container creation would fail if the raw "host:port"
        // input were forwarded unchanged instead of the parsed IpAddr.
        let ip = validate_node_private_address("10.0.5.20:8443").expect("accepted with port");
        assert_eq!(ip.to_string(), "10.0.5.20");

        let ip = validate_node_private_address("[fc00::1]:8443").expect("accepted with port");
        assert_eq!(ip.to_string(), "fc00::1");
    }

    #[test]
    fn test_validate_node_private_address_accepts_rfc1918_bare() {
        assert!(
            validate_node_private_address("192.168.1.50").is_ok(),
            "192.168.1.50 must be accepted (RFC-1918)"
        );
    }

    #[test]
    fn test_validate_node_private_address_accepts_public_ip() {
        // Operators may run nodes across the public internet with a WireGuard underlay
        assert!(
            validate_node_private_address("8.8.8.8").is_ok(),
            "8.8.8.8 must be accepted (public IP, valid WireGuard underlay use case)"
        );
    }

    #[test]
    fn test_node_address_host_extracts_certificate_sans() {
        assert_eq!(node_address_host("https://10.0.5.20:3100"), "10.0.5.20");
        assert_eq!(node_address_host("[fc00::20]:3100"), "fc00::20");
        assert_eq!(node_address_host("10.0.5.20"), "10.0.5.20");
    }

    #[test]
    fn test_mtls_agent_address_always_uses_https() {
        assert_eq!(
            mtls_agent_address("http://10.0.5.20:3100"),
            "https://10.0.5.20:3100"
        );
        assert_eq!(
            mtls_agent_address("https://10.0.5.20:3100"),
            "https://10.0.5.20:3100"
        );
        assert_eq!(
            mtls_agent_address("10.0.5.20:3100"),
            "https://10.0.5.20:3100"
        );
    }

    #[test]
    fn test_modern_csr_enrollment_uses_mtls_during_legacy_migration_window() {
        assert!(node_registration_uses_mtls(false, true));
        assert!(node_registration_uses_mtls(true, true));
        assert!(node_registration_uses_mtls(true, false));
        assert!(!node_registration_uses_mtls(false, false));
    }

    #[test]
    fn test_validate_node_private_address_rejects_non_ip() {
        let err = validate_node_private_address("not-an-ip").unwrap_err();
        assert!(
            matches!(err, NodeAddressError::Unparsable { .. }),
            "non-IP string must be rejected as unparsable"
        );
    }

    #[test]
    fn test_validate_node_private_address_rejects_ipv6_loopback() {
        let err = validate_node_private_address("::1").unwrap_err();
        assert!(
            matches!(err, NodeAddressError::ReservedRange { .. }),
            "::1 must be rejected as IPv6 loopback"
        );
    }

    #[test]
    fn test_validate_node_private_address_rejects_ipv6_link_local() {
        let err = validate_node_private_address("fe80::1").unwrap_err();
        assert!(
            matches!(err, NodeAddressError::ReservedRange { .. }),
            "fe80::1 must be rejected as IPv6 link-local"
        );
    }

    #[test]
    fn test_validate_node_private_address_accepts_unique_local_ipv6() {
        // fc00::/7 — unique-local IPv6, valid for private networks
        assert!(
            validate_node_private_address("fc00::1").is_ok(),
            "fc00::1 must be accepted (unique-local IPv6)"
        );
    }

    #[test]
    fn test_validate_node_private_address_never_truncates_bare_ipv6_with_ambiguous_prefix() {
        // Regression guard: "2001:db8::1:2"'s prefix before the last colon
        // ("2001:db8::1") is itself a valid, DIFFERENT IPv6 address, so a
        // naive "does the prefix parse as an IP" port-stripping heuristic
        // would wrongly truncate this bare address down to that prefix,
        // silently changing which host gets used. Any multi-colon
        // unbracketed address must be preserved whole.
        let ip = validate_node_private_address("2001:db8::1:2").expect("valid bare IPv6 address");
        assert_eq!(ip.to_string(), "2001:db8::1:2");

        let ip = validate_node_private_address("fc00::1:2").expect("valid bare IPv6 address");
        assert_eq!(ip.to_string(), "fc00::1:2");
    }

    #[test]
    fn test_validate_node_private_address_rejects_ipv6_unspecified() {
        let err = validate_node_private_address("::").unwrap_err();
        assert!(
            matches!(err, NodeAddressError::ReservedRange { .. }),
            ":: must be rejected as IPv6 unspecified"
        );
    }

    // Integration: registration handler rejects reserved private_address with HTTP 400
    #[tokio::test]
    async fn test_register_node_rejects_loopback_private_address() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let app = make_app_with_settings(db, settings_with_join_token());

        let body = serde_json::json!({
            "name": "evil-worker",
            "token": "test-token",
            "join_token": "test-join-token",
            "address": "https://10.100.0.2:3100",
            "private_address": "127.0.0.1"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/register")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// The console warns about a worker that takes no deployments, unless
    /// it never hosts any or its operator is draining it.
    #[test]
    fn a_placement_block_is_reported_only_where_it_explains_something() {
        let full = nodes::Model {
            capacity: serde_json::json!({
                "disk_used_bytes": 40_000_000_000_u64, "disk_total_bytes": 40_000_000_000_u64,
            }),
            ..sample_node()
        };
        let block = NodePlacementBlockResponse::of(&full).expect("a full disk is reported");
        assert_eq!(block.code, "NodeDiskFull");
        assert!(
            block.message.starts_with("'worker-1' "),
            "{}",
            block.message
        );
        for status in ["draining", "drained"] {
            let drained = nodes::Model {
                status: status.to_string(),
                ..full.clone()
            };
            assert!(
                NodePlacementBlockResponse::of(&drained).is_none(),
                "{status}"
            );
        }
        let builder = nodes::Model {
            labels: serde_json::json!({ "temps.sh/role": "builder" }),
            ..full.clone()
        };
        assert!(NodePlacementBlockResponse::of(&builder).is_none());
        assert!(NodePlacementBlockResponse::of(&sample_node()).is_none());
    }

    /// Every deployment on it would fail, so the join is refused with the
    /// way out, before the join token is used.
    #[tokio::test]
    async fn test_register_node_rejects_a_public_address_while_the_mesh_is_off() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<temps_entities::nodes::Model>::new()])
            .append_query_results(vec![vec![
                crate::handlers::wireguard_mesh::admin_test_support::network_config(false, false),
            ]])
            .into_connection();
        let app = make_app_with_settings(db, settings_with_join_token());

        let response = post_register(app, &register_body("worker-9", "8.8.8.8")).await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["title"], "Worker Address Not Private");
        let detail = problem["detail"].as_str().unwrap();
        for expected in ["'worker-9'", "'8.8.8.8'", "mesh", "--private-address"] {
            assert!(detail.contains(expected), "{expected}: {detail}");
        }
    }

    /// The neighbours of the rule above: a mesh gives the worker a private
    /// address, and nodes that never host workloads need none.
    #[tokio::test]
    async fn test_a_public_address_is_accepted_where_deployments_do_not_need_it() {
        // `stored` is the role of a node already registered under the name.
        let check = |mesh_on: bool,
                     stored: Option<&'static str>,
                     role: Option<&'static str>,
                     labels: serde_json::Value| async move {
            let existing: Vec<temps_entities::nodes::Model> = stored
                .map(|role| temps_entities::nodes::Model {
                    name: "worker-9".to_string(),
                    role: role.to_string(),
                    ..sample_node()
                })
                .into_iter()
                .collect();
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![existing])
                .append_query_results(vec![vec![
                    crate::handlers::wireguard_mesh::admin_test_support::network_config(
                        mesh_on, mesh_on,
                    ),
                ]])
                .into_connection();
            refuse_unpublishable_address(
                &NodeService::new(Arc::new(db)),
                "worker-9",
                role,
                Some(&labels),
                "8.8.8.8",
            )
            .await
            .is_ok()
        };
        let none = || serde_json::json!({});
        assert!(check(true, None, None, none()).await, "mesh on");
        assert!(check(false, None, Some("edge"), none()).await, "edge role");
        for role in ["edge", "builder"] {
            let labels = serde_json::json!({ "temps.sh/role": role });
            assert!(check(false, None, None, labels).await, "{role} label");
        }
        // An edge node rejoining without `--role` keeps its stored role.
        assert!(
            check(false, Some("edge"), None, none()).await,
            "edge rejoin"
        );
        // A worker cannot become an edge node by rejoining with `--role edge`:
        // the rejoin keeps the stored role, so it would still host workloads.
        assert!(!check(false, Some("worker"), Some("edge"), none()).await);
        // A dedicated node does host workloads.
        let dedicated = serde_json::json!({ "temps.sh/role": "dedicated" });
        assert!(!check(false, None, None, dedicated).await);
        assert!(!check(false, None, Some("worker"), none()).await);
    }

    #[tokio::test]
    async fn test_register_node_rejects_metadata_private_address() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let app = make_app_with_settings(db, settings_with_join_token());

        let body = serde_json::json!({
            "name": "evil-worker",
            "token": "test-token",
            "join_token": "test-join-token",
            "address": "https://10.100.0.2:3100",
            "private_address": "169.254.169.254"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/nodes/register")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    // ── Mesh enrollment (ADR 055) ───────────────────────────────────────

    const WORKER_KEY: &str = "d29ya2VyLWtleS0zMi1ieXRlcy1sb25nLXBhZGRlZCE=";

    async fn post_mesh_enroll(app: Router, body: &serde_json::Value) -> axum::response::Response {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/nodes/mesh-enroll")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
    }

    fn mesh_enroll_body(name: &str, join_token: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "join_token": join_token,
            "wg_public_key": WORKER_KEY,
        })
    }

    /// A mesh enrollment of `edge-1` with an enrollment token bound to it,
    /// against a control plane whose mesh state is `network_config` (each
    /// query returns it). Returns the response and the SQL the
    /// enrollment-token service ran.
    async fn mesh_enroll_with_token(
        network_config: Option<temps_entities::network_config::Model>,
        body: serde_json::Value,
    ) -> (axum::response::Response, Vec<String>) {
        // Not a pairing's token.
        let mut db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<temps_entities::node_pairings::Model>::new()]);
        if let Some(config) = network_config {
            db = db
                .append_query_results(vec![vec![config.clone()]])
                .append_query_results(vec![vec![config]]);
        }
        let db = db.into_connection();
        let mut token = pairing_token(41, "edge-1");
        token.token_hash = sha256_hex("worker-join-token");
        let enrollment_db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![token]])
                .into_connection(),
        );
        let app = make_app_with_enrollment(
            Arc::new(db),
            config_service_with(settings_with_join_token()),
            Arc::new(
                temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
            ),
            enrollment_db.clone(),
        );
        let response = post_mesh_enroll(app, &body).await;
        let log = Arc::try_unwrap(enrollment_db)
            .map(|db| {
                db.into_transaction_log()
                    .into_iter()
                    .map(|transaction| format!("{transaction:?}"))
                    .collect()
            })
            .unwrap_or_default();
        (response, log)
    }

    async fn get_plane_identity(app: Router) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/internal/nodes/plane-identity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// ADR 060: without authentication, the control plane says who it is,
    /// its cluster CA fingerprint and mesh key, and what it does not have
    /// yet as `null`. It never creates the CA to answer.
    #[tokio::test]
    async fn plane_identity_names_the_cluster_ca_and_mesh_key() {
        let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
        let mut settings = settings_with_join_token();
        settings.multi_node.cluster_ca_cert_pem = Some(ca.cert_pem.clone());
        let config =
            crate::handlers::wireguard_mesh::admin_test_support::network_config(true, true);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![config]])
            .into_connection();
        let (status, body) = get_plane_identity(make_app_with_settings(db, settings)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["ca_fingerprint"],
            temps_core::node_pki::ca_fingerprint_sha256(&ca.cert_pem).unwrap()
        );
        assert_eq!(
            body["control_plane_wg_public_key"],
            "Y29udHJvbC1wbGFuZS1rZXktMzItYnl0ZXMtbG9uZyE="
        );

        let config =
            crate::handlers::wireguard_mesh::admin_test_support::network_config(false, false);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![config]])
            .into_connection();
        let (status, body) =
            get_plane_identity(make_app_with_settings(db, settings_with_join_token())).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["ca_fingerprint"].is_null(), "{body}");
        assert!(body["control_plane_wg_public_key"].is_null(), "{body}");
    }

    #[tokio::test]
    async fn mesh_enroll_refuses_a_missing_or_unknown_token_like_register() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let app = make_app_with_settings(db, settings_with_join_token());
        let mut body = mesh_enroll_body("edge-1", "unused");
        body.as_object_mut().unwrap().remove("join_token");
        let response = post_mesh_enroll(app, &body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            problem_of(response).await["title"],
            TITLE_JOIN_TOKEN_REQUIRED
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let app = make_app_with_settings(db, settings_with_join_token());
        let response = post_mesh_enroll(app, &mesh_enroll_body("edge-1", "not-a-token")).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            problem_of(response).await["title"],
            TITLE_UNKNOWN_ENROLLMENT_TOKEN
        );
    }

    /// The legacy shared token has no use count, so on mesh-enroll it could
    /// hold every pending pairing slot; only enrollment tokens are accepted.
    #[tokio::test]
    async fn mesh_enroll_refuses_the_legacy_shared_token() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<temps_entities::node_pairings::Model>::new()])
            .into_connection();
        let app = make_app_with_settings(db, settings_with_join_token());
        let response = post_mesh_enroll(app, &mesh_enroll_body("edge-1", "test-join-token")).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let problem = problem_of(response).await;
        assert_eq!(problem["title"], "Enrollment Token Required");
        assert!(problem["detail"]
            .as_str()
            .unwrap()
            .contains("Create join command"));
    }

    #[tokio::test]
    async fn mesh_enroll_refuses_an_invalid_name_or_key_before_any_work() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let app = make_app_with_settings(db, settings_with_join_token());
        let response =
            post_mesh_enroll(app, &mesh_enroll_body("bad name;", "test-join-token")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let problem = problem_of(response).await;
        assert_eq!(problem["title"], "Invalid Node Name");
        assert!(problem["detail"].as_str().unwrap().contains("--name"));

        let (response, log) = mesh_enroll_with_token(None, {
            let mut body = mesh_enroll_body("edge-1", "worker-join-token");
            body["wg_public_key"] = serde_json::json!("not-a-key");
            body
        })
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(problem_of(response).await["title"], "Invalid WireGuard Key");
        assert!(log.iter().all(|sql| !sql.contains("UPDATE")), "{log:?}");
    }

    #[tokio::test]
    async fn mesh_enroll_with_the_mesh_off_says_how_to_join_and_keeps_the_token() {
        let config =
            crate::handlers::wireguard_mesh::admin_test_support::network_config(false, false);
        let (response, log) = mesh_enroll_with_token(
            Some(config),
            mesh_enroll_body("edge-1", "worker-join-token"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let problem = problem_of(response).await;
        assert_eq!(problem["title"], "WireGuard Mesh Off");
        let detail = problem["detail"].as_str().unwrap();
        assert!(detail.contains("--private-address"), "{detail}");
        assert!(log.iter().all(|sql| !sql.contains("UPDATE")), "{log:?}");
    }

    #[tokio::test]
    async fn mesh_enroll_without_a_control_plane_endpoint_says_how_to_publish_one() {
        let mut config =
            crate::handlers::wireguard_mesh::admin_test_support::network_config(true, true);
        config.control_plane_wg_endpoint = None;
        let (response, log) = mesh_enroll_with_token(
            Some(config),
            mesh_enroll_body("edge-1", "worker-join-token"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let problem = problem_of(response).await;
        assert_eq!(problem["title"], "Control Plane Not Dialable");
        let detail = problem["detail"].as_str().unwrap();
        assert!(detail.contains("--wg-endpoint"), "{detail}");
        assert!(detail.contains("--pair"), "{detail}");
        assert!(log.iter().all(|sql| !sql.contains("UPDATE")), "{log:?}");

        // Before the control plane published its end at all.
        let config =
            crate::handlers::wireguard_mesh::admin_test_support::network_config(true, false);
        let (response, _) = mesh_enroll_with_token(
            Some(config),
            mesh_enroll_body("edge-1", "worker-join-token"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(problem_of(response).await["title"], "Mesh Not Ready");
    }

    #[tokio::test]
    async fn mesh_enroll_refuses_a_pairings_own_token() {
        // A pairing's token is only redeemed over the mesh node API from its
        // reserved address; it can never start another pairing.
        let token_id = 41;
        let now = chrono::Utc::now();
        let pairing = temps_entities::node_pairings::Model {
            id: 5,
            pairing_id: "pairing-id".into(),
            name: "edge-1".into(),
            node_endpoint: None,
            mesh_address: "10.201.0.7".into(),
            secret_encrypted: "secret".into(),
            enrollment_token_id: token_id,
            public_key: Some(WORKER_KEY.into()),
            status: "key_received".into(),
            last_error: None,
            last_rejection: None,
            last_attempt_at: None,
            key_received_at: Some(now),
            expires_at: now + chrono::Duration::minutes(30),
            node_id: None,
            created_by_user_id: None,
            dialing_until: None,
            created_at: now,
            updated_at: now,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![pairing]])
            .into_connection();
        let enrollment_db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![pairing_token(token_id, "edge-1")]])
                .into_connection(),
        );
        let app = make_app_with_enrollment(
            Arc::new(db),
            config_service_with(settings_with_join_token()),
            Arc::new(
                temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
            ),
            enrollment_db,
        );
        let response =
            post_mesh_enroll(app, &mesh_enroll_body("edge-1", "pairing-join-token")).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            problem_of(response).await["title"],
            "Pairing Token Outside The Mesh"
        );
    }

    /// The one place every control-plane deployer is built must give it the
    /// node's key. Missing that would refuse values everywhere; passing a key
    /// to an `http://` node would send them where the token can be read.
    #[tokio::test]
    async fn the_node_deployer_seals_to_the_nodes_key_or_refuses_the_values() {
        use temps_deployer::{ContainerDeployer, DeployRequest};
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let config_service =
            temps_config::ConfigService::new(test_server_config(), test_db.connection_arc());
        let encryption_service =
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap();
        let (_, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();

        // Nothing listens on port 9: reaching the connection attempt means the
        // values were sealed; a refusal comes before it.
        for (address, key, expected) in [
            (
                "https://127.0.0.1:9",
                Some(public.clone()),
                "Failed to reach agent",
            ),
            ("https://127.0.0.1:9", None, "no encryption key"),
            ("http://127.0.0.1:9", Some(public.clone()), "plain http://"),
        ] {
            let mut node = sample_node();
            node.address = address.to_string();
            node.edge_public_key = key;
            let deployer = crate::cluster_ca::build_node_deployer(
                &node,
                "node-token".to_string(),
                &config_service,
                &encryption_service,
            )
            .await
            .unwrap();
            let error = deployer
                .deploy_container(DeployRequest {
                    image_name: "registry.example/app:v1".to_string(),
                    container_name: "app-1".to_string(),
                    environment_vars: Default::default(),
                    secrets: std::collections::HashMap::from([(
                        "API_KEY".to_string(),
                        "a-secret".to_string(),
                    )]),
                    port_mappings: vec![],
                    network_name: None,
                    extra_networks: Vec::new(),
                    resource_limits: temps_deployer::ResourceLimits::default(),
                    restart_policy: temps_deployer::RestartPolicy::Never,
                    log_path: std::path::PathBuf::from("/tmp/app-1.log"),
                    command: None,
                    entrypoint: None,
                    log_config: None,
                    labels: Default::default(),
                    project_slug: None,
                    control_plane_grants_socket: false,
                    allowed_capabilities: Vec::new(),
                    read_only_root: None,
                    cluster_dns_hosts: Vec::new(),
                })
                .await
                .expect_err("nothing listens there, so the deploy cannot succeed")
                .to_string();
            assert!(error.contains(expected), "{address}: {error}");
        }
    }

    async fn migrated_test_db() -> Option<temps_test_utils::TestDatabase> {
        if std::env::var("TEMPS_TEST_DATABASE_URL").is_err() {
            let docker_up = match bollard::Docker::connect_with_local_defaults() {
                Ok(docker) => docker.ping().await.is_ok(),
                Err(_) => false,
            };
            if !docker_up {
                println!("Docker not available and TEMPS_TEST_DATABASE_URL unset, skipping");
                return None;
            }
        }
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(e) => panic!("test database setup failed: {e}"),
        }
    }

    /// ADR 055 end to end on a real database: a worker with a join token
    /// gets a pairing in `key_received` with no endpoint, the token loses
    /// one use, and the answer carries what the worker needs. Its key is
    /// then in use for any other enrollment, which keeps its token. The same
    /// machine enrolling again resumes it (ADR 056).
    #[tokio::test]
    async fn mesh_enroll_creates_an_outbound_pairing_and_refuses_its_key_twice() {
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        temps_network::mesh::enable(db.as_ref(), Some("10.201.0.0/24"), Some(51820), None)
            .await
            .unwrap();
        temps_network::mesh::publish_control_plane(
            db.as_ref(),
            "Y29udHJvbC1wbGFuZS1rZXktMzItYnl0ZXMtbG9uZyE=",
            Some("198.51.100.1:51820".parse().unwrap()),
            &temps_network::mesh::load_settings(db.as_ref())
                .await
                .unwrap()
                .unwrap(),
        )
        .await
        .unwrap();
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let config_service = Arc::new(temps_config::ConfigService::new(
            test_server_config(),
            db.clone(),
        ));
        let tokens = Arc::new(temps_config::EnrollmentTokenService::new(db.clone()));
        let mint = |name: &'static str| {
            let tokens = tokens.clone();
            async move {
                tokens
                    .mint(temps_config::MintParams {
                        max_uses: 1,
                        ttl_secs: 3600,
                        bound_node_name: Some(name.to_string()),
                        bound_labels: Some(serde_json::json!({ "zone": "a" })),
                        created_by_user_id: None,
                        ca_fingerprint: None,
                    })
                    .await
                    .unwrap()
            }
        };
        let (join_token, token) = mint("edge-1").await;
        let app = make_app_with_enrollment(
            db.clone(),
            config_service.clone(),
            encryption.clone(),
            db.clone(),
        );

        let mut body = mesh_enroll_body("edge-1", &join_token);
        body["labels"] = serde_json::json!({ "zone": "a" });
        let response = post_mesh_enroll(app.clone(), &body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .unwrap(),
            "no-store"
        );
        let answer: MeshEnrollResponse = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer.name, "edge-1");
        assert_eq!(
            answer.control_plane_public_key,
            "Y29udHJvbC1wbGFuZS1rZXktMzItYnl0ZXMtbG9uZyE="
        );
        assert_eq!(answer.control_plane_endpoint, "198.51.100.1:51820");
        assert_eq!(answer.control_plane_address, "10.201.0.1");
        assert_eq!(answer.node_address, "10.201.0.2");
        assert_eq!(
            (answer.prefix_len, answer.listen_port, answer.node_api_port),
            (24, 51820, 51820)
        );
        let settings = config_service.get_settings().await.unwrap();
        let ca = settings
            .multi_node
            .cluster_ca_cert_pem
            .expect("cluster CA created");
        assert_eq!(
            answer.ca_fingerprint,
            temps_core::node_pki::ca_fingerprint_sha256(&ca).unwrap()
        );
        assert_ne!(answer.join_token, join_token);
        assert!(chrono::DateTime::parse_from_rfc3339(&answer.expires_at).is_ok());

        assert_eq!(answer.rejoined_node_id, None);
        let pairing = temps_network::pairing::get(db.as_ref(), answer.pairing_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pairing.status, temps_network::pairing::STATUS_KEY_RECEIVED);
        assert_eq!(pairing.node_endpoint, None);
        assert_eq!(pairing.public_key.as_deref(), Some(WORKER_KEY));
        assert_eq!(pairing.mesh_address, "10.201.0.2");
        let token_row = |id: i32| {
            let db = db.clone();
            async move {
                temps_entities::node_enrollment_tokens::Entity::find_by_id(id)
                    .one(db.as_ref())
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        assert_eq!(token_row(token.id).await.used_count, 1);
        let pairing_token = token_row(pairing.enrollment_token_id).await;
        assert_eq!(pairing_token.bound_node_name.as_deref(), Some("edge-1"));
        assert_eq!(
            pairing_token.bound_labels,
            Some(serde_json::json!({ "zone": "a" }))
        );
        assert_eq!(pairing_token.max_uses, 1);
        assert_eq!(pairing_token.used_count, 0);
        assert_eq!(
            pairing_token.ca_fingerprint.as_deref(),
            Some(answer.ca_fingerprint.as_str())
        );

        // The token is spent.
        let response = post_mesh_enroll(app.clone(), &body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // ADR 056: the same machine (same key, same name) re-running
        // `temps join` with a fresh token resumes its pending enrollment:
        // same pairing and mesh address, a new pairing token, the old one
        // revoked.
        let (rejoin_token, rejoin) = mint("edge-1").await;
        let mut rejoin_body = mesh_enroll_body("edge-1", &rejoin_token);
        rejoin_body["labels"] = serde_json::json!({ "zone": "a" });
        let response = post_mesh_enroll(app.clone(), &rejoin_body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let resumed: MeshEnrollResponse = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(resumed.pairing_id, answer.pairing_id);
        assert_eq!(resumed.node_address, answer.node_address);
        assert_ne!(resumed.join_token, answer.join_token);
        assert_eq!(token_row(rejoin.id).await.used_count, 1);
        assert!(
            token_row(pairing.enrollment_token_id)
                .await
                .revoked_at
                .is_some(),
            "the superseded pairing token is revoked"
        );
        let resumed_pairing = temps_network::pairing::get(db.as_ref(), answer.pairing_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            resumed_pairing.enrollment_token_id,
            pairing.enrollment_token_id
        );
        assert_eq!(resumed_pairing.mesh_address, "10.201.0.2");

        // The same key under another name, with a fresh token: in use.
        let (join_token, token) = mint("edge-2").await;
        let mut body = mesh_enroll_body("edge-2", &join_token);
        body["labels"] = serde_json::json!({ "zone": "a" });
        let response = post_mesh_enroll(app, &body).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let problem = problem_of(response).await;
        assert_eq!(problem["title"], "WireGuard Key In Use");
        assert!(problem["detail"].as_str().unwrap().contains("cancel"));
        assert_eq!(
            token_row(token.id).await.used_count,
            0,
            "a refused enrollment gives the token its use back"
        );
    }
    /// ADR 060 on a real database: a worker that is node `edge-1` (its mesh
    /// key, its name, its current agent credential) joining again gets no
    /// pairing, keeps its mesh address and is told which node it updates.
    /// The same key and name without the credential, or with a wrong one, is
    /// refused; under another name the key is in use as before.
    #[tokio::test]
    async fn mesh_enroll_rejoins_a_proven_node_in_place_and_refuses_an_unproven_one() {
        use sea_orm::{ActiveModelTrait, IntoActiveModel, PaginatorTrait};

        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        temps_network::mesh::enable(db.as_ref(), Some("10.201.0.0/24"), Some(51820), None)
            .await
            .unwrap();
        temps_network::mesh::publish_control_plane(
            db.as_ref(),
            "Y29udHJvbC1wbGFuZS1rZXktMzItYnl0ZXMtbG9uZyE=",
            Some("198.51.100.1:51820".parse().unwrap()),
            &temps_network::mesh::load_settings(db.as_ref())
                .await
                .unwrap()
                .unwrap(),
        )
        .await
        .unwrap();
        let mut node = sample_node();
        node.name = "edge-1".to_string();
        node.token_hash = sha256_hex("edge-1-agent-credential");
        node.mesh_wg_public_key = Some(WORKER_KEY.to_string());
        node.mesh_wg_address = Some("10.201.0.9".to_string());
        node.private_address = "10.201.0.9".to_string();
        let mut node = node.into_active_model();
        node.id = sea_orm::ActiveValue::NotSet;
        let node = node.insert(db.as_ref()).await.unwrap();

        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let config_service = Arc::new(temps_config::ConfigService::new(
            test_server_config(),
            db.clone(),
        ));
        let tokens = Arc::new(temps_config::EnrollmentTokenService::new(db.clone()));
        let mint = |name: &'static str| {
            let tokens = tokens.clone();
            async move {
                tokens
                    .mint(temps_config::MintParams {
                        max_uses: 1,
                        ttl_secs: 3600,
                        bound_node_name: Some(name.to_string()),
                        bound_labels: None,
                        created_by_user_id: None,
                        ca_fingerprint: None,
                    })
                    .await
                    .unwrap()
            }
        };
        let used = |id: i32| {
            let db = db.clone();
            async move {
                temps_entities::node_enrollment_tokens::Entity::find_by_id(id)
                    .one(db.as_ref())
                    .await
                    .unwrap()
                    .unwrap()
                    .used_count
            }
        };
        let app = make_app_with_enrollment(
            db.clone(),
            config_service.clone(),
            encryption.clone(),
            db.clone(),
        );
        let proof = |agent_token: &str, name: &str, join_token: &str| {
            temps_core::node_pki::rejoin_proof(
                &temps_core::node_pki::agent_token_hash(agent_token),
                name,
                WORKER_KEY,
                join_token,
            )
            .unwrap()
        };

        // No credential: refused, nothing changed, the token keeps its use.
        let (join_token, token) = mint("edge-1").await;
        let response =
            post_mesh_enroll(app.clone(), &mesh_enroll_body("edge-1", &join_token)).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let problem = problem_of(response).await;
        assert_eq!(problem["title"], "WireGuard Key In Use");
        assert_eq!(problem["node_id"], node.id);
        assert_eq!(problem["proof_given"], false);
        assert!(problem["detail"].as_str().unwrap().contains("was not sent"));
        assert_eq!(used(token.id).await, 0);

        // A wrong credential: refused, and the guess costs the token's use.
        let mut body = mesh_enroll_body("edge-1", &join_token);
        body["rejoin_proof"] =
            serde_json::json!(proof("not-the-credential", "edge-1", &join_token));
        let response = post_mesh_enroll(app.clone(), &body).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let problem = problem_of(response).await;
        assert_eq!(problem["proof_given"], true);
        assert_eq!(used(token.id).await, 1);

        // A proof made for another join token (one replayed from elsewhere)
        // proves nothing either.
        let (join_token, _) = mint("edge-1").await;
        let mut body = mesh_enroll_body("edge-1", &join_token);
        body["rejoin_proof"] = serde_json::json!(proof(
            "edge-1-agent-credential",
            "edge-1",
            "another-join-token"
        ));
        let response = post_mesh_enroll(app.clone(), &body).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(problem_of(response).await["proof_given"], true);

        // The node's credential: the node is joined again in place.
        let (join_token, token) = mint("edge-1").await;
        let mut body = mesh_enroll_body("edge-1", &join_token);
        body["rejoin_proof"] =
            serde_json::json!(proof("edge-1-agent-credential", "edge-1", &join_token));
        let response = post_mesh_enroll(app.clone(), &body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let answer: MeshEnrollResponse = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer.rejoined_node_id, Some(node.id));
        assert_eq!(answer.pairing_id, None);
        assert_eq!(answer.name, "edge-1");
        assert_eq!(answer.node_address, "10.201.0.9");
        assert_ne!(answer.join_token, join_token);
        assert_eq!(used(token.id).await, 1);
        assert_eq!(
            temps_entities::node_pairings::Entity::find()
                .count(db.as_ref())
                .await
                .unwrap(),
            0,
            "a re-join reserves nothing"
        );
        let unchanged = nodes::Entity::find_by_id(node.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.token_hash, node.token_hash);
        assert_eq!(unchanged.mesh_wg_address, node.mesh_wg_address);

        // The same key under another name, even with the credential: in use.
        let (join_token, token) = mint("edge-2").await;
        let mut body = mesh_enroll_body("edge-2", &join_token);
        body["rejoin_proof"] =
            serde_json::json!(proof("edge-1-agent-credential", "edge-2", &join_token));
        let response = post_mesh_enroll(app, &body).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let problem = problem_of(response).await;
        assert_eq!(problem["title"], "WireGuard Key In Use");
        assert!(problem.get("node_id").is_none(), "{problem}");
        assert_eq!(used(token.id).await, 0);
    }
}

#[cfg(test)]
mod worker_disk_health_tests {
    use super::worker_disk_health_points;
    use temps_metrics::SourceKind;

    #[test]
    fn a_worker_report_is_stored_under_that_node() {
        let report = serde_json::json!({
            "raid_arrays": [{
                "name": "md0",
                "level": "raid1",
                "members": [2, 1],
                "failed_marked": 0
            }]
        });
        let points = worker_disk_health_points(7, report);

        let degraded = points
            .iter()
            .find(|p| p.name == "node.raid_degraded" && p.labels.is_empty())
            .expect("aggregate degraded point");
        assert_eq!(
            degraded.value, 1.0,
            "a raid1 with 1 of 2 members is degraded"
        );
        assert!(points.iter().all(|p| p.source_kind == SourceKind::Node
            && p.source_id == 7
            && p.node_id == Some(7)));
    }

    #[test]
    fn a_malformed_report_yields_no_points() {
        assert!(
            worker_disk_health_points(7, serde_json::json!({"raid_arrays": "nope"})).is_empty()
        );
        assert!(worker_disk_health_points(7, serde_json::json!({})).is_empty());
    }
}

#[cfg(test)]
mod removal_disconnect_tests;

#[cfg(test)]
mod undrain_audit_tests {
    use super::*;
    use crate::handlers::wireguard_mesh::admin_test_support::*;

    const URI: &str = "/internal/nodes/1/drain";

    fn draining() -> temps_entities::nodes::Model {
        let mut draining = node(1, "worker-1", "fixture-node-token");
        draining.status = "draining".to_string();
        draining
    }

    fn app(db: sea_orm::MockDatabase) -> (Router, Arc<RecordingAuditLogger>) {
        let Ok(mut state) = Arc::try_unwrap(node_admin_state(Arc::new(db.into_connection())))
        else {
            panic!("the test state has one owner");
        };
        let audit = Arc::new(RecordingAuditLogger::default());
        state.audit_service = audit.clone();
        (configure_admin_routes().with_state(Arc::new(state)), audit)
    }

    #[tokio::test]
    async fn ending_a_drain_records_the_node_and_its_status() {
        let active = node(1, "worker-1", "fixture-node-token");
        let db = mock_db().append_query_results([vec![draining()], vec![active.clone()]]);
        let (router, audit) = app(db);
        let (status, _, body) = send(router, "DELETE", URI, None, Some(admin())).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let [record] = audit.records().try_into().expect("one record");
        assert_eq!(record.operation, "NODE_UNDRAIN");
        assert_eq!(record.ip_address.as_deref(), Some(CLIENT_IP));
        let recorded: serde_json::Value = serde_json::from_str(&record.body).expect("json");
        assert_eq!(recorded["node_id"], 1);
        assert_eq!(recorded["node_name"], "worker-1");
        assert_eq!(recorded["status"], "active");
        assert!(recorded["context"]["user_id"].is_number(), "{recorded}");
        assert!(!record.body.contains(&active.token_hash), "{}", record.body);
    }

    /// A node that went offline while draining ends its drain offline.
    #[tokio::test]
    async fn ending_the_drain_of_an_unreachable_node_records_it_offline() {
        let mut offline = node(1, "worker-1", "fixture-node-token");
        offline.status = "offline".to_string();
        let db = mock_db().append_query_results([vec![draining()], vec![offline]]);
        let (router, audit) = app(db);
        let (status, _, body) = send(router, "DELETE", URI, None, Some(admin())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "offline");
        let [record] = audit.records().try_into().expect("one record");
        assert_eq!(record.operation, "NODE_UNDRAIN");
        let recorded: serde_json::Value = serde_json::from_str(&record.body).expect("json");
        assert_eq!(recorded["status"], "offline");
    }

    #[tokio::test]
    async fn a_node_that_is_not_draining_records_nothing() {
        let active = node(1, "worker-1", "fixture-node-token");
        let db = mock_db().append_query_results([vec![active.clone()], vec![], vec![active]]);
        let (router, audit) = app(db);
        let (status, _, body) = send(router, "DELETE", URI, None, Some(admin())).await;
        assert!(status.is_client_error(), "{status} {body}");
        assert!(audit.records().is_empty());
    }
}
