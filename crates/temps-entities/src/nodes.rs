// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "nodes")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    #[serde(skip_serializing)]
    pub token_hash: String,
    /// Encrypted plaintext token (AES-256-GCM via EncryptionService)
    /// Used by control plane to authenticate with the agent for remote deployments
    #[serde(skip_serializing)]
    pub token_encrypted: Option<String>,
    /// Agent API address, e.g. "https://203.0.113.50:3100"
    pub address: String,
    /// WireGuard IP or user-provided private address, e.g. "10.100.0.2"
    pub private_address: String,
    /// WireGuard endpoint for peer connections, e.g. "203.0.113.50:51820"
    pub public_endpoint: Option<String>,
    /// WireGuard public key (base64-encoded, 44 chars)
    pub wg_public_key: Option<String>,
    /// "worker" or "control"
    pub role: String,
    /// "pending", "active", "offline", "draining"
    pub status: String,
    /// Arbitrary key-value labels for scheduling, e.g. {"region": "us-east"}
    ///
    /// Set when the node joins and when an operator approves what the node
    /// asks for; a heartbeat never changes them (ADR-124).
    pub labels: serde_json::Value,
    /// Labels the node reports instead of `labels`, waiting for an operator to
    /// approve them. `None` when it reports the labels it has.
    #[serde(default)]
    pub reported_labels: Option<Json>,
    /// Resource capacity metrics from heartbeats
    pub capacity: serde_json::Value,
    pub last_heartbeat: Option<DBDateTime>,
    /// X25519 public key for edge nodes (base64-encoded, used for ECIES cert encryption)
    pub edge_public_key: Option<String>,
    /// Per-node CIDR for the multi-host overlay (e.g. "172.20.5.0/24"). Other
    /// nodes route this CIDR to us via the configured transport. Allocated by
    /// the control-plane `ComputeNetworkAllocator` when the node joins.
    /// Stored as text to mirror `private_address` / `public_endpoint`; parsed
    /// to `ipnet::Ipv4Net` at the application boundary.
    pub compute_cidr: Option<String>,
    /// Container platform this node runs, in OCI form (`linux/amd64`,
    /// `linux/arm64`). Reported by the agent from `docker info` on every
    /// heartbeat — it is the *daemon's* architecture, which is what decides
    /// whether an image can run here, not the agent binary's.
    ///
    /// `None` means "not reported yet": an agent older than the multi-arch
    /// support, or a node that hasn't heartbeated since the upgrade. The
    /// scheduler treats that as compatible-but-unknown rather than excluding
    /// the node, so a rolling upgrade doesn't drain the cluster.
    pub architecture: Option<String>,
    /// Address other nodes use to reach this one over the underlay. Cloud
    /// private IP for same-DC clusters, public IP for cross-DC. Parsed to
    /// `std::net::IpAddr` at the application boundary.
    pub underlay_address: Option<String>,
    /// Mesh WireGuard public key, reported by the running agent. Separate
    /// from `wg_public_key` (legacy `temps join` field that is part of the
    /// registration identity check) so re-registration leaves the mesh alone.
    pub mesh_wg_public_key: Option<String>,
    /// `ip:port` other nodes dial to reach this node's WireGuard socket.
    pub mesh_wg_endpoint: Option<String>,
    /// This node's mesh address; its `underlay_address` when the mesh is on.
    pub mesh_wg_address: Option<String>,
    /// Whether this node's per-node DNS resolver (ADR-024) is currently
    /// running, as of the last heartbeat that reported it. `None` means
    /// "never reported" — either an agent binary older than this feature,
    /// or a node that has never ticked its network-sync loop (a true
    /// single-host node with no `compute_cidr` allocation never touches
    /// cluster DNS at all). That's distinct from `Some(false)`, which means
    /// a heartbeat arrived and the resolver was confirmed not running
    /// (cluster DNS disabled, or the resolver failed to start).
    pub dns_resolver_running: Option<bool>,
    /// Whether the resolver's background tasks (sync loop, DNS server) were
    /// alive as of the last heartbeat. Only meaningful when
    /// `dns_resolver_running == Some(true)`; `None` has the same
    /// never-reported meaning as `dns_resolver_running`.
    pub dns_resolver_tasks_alive: Option<bool>,
    /// Timestamp of the resolver's last successful sync against the control
    /// plane's DNS change feed, as of the last heartbeat. `None` means
    /// either never reported, or reported-but-never-synced.
    pub dns_resolver_last_sync_at: Option<DBDateTime>,
    /// Consecutive sync-tick failures the resolver's sync loop has recorded,
    /// as of the last heartbeat. Resets to 0 on every successful sync tick,
    /// so a growing value means the node has lost contact with the control
    /// plane's DNS change feed and is serving an increasingly stale zone.
    pub dns_resolver_consecutive_failures: i32,
    /// The resolver's most recent error (a sync tick failure, or a startup
    /// failure if the resolver never came up at all), as of the last
    /// heartbeat. `None` when the resolver is healthy or has never reported.
    pub dns_resolver_last_error: Option<String>,
    /// Number of DNS records the resolver was serving as of the last
    /// heartbeat (from its last successful sync, or its on-disk snapshot if
    /// it hasn't synced yet). `None` means never reported.
    pub dns_resolver_record_count: Option<i32>,
    /// Deployment ids with a container on this node that was created without
    /// the node's cluster resolver, as of the last heartbeat: a JSON array of
    /// integers. Those containers cannot resolve `*.temps.local` until they
    /// are redeployed. `None` means never reported; read it through
    /// [`Model::deployments_without_resolver`].
    pub deployments_without_resolver: Option<Json>,
    /// When this node's workloads were failed over for the current outage.
    /// `None` means they have not been: the node is healthy, or it is offline
    /// but still inside the failover grace period (or a failover pass failed
    /// and is being retried). Stamped by the health loop once failover is
    /// durably queued and cleared by the next heartbeat, so failover completes
    /// once per outage and survives a control-plane restart.
    pub failover_at: Option<DBDateTime>,
    /// When an operator asked for this node to be drained; `None` when it isn't
    /// being drained. It outlives the status, so a draining node that goes offline
    /// goes back to `draining` on recovery instead of taking new work.
    #[serde(default)]
    pub drain_requested_at: Option<DBDateTime>,
    /// Database-backed builder concurrency, queue wait and execution deadlines.
    #[serde(default)]
    pub build_limits: Option<Json>,
    /// Operator-controlled opt-in for serving public HTTP/HTTPS on this worker.
    pub public_ingress_enabled: bool,
    /// Last runtime state reported by an ingress-capable agent. `None` means
    /// the worker has not reported support yet.
    pub public_ingress_running: Option<bool>,
    pub public_ingress_last_error: Option<String>,
    pub public_ingress_certificate_count: Option<i32>,
    pub public_ingress_route_count: Option<i32>,
    pub public_ingress_unsupported_route_count: Option<i32>,
    pub public_ingress_unsupported_reasons: Json,
    /// How long this node keeps serving public traffic from its last
    /// snapshot without reaching the control plane, in seconds (ADR-080 D7).
    /// `None` is the default, `temps_core::worker_ingress::INGRESS_LEASE_SECS`.
    #[serde(default)]
    pub public_ingress_lease_secs: Option<i32>,
    /// IPv4 ranges this node already uses outside Temps (ADR 056): unicast
    /// host routes on non-Temps devices and other Docker networks' subnets,
    /// as `[{"cidr": "...", "owner": "..."}]`. The allocator steers compute
    /// allocations around them. `None` means never reported (older agent).
    #[serde(default)]
    pub occupied_ranges: Option<Json>,
    /// Cross-node overlay state from the last heartbeat that reported it:
    /// `ready` or `unavailable`. `None` means never reported.
    pub overlay_status: Option<String>,
    /// Why the overlay is unavailable, as reported by the agent (truncated).
    pub overlay_last_error: Option<String>,
    /// The allocation this node last reported the overlay ready on. Equal to
    /// `compute_cidr` means the allocation is in use and locks the pool.
    pub overlay_ready_cidr: Option<String>,
    /// The last automatic re-allocation of `compute_cidr` and why.
    pub overlay_remediation: Option<String>,
    /// This node's overlay network name when it differs from the cluster's
    /// (`network_config.docker_network_name`), ADR 059. Set when the node
    /// joined on a host that already had a network of the cluster's name.
    pub overlay_network_name: Option<String>,
    /// The VXLAN network ID this node's agent reports it follows (ADR 062).
    /// `None`: never reported, an agent older than per-cluster network IDs.
    pub overlay_vxlan_vni: Option<i32>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::deployment_containers::Entity")]
    DeploymentContainers,
    #[sea_orm(has_many = "super::external_services::Entity")]
    ExternalServices,
}

