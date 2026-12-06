// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The managed WireGuard mesh as the Worker Nodes page sees it (ADR 048).
//!
//! [`WireguardMeshService::status`] answers "can nodes that only share the
//! internet with this control plane join it, and are the ones that did
//! connected?" — including, when the mesh is off, what is missing and how to
//! turn it on, so the page can onboard instead of hiding the option.
//! [`WireguardMeshService::enable`] turns the mesh on; the running
//! `temps serve` notices the setting change and brings its end up without a
//! restart.

use std::collections::HashSet;
use std::sync::Arc;

use futures::StreamExt;
use std::time::SystemTime;

use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};
use temps_config::ConfigService;
use temps_core::node_address::is_private_node_address;
use temps_entities::nodes;
use temps_network::mesh::{
    MeshError, MeshPeerStatus, MeshSettings, LIVE_HANDSHAKE, MESH_INTERFACE,
};
use temps_network::mesh_links::{self as ml, Hub, LinkState, Member};
use utoipa::ToSchema;

use crate::services::node_service::{NodeError, NodeService};

/// `nodes.status` of a node whose agent stopped reporting.
const NODE_STATUS_OFFLINE: &str = "offline";

/// CLI equivalent of the enable action, run on the control-plane host.
pub const ENABLE_MESH_COMMAND: &str = "temps network setup-multi-node --wireguard";

/// Whether the cluster's mesh is carrying traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireguardMeshState {
    /// Off: nodes must reach the control plane and each other on a private
    /// network.
    Disabled,
    /// On, but the control plane has not brought its end up yet, so no node
    /// has moved onto the mesh.
    Starting,
    /// On, and the control plane's end is up and published to the nodes.
    Ready,
}

/// One node's standing on the mesh, as the control plane sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireguardMeshNodeConnection {
    /// The mesh is off.
    MeshOff,
    /// The node's agent has not registered a mesh key yet (not running, an
    /// older version, or still starting).
    NotRegistered,
    /// Registered, but the control plane has not brought its end up yet.
    WaitingForControlPlane,
    /// Handshook with the control plane within the last three minutes.
    Connected,
    /// Handshook once, but not within the last three minutes.
    Stale,
    /// Registered, but never handshook with the control plane: usually the
    /// mesh UDP port is blocked between them.
    NeverConnected,
    /// Handshake data could not be read on the control plane (see
    /// `handshake_error`).
    Unknown,
}

/// Outcome of one mesh check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireguardMeshCheckStatus {
    Pass,
    Warn,
    Fail,
    Info,
}

/// One thing the control plane can tell about a node's mesh link (ADR 048
/// D9), with the action that fixes it when it fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WireguardMeshCheck {
    pub label: String,
    pub status: WireguardMeshCheckStatus,
    /// Rendered verbatim.
    pub detail: String,
    /// What fixes it; rendered verbatim.
    pub fix: Option<String>,
}

/// The control plane's end of the mesh.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct WireguardMeshControlPlaneEntry {
    /// Its mesh address.
    pub address: String,
    /// `ip:port` nodes dial. `None` when the control plane has no address
    /// nodes can reach (e.g. it runs on a laptop): it dials the nodes that
    /// publish an endpoint instead.
    pub endpoint: Option<String>,
    /// Whether `endpoint` is a private address, which nodes joining over the
    /// internet cannot reach.
    pub endpoint_is_private: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct WireguardMeshNodeStatus {
    pub node_id: i32,
    pub name: String,
    pub node_status: String,
    /// The address the node joined with (`temps join --private-address`).
    pub registered_address: String,
    /// Whether that address is private: the node shares a private network
    /// with the control plane rather than only the internet.
    pub registered_on_private_network: bool,
    pub mesh_address: Option<String>,
    /// `ip:port` other nodes dial for this node's WireGuard socket.
    pub endpoint: Option<String>,
    /// Where the control plane reaches this node's agent and published
    /// ports: the mesh address for a node joined over the internet.
    pub data_address: String,
    pub connection: WireguardMeshNodeConnection,
    /// RFC 3339.
    pub last_handshake_at: Option<String>,
    pub rx_bytes: Option<u64>,
    pub tx_bytes: Option<u64>,
    /// What the control plane can check about this node's link (empty while
    /// the mesh is off). The node's own view: `temps doctor mesh` on it.
    pub checks: Vec<WireguardMeshCheck>,
}

/// The member relaying for pairs that cannot reach each other (ADR 048 D4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireguardMeshHubTarget {
    /// No hub: pairs that cannot reach each other stay disconnected.
    None,
    ControlPlane,
    Node {
        node_id: i32,
    },
}

impl WireguardMeshHubTarget {
    /// The hub this target names, `None` for no hub.
    pub fn hub(&self) -> Option<Hub> {
        match self {
            WireguardMeshHubTarget::None => None,
            WireguardMeshHubTarget::ControlPlane => Some(Hub::ControlPlane),
            WireguardMeshHubTarget::Node { node_id } => Some(Hub::Node(*node_id)),
        }
    }
}

/// The current hub.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct WireguardMeshHub {
    pub target: WireguardMeshHubTarget,
    /// `control-plane` or the node's name.
    pub name: String,
}

/// How one pair of mesh members is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireguardMeshLinkState {
    /// They handshook directly within the last three minutes.
    Direct,
    /// Their traffic goes through the hub: the direct link never came up.
    ViaHub,
    /// Direct, not handshaken yet; the hub takes over if it stays that way.
    Connecting,
    /// Direct, never handshaken, and nothing will change that: no hub is
    /// set, or one of them is not reporting (down, or an older agent).
    Unreachable,
}

/// One pair of mesh members.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct WireguardMeshLink {
    /// `control-plane` or a node name.
    pub a: String,
    pub b: String,
    /// `None` for the control plane.
    pub a_node_id: Option<i32>,
    pub b_node_id: Option<i32>,
    pub state: WireguardMeshLinkState,
    /// Most recent direct handshake either side reported (RFC 3339).
    pub last_handshake_at: Option<String>,
    /// What connects them when `state` is not `direct`, or what to do.
    /// Rendered verbatim.
    pub detail: Option<String>,
}

/// Response of `GET /nodes/wireguard`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct WireguardMeshStatusResponse {
    pub state: WireguardMeshState,
    /// Why the mesh is not ready, when it is not. Rendered verbatim.
    pub reason: Option<String>,
    /// Mesh address pool, when enabled.
    pub cidr: Option<String>,
    /// The pool the mesh uses, or would use if turned on now: nodes get
    /// their mesh addresses from it. Unrelated to the compute pool.
    pub pool_cidr: String,
    /// Whether the cluster CA must be rotated before the mesh can be turned
    /// on: it predates certificate address history, so no pool can be
    /// proven free of its worker certificates. Always `false` once the mesh
    /// is on.
    pub ca_rotation_required: bool,
    /// UDP port every node must accept from the others — the configured
    /// one even while the mesh is off, so it can be opened in advance.
    pub listen_port: u16,
    pub control_plane: Option<WireguardMeshControlPlaneEntry>,
    /// Whether `POST /nodes/wireguard` can turn the mesh on here.
    pub can_enable: bool,
    /// What prevents enabling it, when `can_enable` is false and the mesh is
    /// off. Rendered verbatim.
    pub enable_blocker: Option<String>,
    /// Whether `DELETE /nodes/wireguard` can turn the mesh off now: it is
    /// on and nothing depends on it.
    pub can_disable: bool,
    /// What prevents turning it off, when the mesh is on and `can_disable`
    /// is false (nodes on the mesh, pairings in progress, the control
    /// plane's overlay on its mesh address). Rendered verbatim.
    pub disable_blocker: Option<String>,
    /// CLI equivalent of enabling, for the control-plane host.
    pub enable_command: String,
    /// The configured external URL: what `temps join` should point at.
    /// `null` when none is configured.
    pub join_url: Option<String>,
    /// Why handshake data is missing, when it is.
    pub handshake_error: Option<String>,
    pub nodes: Vec<WireguardMeshNodeStatus>,
    /// The mesh hub, if one is set.
    pub hub: Option<WireguardMeshHub>,
    /// Every pair of members that are both on the mesh.
    pub links: Vec<WireguardMeshLink>,
}

/// What an operator asked for when turning the mesh on. Omitted fields keep
/// their current value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnableMesh {
    pub cidr: Option<String>,
    pub listen_port: Option<u16>,
    pub node_api_port: Option<u16>,
}

#[derive(Debug, thiserror::Error)]
pub enum WireguardMeshError {
    /// Reading or changing the stored mesh state failed, or the change was
    /// refused (see `source`).
    #[error("could not {action}: {source}")]
    Mesh {
        action: &'static str,
        #[source]
        source: MeshError,
    },
    #[error("could not list the cluster's nodes: {0}")]
    Nodes(#[from] NodeError),
    /// This server cannot bring up the control plane's end of the mesh.
    #[error("{reason}")]
    UnavailableHere { reason: String },
}

fn mesh(action: &'static str) -> impl FnOnce(MeshError) -> WireguardMeshError {
    move |source| WireguardMeshError::Mesh { action, source }
}

/// Reads and changes the cluster's WireGuard mesh for the admin API.
pub struct WireguardMeshService {
    db: Arc<DatabaseConnection>,
    node_service: Arc<NodeService>,
    config_service: Arc<ConfigService>,
}

impl WireguardMeshService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        node_service: Arc<NodeService>,
        config_service: Arc<ConfigService>,
    ) -> Self {
        Self {
            db,
            node_service,
            config_service,
        }
    }

    /// Mesh state, per-node connection and join onboarding.
    pub async fn status(&self) -> Result<WireguardMeshStatusResponse, WireguardMeshError> {
        let db = self.db.as_ref();
        let settings = temps_network::mesh::load_settings(db)
            .await
            .map_err(mesh("read the mesh settings"))?;
        let published = temps_network::mesh::published_control_plane(db)
            .await
            .map_err(mesh("read the control plane's mesh key"))?;
        let listen_port = match &settings {
            Some(settings) => settings.port,
            None => temps_network::mesh::configured_port(db)
                .await
                .map_err(mesh("read the mesh port"))?,
        };
        let pool_cidr = match &settings {
            Some(settings) => settings.cidr,
            None => temps_network::mesh::configured_pool(db)
                .await
                .map_err(mesh("read the mesh pool"))?,
        };
        let ca_rotation_required = settings.is_none()
            && temps_network::mesh::ca_predates_certificate_history(db)
                .await
                .map_err(mesh("read the cluster CA's certificate history"))?;
        let (state, mut reason) = state_of(settings.as_ref(), published.is_some());
        if state == WireguardMeshState::Starting {
            if let Some(failure) = temps_network::control_plane::last_setup_failure() {
                reason = Some(format!(
                    "The control plane could not bring up its end of the mesh: {failure}. It \
                     retries on its own once the cluster network settings change."
                ));
            }
        }

        let control_plane = match (&settings, &published) {
            (Some(settings), Some(published)) => Some(WireguardMeshControlPlaneEntry {
                address: settings.control_plane_address().to_string(),
                endpoint: published.endpoint.clone(),
                endpoint_is_private: published
                    .endpoint
                    .as_deref()
                    .is_some_and(is_private_node_address),
            }),
            _ => None,
        };

        let (peers, handshake_error) = if state == WireguardMeshState::Ready {
            match tokio::task::spawn_blocking(temps_network::mesh::peer_status).await {
                Ok(Ok(peers)) => (Some(peers), None),
                Ok(Err(error)) => (None, Some(error.to_string())),
                Err(error) => (None, Some(format!("reading handshakes failed: {error}"))),
            }
        } else {
            (None, None)
        };

        let now = SystemTime::now();
        let all_nodes = self.node_service.list_all().await?;
        // An offline node's links are down because the node is, not
        // because of the mesh: they are reported as such, never as pairs
        // that need a hub.
        let offline: HashSet<i32> = all_nodes
            .iter()
            .filter(|node| node.status == NODE_STATUS_OFFLINE)
            .map(|node| node.id)
            .collect();
        let (hub, links) = if state == WireguardMeshState::Ready {
            self.links_view(peers.as_deref(), &offline).await?
        } else {
            (None, Vec::new())
        };
        let connections: Vec<WireguardMeshNodeConnection> = all_nodes
            .iter()
            .map(|node| {
                let peer = peers.as_ref().and_then(|peers| {
                    node.mesh_wg_public_key
                        .as_deref()
                        .and_then(|key| peers.iter().find(|peer| peer.public_key == key))
                });
                node_connection(state, node, peer, peers.is_some(), now)
            })
            .collect();
        // The handshake and the heartbeat (node to control plane) can both be
        // fine while a host firewall on the node drops this server's
        // connections to its agent, so dial the agent the way every
        // operation does. Only over a live tunnel: otherwise the handshake
        // check already says what is wrong.
        // At most AGENT_PROBE_CONCURRENCY at once, in node order: a large
        // fleet costs time (bounded by the timeout per batch), not sockets.
        let targets: Vec<Option<String>> = all_nodes
            .iter()
            .zip(&connections)
            .map(|(node, connection)| {
                (*connection == WireguardMeshNodeConnection::Connected)
                    .then(|| agent_probe_target(&node.agent_endpoint().dial_url))
                    .flatten()
            })
            .collect();
        let agent_probes: Vec<Option<(String, Result<(), AgentProbeFailure>)>> =
            futures::stream::iter(targets)
                .map(|target| async move {
                    let target = target?;
                    let result = probe_agent_api(&target).await;
                    Some((target, result))
                })
                .buffered(AGENT_PROBE_CONCURRENCY)
                .collect()
                .await;
        let nodes = all_nodes
            .into_iter()
            .zip(connections)
            .zip(agent_probes)
            .map(|((node, connection), agent_probe)| {
                let peer = peers.as_ref().and_then(|peers| {
                    node.mesh_wg_public_key
                        .as_deref()
                        .and_then(|key| peers.iter().find(|peer| peer.public_key == key))
                });
                let mut checks = node_checks(
                    connection,
                    &node,
                    control_plane
                        .as_ref()
                        .and_then(|entry| entry.endpoint.as_deref()),
                    listen_port,
                    handshake_error.as_deref(),
                    now,
                );
                if let Some((target, result)) = agent_probe {
                    checks.push(agent_api_check(&node.name, &target, result));
                }
                checks.extend(links_check(node.id, &links, hub.as_ref(), &offline));
                WireguardMeshNodeStatus {
                    node_id: node.id,
                    registered_on_private_network: is_private_node_address(&node.private_address),
                    data_address: node.data_address().to_string(),
                    name: node.name,
                    node_status: node.status,
                    registered_address: node.private_address,
                    mesh_address: node.mesh_wg_address,
                    endpoint: node.mesh_wg_endpoint,
                    connection,
                    last_handshake_at: peer
                        .and_then(|peer| peer.last_handshake)
                        .map(|at| chrono::DateTime::<chrono::Utc>::from(at).to_rfc3339()),
                    rx_bytes: peer.map(|peer| peer.rx_bytes),
                    tx_bytes: peer.map(|peer| peer.tx_bytes),
                    checks,
                }
            })
            .collect();

        let blocker = if settings.is_none() {
            enable_blocker()
        } else {
            None
        };
        let disable_blocker = if settings.is_some() {
            temps_network::mesh::disable_blocker(db)
                .await
                .map_err(mesh("check what depends on the mesh"))?
        } else {
            None
        };
        // Onboarding only: a settings read failure leaves the join URL out
        // rather than failing the whole status.
        let join_url = self
            .config_service
            .get_external_url()
            .await
            .ok()
            .flatten()
            .map(|url| url.trim_end_matches('/').to_string())
            .filter(|url| !url.is_empty());

        Ok(WireguardMeshStatusResponse {
            state,
            reason,
            cidr: settings.as_ref().map(|settings| settings.cidr.to_string()),
            listen_port,
            control_plane,
            pool_cidr: pool_cidr.to_string(),
            ca_rotation_required,
            can_enable: settings.is_none() && blocker.is_none() && !ca_rotation_required,
            enable_blocker: blocker,
            can_disable: settings.is_some() && disable_blocker.is_none(),
            disable_blocker,
            enable_command: ENABLE_MESH_COMMAND.to_string(),
            join_url,
            handshake_error,
            nodes,
            hub,
            links,
        })
    }

    /// Turn the mesh on (idempotent). Refused on a server that cannot bring
    /// up the control plane's end, unless the mesh is already on.
    pub async fn enable(&self, request: EnableMesh) -> Result<MeshSettings, WireguardMeshError> {
        let db = self.db.as_ref();
        let already_on = temps_network::mesh::load_settings(db)
            .await
            .map_err(mesh("read the mesh settings"))?
            .is_some();
        if !already_on {
            if let Some(reason) = enable_blocker() {
                return Err(WireguardMeshError::UnavailableHere { reason });
            }
        }
        temps_network::mesh::enable(
            db,
            request.cidr.as_deref().map(str::trim),
            request.listen_port,
            request.node_api_port,
        )
        .await
        .map_err(mesh("turn the mesh on"))
    }

    /// Turn the mesh off, returning the settings it had (`None` when it was
    /// already off). Refused with `DisableBlocked` while anything depends on
    /// it; see [`temps_network::mesh::disable`] for what changes.
    pub async fn disable(&self) -> Result<Option<MeshSettings>, WireguardMeshError> {
        // The settings come from the row `disable` locked, so a concurrent
        // enable or pool change cannot make them disagree with what it
        // turned off.
        temps_network::mesh::disable(self.db.as_ref())
            .await
            .map_err(mesh("turn the mesh off"))
    }

    /// Make `hub` the mesh hub, or remove it (`None`).
    pub async fn set_hub(&self, hub: Option<Hub>) -> Result<(), WireguardMeshError> {
        temps_network::mesh_links::set_hub(self.db.as_ref(), hub)
            .await
            .map_err(mesh("set the mesh hub"))
    }

    /// The hub and every pair's state, from what the members report and the
    /// control plane's own handshakes.
    async fn links_view(
        &self,
        control_plane_peers: Option<&[MeshPeerStatus]>,
        offline: &HashSet<i32>,
    ) -> Result<(Option<WireguardMeshHub>, Vec<WireguardMeshLink>), WireguardMeshError> {
        let db = self.db.as_ref();
        let handshakes = control_plane_peers
            .unwrap_or_default()
            .iter()
            .filter_map(|peer| {
                Some((
                    peer.public_key.clone(),
                    chrono::DateTime::<chrono::Utc>::from(peer.last_handshake?),
                ))
            })
            .collect();
        let members = ml::members(db, &handshakes)
            .await
            .map_err(mesh("read the mesh members"))?;
        let hub = ml::load_hub(db).await.map_err(mesh("read the mesh hub"))?;
        let links = ml::load_links(db)
            .await
            .map_err(mesh("read the mesh links"))?;
        let now = chrono::Utc::now();

        let hub_member = hub.and_then(|hub| members.iter().find(|member| member.is(hub)));
        let hub_view = hub.map(|hub| WireguardMeshHub {
            target: match hub {
                Hub::ControlPlane => WireguardMeshHubTarget::ControlPlane,
                Hub::Node(node_id) => WireguardMeshHubTarget::Node { node_id },
            },
            name: hub_member
                .map(|member| member.name.clone())
                .unwrap_or_else(|| "a node that is not on the mesh".to_string()),
        });

        let mut view = Vec::new();
        for (index, a) in members.iter().enumerate() {
            for b in &members[index + 1..] {
                let (key_a, key_b) = ml::pair(&a.key, &b.key);
                let link = links.get(&(key_a.to_string(), key_b.to_string()));
                let state = ml::state(link, a, b, now);
                let detail = link_detail(state, a, b, offline, &members, hub, hub_member, now);
                view.push(WireguardMeshLink {
                    a: a.name.clone(),
                    b: b.name.clone(),
                    a_node_id: a.node_id,
                    b_node_id: b.node_id,
                    state: match state {
                        LinkState::Direct => WireguardMeshLinkState::Direct,
                        LinkState::ViaHub => WireguardMeshLinkState::ViaHub,
                        LinkState::Connecting => WireguardMeshLinkState::Connecting,
                        LinkState::Unreachable => WireguardMeshLinkState::Unreachable,
                    },
                    last_handshake_at: ml::last_handshake(a, b).map(|at| at.to_rfc3339()),
                    detail,
                });
            }
        }
        Ok((hub_view, view))
    }
}