impl Related<super::deployment_containers::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::DeploymentContainers.def()
    }
}

impl Related<super::external_services::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ExternalServices.def()
    }
}

/// Seconds since the last heartbeat after which a node is not placed on.
pub const PLACEMENT_HEARTBEAT_THRESHOLD_SECS: i64 = 90;

/// Whether one node label value satisfies one selector value: an array
/// selector matches any of its elements, a single value matches exactly
/// (see [`values_match`] for how non-string values compare).
pub fn label_value_matches(
    node_value: &serde_json::Value,
    required_value: &serde_json::Value,
) -> bool {
    match required_value.as_array() {
        Some(required_values) => required_values
            .iter()
            .any(|required| values_match(node_value, required)),
        None => values_match(node_value, required_value),
    }
}

/// Check if a node's labels match a label selector.
///
/// Matching rules:
/// - **Same key, array value** → OR: node label must match any value in the array
/// - **Same key, string value** → exact match
/// - **Different keys** → AND: node must satisfy all keys in the selector
///
/// Example selector: `{"region": ["us", "asia"], "gpu": "true"}`
/// Matches a node with `{"region": "us", "gpu": "true"}` (region=us OR region=asia, AND gpu=true)
pub fn node_matches_labels(node_labels: &serde_json::Value, selector: &serde_json::Value) -> bool {
    let selector_map = match selector.as_object() {
        Some(m) => m,
        None => return false, // Public scheduling entry points reject malformed selectors.
    };

    let node_map = match node_labels.as_object() {
        Some(m) => m,
        None => return selector_map.is_empty(), // No node labels → only matches empty selector
    };

    // Every key in the selector must be satisfied (AND across keys)
    for (key, required_value) in selector_map {
        let node_value = match node_map.get(key) {
            Some(v) => v,
            None => return false, // Node doesn't have this label key → no match
        };

        if !label_value_matches(node_value, required_value) {
            return false;
        }
    }

    true
}