/// What prevents this server from bringing up the control plane's end of
/// the mesh, if anything.
pub fn enable_blocker() -> Option<String> {
    (!cfg!(target_os = "linux")).then(|| {
        "The WireGuard mesh needs kernel WireGuard, so the control plane must run on Linux."
            .to_string()
    })
}

/// Classify a node's standing on the mesh from its row and the control
/// plane's kernel peer entry for it.
fn node_connection(
    state: WireguardMeshState,
    node: &nodes::Model,
    peer: Option<&MeshPeerStatus>,
    handshakes_known: bool,
    now: SystemTime,
) -> WireguardMeshNodeConnection {
    if state == WireguardMeshState::Disabled {
        return WireguardMeshNodeConnection::MeshOff;
    }
    if node.mesh_wg_public_key.is_none() || node.mesh_wg_address.is_none() {
        return WireguardMeshNodeConnection::NotRegistered;
    }
    if state == WireguardMeshState::Starting {
        return WireguardMeshNodeConnection::WaitingForControlPlane;
    }
    if !handshakes_known {
        return WireguardMeshNodeConnection::Unknown;
    }
    match peer.and_then(|peer| peer.last_handshake) {
        None => WireguardMeshNodeConnection::NeverConnected,
        Some(at) => match now.duration_since(at) {
            Ok(age) if age >= LIVE_HANDSHAKE => WireguardMeshNodeConnection::Stale,
            // A handshake timestamped slightly ahead (clock skew) is fresh.
            _ => WireguardMeshNodeConnection::Connected,
        },
    }
}