/// Compare two JSON values for label matching.
/// Compares as strings when possible for flexibility (e.g., `"true"` matches `"true"`).
fn values_match(node_value: &serde_json::Value, required_value: &serde_json::Value) -> bool {
    match (node_value, required_value) {
        (serde_json::Value::String(a), serde_json::Value::String(b)) => a == b,
        // Allow comparing string node labels against non-string selectors via to_string
        _ => {
            node_value.to_string().trim_matches('"') == required_value.to_string().trim_matches('"')
        }
    }
}

fn data_address_of<'a>(private_address: &'a str, mesh_wg_address: Option<&'a str>) -> &'a str {
    match mesh_wg_address {
        Some(mesh) if !temps_core::node_address::is_private_node_address(private_address) => mesh,
        _ => private_address,
    }
}

/// [`Model::placement_block`] from the columns it reads, for a caller that
/// selects only those.
pub fn placement_block_of(
    private_address: &str,
    mesh_wg_address: Option<&str>,
    capacity: &serde_json::Value,
) -> Option<temps_core::node_placement::NodePlacementBlock> {
    temps_core::node_placement::address_block(data_address_of(private_address, mesh_wg_address))
        .or_else(|| temps_core::node_placement::disk_block(capacity))
}

impl Model {
    /// Where the control plane reaches this node's workloads (published
    /// container ports, managed services, proxy upstreams, health checks).
    ///
    /// A node that joined with a private address keeps using it, mesh or not:
    /// its workloads are already published there (port bindings are fixed at
    /// container creation), and that network was trusted with them before.
    /// A node that joined with a public address has no such network; its
    /// workloads live on its WireGuard mesh address, so they are never bound
    /// to a public interface and the traffic to them is encrypted.
    pub fn data_address(&self) -> &str {
        data_address_of(&self.private_address, self.mesh_wg_address.as_deref())
    }

    /// Where the control plane opens connections to this node's agent API, and
    /// the name the agent's certificate is verified for: its mesh address once
    /// the agent reports it listens there, otherwise the registered address;
    /// see `temps_core::node_address::node_agent_endpoint`.
    pub fn agent_endpoint(&self) -> temps_core::node_address::NodeAgentEndpoint {
        temps_core::node_address::node_agent_endpoint(
            &self.address,
            self.mesh_wg_address.as_deref(),
            self.capacity
                .get(temps_core::node_address::AGENT_MESH_LISTENER_KEY)
                .and_then(serde_json::Value::as_str),
        )
    }

    /// How values may be sent to this node's agent: sealed to its key, or
    /// refused when it has none or is only reachable over plain `http://`.
    pub fn request_sealing(&self) -> temps_core::sealed_request::NodeSealing {
        temps_core::sealed_request::NodeSealing::for_agent(
            &self.agent_endpoint().dial_url,
            self.edge_public_key.as_deref(),
        )
    }

    /// Why this node cannot take deployments although it is online: an
    /// almost full disk, or an address app ports are never published on.
    /// `None` when it can. Roles (build-only, edge, dedicated) and the node's
    /// status are the caller's to check.
    pub fn placement_block(&self) -> Option<temps_core::node_placement::NodePlacementBlock> {
        placement_block_of(
            &self.private_address,
            self.mesh_wg_address.as_deref(),
            &self.capacity,
        )
    }

    /// A Mac worker (ADR 090): it reports so in its heartbeat. It goes
    /// offline while the Mac sleeps and reconnects on its own.
    pub fn is_mac_worker(&self) -> bool {
        temps_core::node_address::capacity_is_mac_worker(&self.capacity)
    }