/// What the control plane can tell about `node`'s mesh link.
fn node_checks(
    connection: WireguardMeshNodeConnection,
    node: &nodes::Model,
    control_plane_endpoint: Option<&str>,
    listen_port: u16,
    handshake_error: Option<&str>,
    now: SystemTime,
) -> Vec<WireguardMeshCheck> {
    use WireguardMeshCheckStatus::*;
    use WireguardMeshNodeConnection as C;

    let check = |label: &str, status, detail: String, fix: Option<String>| WireguardMeshCheck {
        label: label.to_string(),
        status,
        detail,
        fix,
    };
    let name = &node.name;
    let node_doctor = format!(
        "Run `temps doctor mesh` on {name}: it checks the node's end and says what to fix."
    );
    let path_fix = || {
        let node_endpoint = node.mesh_wg_endpoint.as_deref();
        Some(match (node_endpoint, control_plane_endpoint) {
            (Some(node_endpoint), Some(own)) => format!(
                "Open UDP {listen_port} inbound on {name} (it is dialed at {node_endpoint}) or on this server (dialed at {own}): either direction is enough. {node_doctor}"
            ),
            (Some(node_endpoint), None) => format!(
                "This server dials {name} at {node_endpoint}: open UDP {port} inbound on {name} (its provider's firewall and host firewall). {node_doctor}",
                port = node_endpoint
                    .rsplit_once(':')
                    .map(|(_, port)| port)
                    .unwrap_or("51820")
            ),
            (None, Some(own)) => format!(
                "{name} dials this server at {own}: open UDP {listen_port} inbound here. {node_doctor}"
            ),
            (None, None) => format!(
                "Neither this server nor {name} can be dialed. Give one a reachable address: `temps agent --wg-endpoint` on {name}, or `--private-address` for `temps serve`."
            ),
        })
    };

    // `None`: the node has no mesh key, so there is no handshake to judge.
    let handshake = match connection {
        C::MeshOff => return Vec::new(),
        C::NotRegistered => None,
        C::Connected => Some(check("Handshake", Pass, "live".to_string(), None)),
        C::Stale => Some(check(
            "Handshake",
            Warn,
            "none in the last three minutes: the tunnel is down".to_string(),
            path_fix(),
        )),
        C::NeverConnected => Some(check(
            "Handshake",
            Fail,
            "never handshook with this server".to_string(),
            path_fix(),
        )),
        C::WaitingForControlPlane => Some(check(
            "Handshake",
            Info,
            "waiting for this server to bring its end up".to_string(),
            None,
        )),
        C::Unknown => Some(check(
            "Handshake",
            Warn,
            format!(
                "this server could not read its handshakes: {}",
                handshake_error.unwrap_or("unknown error")
            ),
            Some("Check that `temps serve` runs as root or with CAP_NET_ADMIN.".to_string()),
        )),
    };

    let heartbeat_age = node
        .last_heartbeat
        .and_then(|at| now.duration_since(SystemTime::from(at)).ok());
    let mut checks = vec![if node.status == "active" {
        check(
            "Agent",
            Pass,
            match heartbeat_age {
                Some(age) => format!("reporting (heartbeat {} ago)", describe_age(age)),
                None => "reporting".to_string(),
            },
            None,
        )
    } else {
        check(
            "Agent",
            Fail,
            match heartbeat_age {
                Some(age) => format!("{} (last heartbeat {} ago)", node.status, describe_age(age)),
                None => format!("{} (no heartbeat yet)", node.status),
            },
            Some(format!(
                "Make sure `temps agent` runs on {name}. {node_doctor}"
            )),
        )
    }];

    match handshake {
        None => checks.push(check(
            "Mesh key",
            Fail,
            "the node's agent has not registered a mesh key".to_string(),
            Some(format!(
                "Run the current `temps agent` on {name} (older versions do not join the mesh). {node_doctor}"
            )),
        )),
        Some(handshake) => {
            checks.push(check(
                "Mesh key",
                Pass,
                format!(
                    "registered at {}",
                    node.mesh_wg_address.as_deref().unwrap_or("?")
                ),
                None,
            ));
            checks.push(handshake);
        }
    }
    checks
}

/// How long the status waits for a node's agent to accept a connection. A
/// dropped SYN never answers; this bounds the status call, not the agent.
const AGENT_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// How many agents one status request dials at a time.
const AGENT_PROBE_CONCURRENCY: usize = 8;

/// Why this server could not open a connection to a node's agent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AgentProbeFailure {
    /// Nothing answered: something drops the packets.
    TimedOut,
    /// The host answered and refused: nothing listens on the port.
    Refused,
    Other(String),
}

/// `host:port` of an agent URL (`https://10.201.0.9:3100`), or `None` when
/// it names no port to dial.
fn agent_probe_target(dial_url: &str) -> Option<String> {
    let rest = dial_url
        .trim()
        .strip_prefix("https://")
        .or_else(|| dial_url.trim().strip_prefix("http://"))?;
    let authority = rest.split('/').next()?;
    let (host, port) = authority.rsplit_once(':')?;
    if host.is_empty() || port.parse::<u16>().ok().filter(|p| *p != 0).is_none() {
        return None;
    }
    Some(authority.to_string())
}

async fn probe_agent_api(target: &str) -> Result<(), AgentProbeFailure> {
    match tokio::time::timeout(AGENT_PROBE_TIMEOUT, tokio::net::TcpStream::connect(target)).await {
        Err(_) => Err(AgentProbeFailure::TimedOut),
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
            Err(AgentProbeFailure::Refused)
        }
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::TimedOut => {
            Err(AgentProbeFailure::TimedOut)
        }
        Ok(Err(error)) => Err(AgentProbeFailure::Other(error.to_string())),
    }
}

/// Whether this server reaches `name`'s agent API at `target`.
fn agent_api_check(
    name: &str,
    target: &str,
    result: Result<(), AgentProbeFailure>,
) -> WireguardMeshCheck {
    let (status, detail, fix) = match result {
        Ok(()) => (
            WireguardMeshCheckStatus::Pass,
            format!("this server reaches it at {target}"),
            None,
        ),
        Err(AgentProbeFailure::TimedOut) => (
            WireguardMeshCheckStatus::Fail,
            format!(
                "no connection to {target} within {secs} s over a live tunnel; while this \
                 lasts nothing can be created on or changed on {name}",
                secs = AGENT_PROBE_TIMEOUT.as_secs()
            ),
            Some(format!(
                "Connections to the agent go from this server to {name}, the opposite way \
                 to its heartbeats, so a filter on that path drops them while the node looks \
                 healthy. The mesh's own rules accept them; a host firewall on {name} with a \
                 DROP policy (ufw, firewalld) is the usual cause. If one runs there, allow \
                 inbound traffic on the mesh interface, for example \
                 `sudo ufw allow in on {MESH_INTERFACE}`, then check again."
            )),
        ),
        Err(AgentProbeFailure::Refused) => (
            WireguardMeshCheckStatus::Fail,
            format!("{name} refused the connection to {target}: nothing listens there"),
            Some(format!(
                "Make sure `temps agent` runs on {name} and listens on its mesh address."
            )),
        ),
        Err(AgentProbeFailure::Other(error)) => (
            WireguardMeshCheckStatus::Warn,
            format!("could not connect to {target}: {error}"),
            None,
        ),
    };
    WireguardMeshCheck {
        label: "Agent API".to_string(),
        status,
        detail,
        fix,
    }
}

fn describe_age(age: std::time::Duration) -> String {
    let secs = age.as_secs();
    if secs < 120 {
        format!("{secs}s")
    } else if secs < 7200 {
        format!("{}m", secs / 60)
    } else if secs < 172_800 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

fn state_of(
    settings: Option<&MeshSettings>,
    published: bool,
) -> (WireguardMeshState, Option<String>) {
    match (settings, published) {
        (None, _) => (
            WireguardMeshState::Disabled,
            Some(
                "Nodes must share a private network with the control plane. Enable the \
                 WireGuard mesh to join nodes that only share the internet."
                    .to_string(),
            ),
        ),
        (Some(_), false) => (
            WireguardMeshState::Starting,
            Some(
                "Enabled; waiting for `temps serve` to bring up the control plane's end, \
                 usually within a minute. If it stays here, look for WireGuard errors in the \
                 `temps serve` logs."
                    .to_string(),
            ),
        ),
        (Some(_), true) => (WireguardMeshState::Ready, None),
    }
}

/// Why a pair with an offline end is down: the node is offline, which no
/// hub fixes. `None` when both ends are online.
fn offline_detail(a: &Member, b: &Member, offline: &HashSet<i32>) -> Option<String> {
    let down: Vec<&str> = [a, b]
        .into_iter()
        .filter(|member| member.node_id.is_some_and(|id| offline.contains(&id)))
        .map(|member| member.name.as_str())
        .collect();
    match down.as_slice() {
        [] => None,
        [name] => Some(format!(
            "{name} is offline, so its link is down until its agent reports again. Bring \
             `temps agent` back on {name}, or remove the node if it is gone."
        )),
        _ => Some(format!(
            "{} are offline, so their link is down until their agents report again.",
            down.join(" and ")
        )),
    }
}

/// What a pair's link row explains beside its state. A pair with an
/// offline end names that node whatever the state says short of direct: the
/// state comes from the link row and handshakes, which a node going offline
/// does not change at once, so a relayed or connecting pair would otherwise
/// suggest the hub or the direct path for a node that is simply down. A
/// direct pair explains nothing: a recent direct handshake is fresher than
/// the node's offline status.
#[allow(
    clippy::too_many_arguments,
    reason = "the pair, its context and the clock; grouping them would only rename them"
)]
fn link_detail(
    state: LinkState,
    a: &Member,
    b: &Member,
    offline: &HashSet<i32>,
    members: &[Member],
    hub: Option<Hub>,
    hub_member: Option<&Member>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    if state == LinkState::Direct {
        return None;
    }
    if let Some(down) = offline_detail(a, b, offline) {
        return Some(down);
    }
    Some(match state {
        LinkState::Direct => return None,
        LinkState::ViaHub => match hub_member {
            Some(hub) => format!("relayed by {}", hub.name),
            None => "relayed by a hub that is no longer on the mesh".to_string(),
        },
        LinkState::Connecting => {
            if hub.is_some() {
                "trying the direct path; if it does not come up, the hub carries it".to_string()
            } else {
                "trying the direct path".to_string()
            }
        }
        LinkState::Unreachable => unreachable_detail(a, b, members, hub, now),
    })
}

/// Why a pair stays disconnected, and what fixes it.
fn unreachable_detail(
    a: &Member,
    b: &Member,
    members: &[Member],
    hub: Option<Hub>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let (a_name, b_name) = (&a.name, &b.name);
    let candidates: Vec<&str> = members
        .iter()
        .filter(|member| ml::relays_between(member, a, b, now))
        .map(|member| member.name.as_str())
        .collect();
    let reach = if candidates.is_empty() {
        "No member reaches both yet: the hub needs an address both can dial.".to_string()
    } else {
        format!(
            "{} reach{} both.",
            candidates.join(", "),
            if candidates.len() == 1 { "es" } else { "" }
        )
    };
    let example = candidates.first().copied().unwrap_or("<member>");
    let Some(hub) = hub else {
        return format!(
            "{a_name} and {b_name} cannot reach each other directly (neither can dial the other). \
             Set a hub to relay between them: Worker Nodes → Mesh hub, or `bunx @temps-sdk/cli \
             nodes mesh hub set {example}`. {reach}"
        );
    };
    if let Some((hub_end, other)) = [(a, b), (b, a)].into_iter().find(|(end, _)| end.is(hub)) {
        return format!(
            "{} is the hub, so it cannot relay its own link to {}: give one of them an address \
             the other can dial, or make another member the hub. {reach}",
            hub_end.name, other.name
        );
    }
    let Some(hub_member) = members.iter().find(|member| member.is(hub)) else {
        return format!("The hub is no longer on the mesh: choose another. {reach}");
    };
    // A hub relays only while it is fresh (`mesh_links`): a node hub that
    // stopped reporting, or a control plane whose relay setup failed, sends
    // its pairs back to direct.
    if hub_member.node_id.is_none() && !hub_member.fresh(now) {
        return format!(
            "{a_name} and {b_name} cannot reach each other, and the hub, the control plane, \
             could not set up relaying, so their pair went back to direct. Its log says why \
             (\"could not update WireGuard mesh relaying\"); fix that, or choose another hub: \
             `bunx @temps-sdk/cli nodes mesh hub set {example}`. {reach}"
        );
    }
    if hub_member.node_id.is_some() && !hub_member.fresh(now) {
        return format!(
            "{a_name} and {b_name} cannot reach each other, and the hub, {hub}, has not reported \
             its handshakes for over {fresh} s, so its relayed pairs went back to direct. Check \
             that `temps agent` runs on {hub} (its log says why relaying stopped), or choose \
             another hub: `bunx @temps-sdk/cli nodes mesh hub set {example}`. {reach}",
            hub = hub_member.name,
            fresh = ml::FRESH_REPORT.as_secs(),
        );
    }
    let unreached: Vec<&str> = [a, b]
        .into_iter()
        .filter(|member| !ml::is_live(hub_member, member, now))
        .map(|member| member.name.as_str())
        .collect();
    if !unreached.is_empty() {
        return format!(
            "{a_name} and {b_name} cannot reach each other, and the hub, {}, has no working \
             link to {} either, so it cannot relay between them. Choose a hub both reach: \
             `bunx @temps-sdk/cli nodes mesh hub set {example}`. {reach}",
            hub_member.name,
            unreached.join(" or ")
        );
    }
    let silent: Vec<&str> = [a, b]
        .into_iter()
        .filter(|member| !member.fresh(now))
        .map(|member| member.name.as_str())
        .collect();
    if silent.is_empty() {
        return format!(
            "{a_name} and {b_name} never handshook; the hub takes them over on its next check, \
             within a minute."
        );
    }
    format!(
        "{a_name} and {b_name} never handshook, but the hub only takes over once both report \
         their handshakes, and {} {} not: make sure the current `temps agent` runs there.",
        silent.join(" and "),
        if silent.len() == 1 { "does" } else { "do" }
    )
}