    /// Deployment ids this node last reported running without its cluster
    /// resolver; empty when it has not reported or the value is malformed.
    pub fn deployments_without_resolver(&self) -> Vec<i64> {
        self.deployments_without_resolver
            .as_ref()
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();

        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(private_address: &str, mesh_wg_address: Option<&str>) -> Model {
        let now = chrono::Utc::now();
        Model {
            id: 1,
            name: "worker-1".into(),
            token_hash: "hash".into(),
            token_encrypted: None,
            address: "https://203.0.113.10:3100".into(),
            private_address: private_address.into(),
            public_endpoint: None,
            wg_public_key: None,
            role: "worker".into(),
            status: "active".into(),
            labels: serde_json::json!({}),
            capacity: serde_json::json!({}),
            last_heartbeat: None,
            edge_public_key: None,
            compute_cidr: None,
            architecture: None,
            underlay_address: None,
            mesh_wg_public_key: None,
            mesh_wg_endpoint: None,
            mesh_wg_address: mesh_wg_address.map(str::to_owned),
            dns_resolver_running: None,
            dns_resolver_tasks_alive: None,
            dns_resolver_last_sync_at: None,
            dns_resolver_consecutive_failures: 0,
            dns_resolver_last_error: None,
            dns_resolver_record_count: None,
            deployments_without_resolver: None,
            failover_at: None,
            drain_requested_at: None,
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
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn serializing_a_node_leaves_out_its_token_columns() {
        let mut model = node("10.0.0.5", None);
        model.token_hash = "stored-token-hash".into();
        model.token_encrypted = Some("stored-token-ciphertext".into());

        let json = serde_json::to_string(&model).expect("serializes");

        assert!(!json.contains("stored-token-hash"), "{json}");
        assert!(!json.contains("stored-token-ciphertext"), "{json}");
        assert!(json.contains("worker-1"), "{json}");
    }

    #[test]
    fn a_node_that_joined_privately_keeps_its_private_address() {
        // Mesh or not: its workloads are already published there.
        assert_eq!(node("10.0.0.5", None).data_address(), "10.0.0.5");
        assert_eq!(
            node("10.0.0.5", Some("10.201.0.2")).data_address(),
            "10.0.0.5"
        );
    }

    #[test]
    fn a_node_that_joined_publicly_is_reached_on_its_mesh_address() {
        assert_eq!(
            node("203.0.113.10", Some("10.201.0.2")).data_address(),
            "10.201.0.2"
        );
        // Until it registers on the mesh there is nothing else to use.
        assert_eq!(node("203.0.113.10", None).data_address(), "203.0.113.10");
    }

    #[test]
    fn only_the_address_workloads_are_published_on_can_block_placement() {
        // A public address blocks until the node has its mesh address.
        let block = node("203.0.113.10", None)
            .placement_block()
            .expect("a public address blocks");
        assert_eq!(block.code(), "NodeAddressNotPrivate");
        assert_eq!(
            node("203.0.113.10", Some("10.201.0.2")).placement_block(),
            None
        );
        assert_eq!(node("10.0.0.5", None).placement_block(), None);

        let mut full = node("10.0.0.5", None);
        full.capacity = serde_json::json!({
            "disk_used_bytes": 40_000_000_000_u64, "disk_total_bytes": 40_000_000_000_u64,
        });
        assert_eq!(
            full.placement_block().map(|block| block.code()),
            Some("NodeDiskFull")
        );
    }

    #[test]
    fn the_agent_follows_the_data_address_once_it_listens_on_the_mesh() {
        let mut public = node("203.0.113.10", Some("10.201.0.2"));
        // An agent that has not reported a mesh listener is dialed directly.
        assert_eq!(
            public.agent_endpoint().dial_url,
            "https://203.0.113.10:3100"
        );
        public.capacity = serde_json::json!({
            "cpu_percent": 3.0,
            temps_core::node_address::AGENT_MESH_LISTENER_KEY: "10.201.0.2:3100",
        });
        let endpoint = public.agent_endpoint();
        assert_eq!(endpoint.dial_url, "https://10.201.0.2:3100");
        assert_eq!(endpoint.server_name.as_deref(), Some("203.0.113.10"));

        // A node on a private network is dialed on the mesh too once its agent
        // listens there: a paired worker's agent does not serve on its private
        // address at all.
        let mut private = node("10.0.0.5", Some("10.201.0.2"));
        private.address = "https://10.0.0.5:3100".into();
        private.capacity = public.capacity.clone();
        let endpoint = private.agent_endpoint();
        assert_eq!(endpoint.dial_url, "https://10.201.0.2:3100");
        assert_eq!(endpoint.server_name.as_deref(), Some("10.0.0.5"));
    }
}