/// A node's links to the other members, in one check. Links to an offline
/// node are not counted against this one: they are named as offline. An
/// offline node gets no links check; its agent check already says why.
fn links_check(
    node_id: i32,
    links: &[WireguardMeshLink],
    hub: Option<&WireguardMeshHub>,
    offline: &HashSet<i32>,
) -> Option<WireguardMeshCheck> {
    if offline.contains(&node_id) {
        return None;
    }
    let is_offline = |id: Option<i32>| id.is_some_and(|id| offline.contains(&id));
    let mut offline_peers: Vec<&str> = Vec::new();
    let mine: Vec<(&str, &WireguardMeshLink)> = links
        .iter()
        .filter_map(|link| {
            let (other, other_id) = if link.a_node_id == Some(node_id) {
                (link.b.as_str(), link.b_node_id)
            } else if link.b_node_id == Some(node_id) {
                (link.a.as_str(), link.a_node_id)
            } else {
                return None;
            };
            if is_offline(other_id) && link.state != WireguardMeshLinkState::Direct {
                offline_peers.push(other);
                return None;
            }
            Some((other, link))
        })
        .collect();
    let offline_note = match offline_peers.as_slice() {
        [] => String::new(),
        [name] => format!("; {name} is offline"),
        names => format!("; {} are offline", names.join(", ")),
    };
    if mine.is_empty() {
        return (!offline_peers.is_empty()).then(|| WireguardMeshCheck {
            label: "Links".into(),
            status: WireguardMeshCheckStatus::Info,
            detail: format!(
                "no other member is online{offline_note}; links are checked again once it reports"
            ),
            fix: None,
        });
    }
    let with = |state: WireguardMeshLinkState| -> Vec<&str> {
        mine.iter()
            .filter(|(_, link)| link.state == state)
            .map(|(other, _)| *other)
            .collect()
    };
    let unreachable = with(WireguardMeshLinkState::Unreachable);
    let relayed = with(WireguardMeshLinkState::ViaHub);
    let connecting = with(WireguardMeshLinkState::Connecting);
    Some(if !unreachable.is_empty() {
        let fix = mine
            .iter()
            .find(|(_, link)| link.state == WireguardMeshLinkState::Unreachable)
            .and_then(|(_, link)| link.detail.clone());
        WireguardMeshCheck {
            label: "Links".into(),
            status: WireguardMeshCheckStatus::Fail,
            detail: format!("cannot reach {}{offline_note}", unreachable.join(", ")),
            fix,
        }
    } else if !relayed.is_empty() {
        WireguardMeshCheck {
            label: "Links".into(),
            status: WireguardMeshCheckStatus::Info,
            detail: format!(
                "reaches {} through the hub{}{offline_note}",
                relayed.join(", "),
                hub.map(|hub| format!(" ({})", hub.name))
                    .unwrap_or_default()
            ),
            fix: None,
        }
    } else if !connecting.is_empty() {
        WireguardMeshCheck {
            label: "Links".into(),
            status: WireguardMeshCheckStatus::Info,
            detail: format!("connecting to {}{offline_note}", connecting.join(", ")),
            fix: None,
        }
    } else {
        WireguardMeshCheck {
            label: "Links".into(),
            status: WireguardMeshCheckStatus::Pass,
            detail: if offline_peers.is_empty() {
                "reaches every member directly".into()
            } else {
                format!("reaches every online member directly{offline_note}")
            },
            fix: None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;

    fn node(registered: bool) -> nodes::Model {
        nodes::Model {
            id: 1,
            name: "worker-1".into(),
            token_hash: String::new(),
            token_encrypted: None,
            address: "https://203.0.113.10:3100".into(),
            private_address: "203.0.113.10".into(),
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
            mesh_wg_public_key: registered.then(|| "key".to_string()),
            mesh_wg_endpoint: registered.then(|| "203.0.113.10:51820".to_string()),
            mesh_wg_address: registered.then(|| "10.201.0.2".to_string()),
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn peer(last_handshake: Option<SystemTime>) -> MeshPeerStatus {
        MeshPeerStatus {
            public_key: "key".into(),
            endpoint: None,
            last_handshake,
            rx_bytes: 1,
            tx_bytes: 2,
        }
    }

    fn status(checks: &[WireguardMeshCheck], label: &str) -> WireguardMeshCheckStatus {
        checks
            .iter()
            .find(|check| check.label == label)
            .unwrap_or_else(|| panic!("no {label} check in {checks:?}"))
            .status
    }

    #[test]
    fn node_checks_say_which_side_to_open_for_a_missing_handshake() {
        use WireguardMeshCheckStatus::*;
        use WireguardMeshNodeConnection::*;
        let now = SystemTime::now();
        let registered = node(true);

        // The control plane has no endpoint: it dials the node, so the node's
        // port must be open.
        let checks = node_checks(NeverConnected, &registered, None, 51820, None, now);
        assert_eq!(status(&checks, "Handshake"), Fail);
        let fix = checks[2].fix.as_deref().unwrap();
        assert!(
            fix.contains("This server dials worker-1 at 203.0.113.10:51820"),
            "{fix}"
        );
        assert!(fix.contains("temps doctor mesh"), "{fix}");

        // A node with no endpoint dials the control plane.
        let mut dials_in = node(true);
        dials_in.mesh_wg_endpoint = None;
        let checks = node_checks(
            Stale,
            &dials_in,
            Some("198.51.100.1:51820"),
            51820,
            None,
            now,
        );
        assert_eq!(status(&checks, "Handshake"), Warn);
        assert!(checks[2]
            .fix
            .as_deref()
            .unwrap()
            .contains("worker-1 dials this server at 198.51.100.1:51820"));

        // Neither end dialable.
        let checks = node_checks(NeverConnected, &dials_in, None, 51820, None, now);
        assert!(checks[2].fix.as_deref().unwrap().contains("Neither"));

        let checks = node_checks(Connected, &registered, None, 51820, None, now);
        assert!(
            checks.iter().all(|check| check.status == Pass),
            "{checks:?}"
        );
    }

    #[test]
    fn agent_api_check_names_the_host_firewall_when_connections_get_no_answer() {
        let dropped = agent_api_check(
            "worker-2",
            "10.201.0.9:3100",
            Err(AgentProbeFailure::TimedOut),
        );
        assert_eq!(dropped.label, "Agent API");
        assert_eq!(dropped.status, WireguardMeshCheckStatus::Fail);
        assert!(
            dropped.detail.contains("10.201.0.9:3100"),
            "{}",
            dropped.detail
        );
        let fix = dropped.fix.expect("a fix");
        assert!(fix.contains("sudo ufw allow in on temps-wg0"), "{fix}");
        assert!(fix.contains("worker-2"), "{fix}");

        let refused = agent_api_check(
            "worker-2",
            "10.201.0.9:3100",
            Err(AgentProbeFailure::Refused),
        );
        assert_eq!(refused.status, WireguardMeshCheckStatus::Fail);
        assert!(refused
            .fix
            .unwrap()
            .contains("`temps agent` runs on worker-2"));

        let ok = agent_api_check("worker-2", "10.201.0.9:3100", Ok(()));
        assert_eq!(ok.status, WireguardMeshCheckStatus::Pass);
        assert!(ok.fix.is_none());
    }

    #[test]
    fn agent_probe_target_takes_host_and_port_from_the_agent_url() {
        assert_eq!(
            agent_probe_target("https://10.201.0.9:3100").as_deref(),
            Some("10.201.0.9:3100")
        );
        assert_eq!(
            agent_probe_target("https://node.example.internal:3100/").as_deref(),
            Some("node.example.internal:3100")
        );
        assert_eq!(agent_probe_target("https://10.201.0.9"), None);
        assert_eq!(agent_probe_target("https://10.201.0.9:0"), None);
        assert_eq!(agent_probe_target("10.201.0.9:3100"), None);
    }

    #[tokio::test]
    async fn probe_agent_api_tells_a_listening_agent_from_a_closed_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let open = listener.local_addr().expect("addr").to_string();
        assert_eq!(probe_agent_api(&open).await, Ok(()));
        drop(listener);
        assert_eq!(
            probe_agent_api(&open).await,
            Err(AgentProbeFailure::Refused)
        );
    }

    #[test]
    fn node_checks_point_an_offline_or_unregistered_node_at_its_own_doctor() {
        use WireguardMeshCheckStatus::*;
        use WireguardMeshNodeConnection::*;
        let now = SystemTime::now();
        let mut offline = node(false);
        offline.status = "offline".into();
        let checks = node_checks(NotRegistered, &offline, None, 51820, None, now);
        assert_eq!(status(&checks, "Agent"), Fail);
        assert_eq!(status(&checks, "Mesh key"), Fail);
        assert!(!checks.iter().any(|check| check.label == "Handshake"));
        assert!(checks[0].detail.contains("no heartbeat yet"));
        assert!(node_checks(MeshOff, &offline, None, 51820, None, now).is_empty());
    }

    #[test]
    fn node_checks_cover_waiting_and_unreadable_handshakes() {
        use WireguardMeshCheckStatus::*;
        use WireguardMeshNodeConnection::*;
        let now = SystemTime::now();
        let registered = node(true);

        let checks = node_checks(WaitingForControlPlane, &registered, None, 51820, None, now);
        assert_eq!(status(&checks, "Handshake"), Info);
        assert_eq!(status(&checks, "Mesh key"), Pass);

        let checks = node_checks(
            Unknown,
            &registered,
            None,
            51820,
            Some("permission denied"),
            now,
        );
        assert_eq!(status(&checks, "Handshake"), Warn);
        assert!(checks[2].detail.contains("permission denied"));
        assert!(checks[2].fix.as_deref().unwrap().contains("CAP_NET_ADMIN"));
    }

    #[test]
    fn a_node_is_connected_only_after_a_recent_handshake() {
        let now = SystemTime::now();
        let registered = node(true);
        let recent = peer(Some(now - Duration::from_secs(30)));
        let old = peer(Some(now - LIVE_HANDSHAKE - Duration::from_secs(1)));
        let never = peer(None);
        use WireguardMeshNodeConnection::*;
        use WireguardMeshState::Ready;
        assert_eq!(
            node_connection(Ready, &registered, Some(&recent), true, now),
            Connected
        );
        assert_eq!(
            node_connection(Ready, &registered, Some(&old), true, now),
            Stale
        );
        assert_eq!(
            node_connection(Ready, &registered, Some(&never), true, now),
            NeverConnected
        );
        // Registered but not yet a peer on the control plane.
        assert_eq!(
            node_connection(Ready, &registered, None, true, now),
            NeverConnected
        );
    }

    #[test]
    fn node_connection_says_why_there_is_no_handshake() {
        let now = SystemTime::now();
        use WireguardMeshNodeConnection::*;
        use WireguardMeshState::{Disabled, Ready, Starting};
        assert_eq!(
            node_connection(Disabled, &node(true), None, true, now),
            MeshOff
        );
        assert_eq!(
            node_connection(Ready, &node(false), None, true, now),
            NotRegistered
        );
        assert_eq!(
            node_connection(Starting, &node(true), None, false, now),
            WaitingForControlPlane
        );
        assert_eq!(
            node_connection(Ready, &node(true), None, false, now),
            Unknown
        );
    }

    #[test]
    fn the_mesh_is_ready_only_once_the_control_plane_published_its_end() {
        let settings = MeshSettings {
            cidr: "10.201.0.0/16".parse().unwrap(),
            port: 51820,
            node_api_port: 51820,
        };
        let (off, off_reason) = state_of(None, false);
        assert_eq!(off, WireguardMeshState::Disabled);
        assert!(off_reason.unwrap().contains("Enable the WireGuard mesh"));
        let (starting, starting_reason) = state_of(Some(&settings), false);
        assert_eq!(starting, WireguardMeshState::Starting);
        assert!(starting_reason.unwrap().contains("temps serve"));
        assert_eq!(
            state_of(Some(&settings), true),
            (WireguardMeshState::Ready, None)
        );
    }

    fn link(b: &str, b_node_id: i32, state: WireguardMeshLinkState) -> WireguardMeshLink {
        WireguardMeshLink {
            a: "worker-1".into(),
            b: b.into(),
            a_node_id: Some(1),
            b_node_id: Some(b_node_id),
            state,
            last_handshake_at: None,
            detail: Some(format!("fix for {b}")),
        }
    }

    #[test]
    fn a_node_links_check_leads_with_what_is_broken() {
        use WireguardMeshLinkState::*;
        let hub = WireguardMeshHub {
            target: WireguardMeshHubTarget::ControlPlane,
            name: "control-plane".into(),
        };
        let links = [
            link("worker-2", 2, Direct),
            link("worker-3", 3, ViaHub),
            link("worker-4", 4, Unreachable),
        ];

        let check = links_check(1, &links, Some(&hub), &HashSet::new()).unwrap();
        assert_eq!(check.status, WireguardMeshCheckStatus::Fail);
        assert_eq!(check.detail, "cannot reach worker-4");
        assert_eq!(check.fix.as_deref(), Some("fix for worker-4"));

        let check = links_check(1, &links[..2], Some(&hub), &HashSet::new()).unwrap();
        assert_eq!(check.status, WireguardMeshCheckStatus::Info);
        assert_eq!(
            check.detail,
            "reaches worker-3 through the hub (control-plane)"
        );

        let check = links_check(1, &links[..1], None, &HashSet::new()).unwrap();
        assert_eq!(check.status, WireguardMeshCheckStatus::Pass);

        let check =
            links_check(1, &[link("worker-5", 5, Connecting)], None, &HashSet::new()).unwrap();
        assert_eq!(check.detail, "connecting to worker-5");

        // Seen from the other end of the pair.
        let check = links_check(4, &links, Some(&hub), &HashSet::new()).unwrap();
        assert_eq!(check.detail, "cannot reach worker-1");

        assert!(
            links_check(9, &links, None, &HashSet::new()).is_none(),
            "not a member of any pair"
        );
    }

    /// A healthy worker is not told to set a hub because a peer is offline,
    /// and the offline node gets no links check of its own.
    #[test]
    fn an_offline_peer_does_not_fail_a_healthy_nodes_links() {
        use WireguardMeshLinkState::*;
        let offline = HashSet::from([4]);
        let links = [
            link("worker-2", 2, Direct),
            link("worker-4", 4, Unreachable),
        ];

        let check = links_check(1, &links, None, &offline).unwrap();
        assert_eq!(check.status, WireguardMeshCheckStatus::Pass);
        assert_eq!(
            check.detail,
            "reaches every online member directly; worker-4 is offline"
        );
        assert_eq!(check.fix, None);

        // A real problem with an online peer still fails, and names the
        // offline one separately.
        let links = [
            link("worker-3", 3, Unreachable),
            link("worker-4", 4, Unreachable),
        ];
        let check = links_check(1, &links, None, &offline).unwrap();
        assert_eq!(check.status, WireguardMeshCheckStatus::Fail);
        assert_eq!(check.detail, "cannot reach worker-3; worker-4 is offline");
        assert_eq!(check.fix.as_deref(), Some("fix for worker-3"));

        // Its only peer is offline: nothing to fix here.
        let check = links_check(1, &links[1..], None, &offline).unwrap();
        assert_eq!(check.status, WireguardMeshCheckStatus::Info);
        assert!(
            check.detail.contains("worker-4 is offline"),
            "{}",
            check.detail
        );

        // The offline node itself: its agent check says it is offline.
        assert!(links_check(4, &links, None, &offline).is_none());
    }

    #[test]
    fn an_offline_end_is_named_instead_of_a_hub() {
        let member = |name: &str, node_id: Option<i32>| Member {
            key: format!("key-{name}"),
            name: name.into(),
            node_id,
            address: std::net::Ipv4Addr::new(10, 201, 0, 2),
            endpoint: None,
            handshakes: None,
            reported_at: None,
        };
        let (a, b) = (member("worker-1", Some(1)), member("worker-4", Some(4)));
        let detail = offline_detail(&a, &b, &HashSet::from([4])).unwrap();
        assert!(detail.starts_with("worker-4 is offline"), "{detail}");
        assert!(!detail.contains("hub"), "{detail}");
        assert_eq!(offline_detail(&a, &b, &HashSet::new()), None);
        let cp = member("control-plane", None);
        assert_eq!(offline_detail(&cp, &a, &HashSet::from([4])), None);
        assert!(!detail.contains("  "), "one sentence, no gap: {detail}");
    }

    /// Going offline does not change a pair's link row at once, so a pair
    /// with an offline end may still read relayed or connecting: it names
    /// the offline node in every state short of direct, and the hub and
    /// direct-path explanations stay for pairs whose ends are both online.
    #[test]
    fn every_state_short_of_direct_names_an_offline_end() {
        let member = |name: &str, node_id: Option<i32>| Member {
            key: format!("key-{name}"),
            name: name.into(),
            node_id,
            address: std::net::Ipv4Addr::new(10, 201, 0, 2),
            endpoint: None,
            handshakes: None,
            reported_at: None,
        };
        let (a, b) = (member("worker-1", Some(1)), member("worker-4", Some(4)));
        let hub_member = member("worker-9", Some(9));
        let members = vec![a.clone(), b.clone(), hub_member.clone()];
        let now = chrono::Utc::now();
        let detail = |state, offline: &HashSet<i32>| {
            link_detail(
                state,
                &a,
                &b,
                offline,
                &members,
                Some(Hub::Node(9)),
                Some(&hub_member),
                now,
            )
        };
        let down = HashSet::from([4]);
        for state in [
            LinkState::ViaHub,
            LinkState::Connecting,
            LinkState::Unreachable,
        ] {
            let text = detail(state, &down).expect("explained");
            assert!(text.starts_with("worker-4 is offline"), "{state:?}: {text}");
        }
        assert_eq!(detail(LinkState::Direct, &down), None);

        let up = HashSet::new();
        assert_eq!(
            detail(LinkState::ViaHub, &up).as_deref(),
            Some("relayed by worker-9")
        );
        assert!(detail(LinkState::Connecting, &up)
            .expect("explained")
            .contains("the hub carries it"));
        assert_eq!(detail(LinkState::Direct, &up), None);
    }

    #[test]
    fn hub_targets_name_the_hub() {
        assert_eq!(WireguardMeshHubTarget::None.hub(), None);
        assert_eq!(
            WireguardMeshHubTarget::ControlPlane.hub(),
            Some(Hub::ControlPlane)
        );
        assert_eq!(
            WireguardMeshHubTarget::Node { node_id: 7 }.hub(),
            Some(Hub::Node(7))
        );
    }

    // ── unreachable_detail ──────────────────────────────────────────────

    /// A node member that reported `handshakes` (peer key -> seconds ago),
    /// or did not report at all (`None`).
    fn member(
        node_id: i32,
        handshakes: Option<&[(&str, i64)]>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Member {
        Member {
            key: format!("key-{node_id}"),
            name: format!("worker-{node_id}"),
            node_id: Some(node_id),
            address: std::net::Ipv4Addr::new(10, 201, 0, node_id as u8),
            endpoint: None,
            handshakes: handshakes.map(|handshakes| {
                handshakes
                    .iter()
                    .map(|(key, ago)| (key.to_string(), now - chrono::Duration::seconds(*ago)))
                    .collect::<HashMap<_, _>>()
            }),
            reported_at: handshakes.map(|_| now),
        }
    }

    /// worker-1 and worker-2 never handshook; worker-3 (when present)
    /// reaches both.
    fn pair_and_relay(now: chrono::DateTime<chrono::Utc>) -> (Member, Member, Member) {
        (
            member(1, Some(&[]), now),
            member(2, Some(&[]), now),
            member(3, Some(&[("key-1", 10), ("key-2", 10)]), now),
        )
    }

    #[test]
    fn unreachable_without_a_hub_names_the_members_that_could_relay() {
        let now = chrono::Utc::now();
        let (a, b, relay) = pair_and_relay(now);
        let members = [a.clone(), b.clone(), relay];
        let detail = unreachable_detail(&a, &b, &members, None, now);
        assert!(detail.contains("Set a hub"), "{detail}");
        assert!(detail.contains("nodes mesh hub set worker-3"), "{detail}");
        assert!(detail.ends_with("worker-3 reaches both."), "{detail}");
    }

    #[test]
    fn unreachable_without_a_hub_or_a_candidate_says_none_reaches_both() {
        let now = chrono::Utc::now();
        let (a, b, _) = pair_and_relay(now);
        let members = [a.clone(), b.clone()];
        let detail = unreachable_detail(&a, &b, &members, None, now);
        assert!(detail.contains("Set a hub"), "{detail}");
        assert!(detail.contains("hub set <member>"), "{detail}");
        assert!(detail.contains("No member reaches both yet"), "{detail}");
    }

    #[test]
    fn unreachable_when_the_hub_is_one_of_the_pair() {
        let now = chrono::Utc::now();
        let (a, b, relay) = pair_and_relay(now);
        let members = [a.clone(), b.clone(), relay];
        let detail = unreachable_detail(&a, &b, &members, Some(Hub::Node(2)), now);
        assert!(
            detail.starts_with("worker-2 is the hub, so it cannot relay its own link to worker-1"),
            "{detail}"
        );
    }

    #[test]
    fn unreachable_when_a_node_hub_stopped_reporting() {
        let now = chrono::Utc::now();
        let (a, b, _) = pair_and_relay(now);
        // worker-3 still has recent handshakes with both, but its last
        // report is two minutes old.
        let mut silent_hub = member(3, Some(&[("key-1", 10), ("key-2", 10)]), now);
        silent_hub.reported_at = Some(now - chrono::Duration::seconds(120));
        let members = [a.clone(), b.clone(), silent_hub];
        let detail = unreachable_detail(&a, &b, &members, Some(Hub::Node(3)), now);
        assert!(
            detail.contains("the hub, worker-3, has not reported its handshakes for over 90 s"),
            "{detail}"
        );
        assert!(
            detail.contains("`temps agent` runs on worker-3"),
            "{detail}"
        );
    }

    #[test]
    fn unreachable_when_the_control_plane_hub_cannot_relay() {
        let now = chrono::Utc::now();
        let (a, b, _) = pair_and_relay(now);
        let mut control_plane = member(1000, Some(&[("key-1", 10), ("key-2", 10)]), now);
        control_plane.node_id = None;
        control_plane.name = "control-plane".into();
        // `members` leaves the control plane unreported when it is the hub
        // and its relay setup failed.
        control_plane.reported_at = None;
        let members = [a.clone(), b.clone(), control_plane];
        let detail = unreachable_detail(&a, &b, &members, Some(Hub::ControlPlane), now);
        assert!(
            detail.contains("the hub, the control plane, could not set up relaying"),
            "{detail}"
        );
    }

    #[test]
    fn unreachable_when_the_hub_left_the_mesh() {
        let now = chrono::Utc::now();
        let (a, b, relay) = pair_and_relay(now);
        let members = [a.clone(), b.clone(), relay];
        let detail = unreachable_detail(&a, &b, &members, Some(Hub::Node(99)), now);
        assert!(
            detail.starts_with("The hub is no longer on the mesh: choose another."),
            "{detail}"
        );
    }

    #[test]
    fn unreachable_when_the_hub_does_not_reach_one_side() {
        let now = chrono::Utc::now();
        let (a, b, _) = pair_and_relay(now);
        // worker-3 reaches worker-1 only; its handshake with worker-2 is old.
        let half_hub = member(3, Some(&[("key-1", 10), ("key-2", 3600)]), now);
        let members = [a.clone(), b.clone(), half_hub];
        let detail = unreachable_detail(&a, &b, &members, Some(Hub::Node(3)), now);
        assert!(
            detail.contains("the hub, worker-3, has no working link to worker-2 either"),
            "{detail}"
        );
        assert!(detail.contains("No member reaches both yet"), "{detail}");
    }

    #[test]
    fn unreachable_with_both_reporting_waits_for_the_next_check() {
        let now = chrono::Utc::now();
        let (a, b, relay) = pair_and_relay(now);
        let members = [a.clone(), b.clone(), relay];
        let detail = unreachable_detail(&a, &b, &members, Some(Hub::Node(3)), now);
        assert_eq!(
            detail,
            "worker-1 and worker-2 never handshook; the hub takes them over on its next \
             check, within a minute."
        );
    }

    #[test]
    fn unreachable_with_a_silent_member_says_which_agent_to_run() {
        let now = chrono::Utc::now();
        let (a, _, relay) = pair_and_relay(now);
        // worker-2 never reported (an older agent): the hub reaches it, but
        // cannot tell that the direct link is down.
        let silent = member(2, None, now);
        let members = [a.clone(), silent.clone(), relay];
        let detail = unreachable_detail(&a, &silent, &members, Some(Hub::Node(3)), now);
        assert!(
            detail
                .contains("and worker-2 does not: make sure the current `temps agent` runs there"),
            "{detail}"
        );
    }
}
