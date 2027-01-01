// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The API's shapes, shared by every workload kind's handlers.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_core::CONTROL_PLANE_NODE_ID;
use temps_entities::public_port_pools::PoolRange;
use temps_entities::workload_public_ports::{self as claims, PublicPortState, PublicPortTransport};
use utoipa::ToSchema;

use crate::server::{Server, ServerRefusal};
use crate::service::{HeldPort, NewClaim, PoolChange, WorkloadPorts};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PublicPortProtocol {
    Tcp,
    Udp,
}

impl From<PublicPortTransport> for PublicPortProtocol {
    fn from(transport: PublicPortTransport) -> Self {
        match transport {
            PublicPortTransport::Tcp => Self::Tcp,
            PublicPortTransport::Udp => Self::Udp,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PublicPortProtocolChoice {
    Tcp,
    Udp,
    /// One port number on both, as two claims.
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PublicPortStatus {
    /// Opens at the next deployment.
    Pending,
    /// Published by the running container.
    Active,
    /// The last deployment could not open it.
    Failed,
    /// Being closed. Nobody else can claim it until it is.
    Releasing,
}

impl From<PublicPortState> for PublicPortStatus {
    fn from(state: PublicPortState) -> Self {
        match state {
            PublicPortState::Pending => Self::Pending,
            PublicPortState::Active => Self::Active,
            PublicPortState::Failed => Self::Failed,
            PublicPortState::Releasing => Self::Releasing,
        }
    }
}

/// An inclusive range of ports; `start` equals `end` for a single one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PortRange {
    #[schema(minimum = 1, maximum = 65535)]
    pub start: u16,
    #[schema(minimum = 1, maximum = 65535)]
    pub end: u16,
}

impl From<PoolRange> for PortRange {
    fn from(range: PoolRange) -> Self {
        Self {
            start: range.start,
            end: range.end,
        }
    }
}

impl From<PortRange> for PoolRange {
    fn from(range: PortRange) -> Self {
        Self {
            start: range.start,
            end: range.end,
        }
    }
}

/// Whether ports can be claimed now and, if not, what is missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicPortsCapability {
    pub configured: bool,
    /// `turned_off`, `no_workloads`, `denied_by_host_policy`, `no_pool` or
    /// `no_address`.
    pub reason_code: Option<String>,
    pub reason: Option<String>,
    /// The console page that fixes it. Only for callers who can use it, and
    /// only when the console can fix it at all.
    pub setup_path: Option<String>,
}

impl PublicPortsCapability {
    pub fn of(server: &Server, refusal: Option<&ServerRefusal>, administrator: bool) -> Self {
        Self {
            configured: refusal.is_none(),
            reason_code: refusal.map(|refusal| refusal.code().to_string()),
            reason: refusal.map(|refusal| sentence(&refusal.to_string())),
            setup_path: refusal
                .filter(|refusal| administrator && refusal.fixed_in_console())
                .map(|_| server.setup_path()),
        }
    }
}

/// `text` as a sentence of its own.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out: String = first.to_uppercase().chain(chars).collect();
    if !out.ends_with('.') {
        out.push('.');
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicPortServer {
    /// `0` is the control plane.
    pub node_id: i32,
    pub name: String,
    /// What clients dial. `null` when no address is known.
    pub public_address: Option<String>,
    /// Whether an administrator set `public_address`. If not, it is the
    /// server's own address, which on many clouds is not the public one.
    pub public_address_configured: bool,
    /// The ports it gives out.
    pub pool: Vec<PortRange>,
}

impl PublicPortServer {
    fn of(server: &Server) -> Self {
        Self {
            node_id: server.node_id.unwrap_or(CONTROL_PLANE_NODE_ID),
            name: server.name.clone(),
            public_address: server.public_address(),
            public_address_configured: server.configured_public_address.is_some(),
            pool: server.ranges.iter().copied().map(Into::into).collect(),
        }
    }
}

/// One claimed port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicPort {
    pub id: i64,
    pub name: String,
    /// The Compose service; `null` for an image deployment.
    pub service_name: Option<String>,
    pub transport: PublicPortProtocol,
    pub container_port: i32,
    pub public_port: i32,
    pub state: PublicPortStatus,
    /// Why it failed, or is still closing.
    pub state_reason: Option<String>,
    /// What to give clients: `host:port`.
    pub address: String,
    pub created_at: DateTime<Utc>,
}

impl PublicPort {
    pub fn of(claim: claims::Model, server: &Server) -> Self {
        Self {
            address: server.address_of(claim.public_port),
            id: claim.id,
            name: claim.name,
            service_name: claim.service_name,
            transport: claim.transport.into(),
            container_port: claim.container_port,
            public_port: claim.public_port,
            state: claim.state.into(),
            state_reason: claim.state_reason,
            created_at: claim.created_at,
        }
    }
}

/// A container port the image or Compose file mentions. A suggestion only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SuggestedPublicPort {
    pub container_port: u16,
    pub transport: PublicPortProtocol,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicPortService {
    /// The Compose service; `null` for an image deployment.
    pub name: Option<String>,
    pub suggested_ports: Vec<SuggestedPublicPort>,
}

/// A setting that stops the environment from having a public port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicPortBlocker {
    /// `replicas`, `on_demand`, `preview`, `several_servers` or `workload`.
    pub code: String,
    pub message: String,
}

/// An environment's public ports and whether it can have more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicPortsResponse {
    pub capability: PublicPortsCapability,
    pub server: PublicPortServer,
    /// Whether a first claim may choose another server than `server`.
    pub can_choose_server: bool,
    pub ports: Vec<PublicPort>,
    /// Protections that are on and do not apply to a public port. When not
    /// empty, a claim has to acknowledge them.
    pub unprotected_by: Vec<String>,
    /// How long the running process gets to save and exit when it is
    /// replaced.
    pub stop_timeout_seconds: i32,
    /// Whether it is a Docker Compose stack, whose claims name a service.
    pub compose: bool,
    pub services: Vec<PublicPortService>,
    pub blockers: Vec<PublicPortBlocker>,
}

impl PublicPortsResponse {
    pub fn of(ports: WorkloadPorts, administrator: bool) -> Self {
        let WorkloadPorts {
            workload,
            server,
            refusal,
            claims,
            ..
        } = ports;
        Self {
            capability: PublicPortsCapability::of(&server, refusal.as_ref(), administrator),
            can_choose_server: claims.is_empty()
                && matches!(workload.server, crate::ServerPin::Free { .. }),
            ports: claims
                .into_iter()
                .map(|claim| PublicPort::of(claim, &server))
                .collect(),
            server: PublicPortServer::of(&server),
            unprotected_by: workload.unprotected_by,
            stop_timeout_seconds: workload.stop_timeout_seconds,
            compose: workload.compose,
            services: workload
                .services
                .into_iter()
                .map(|service| PublicPortService {
                    name: service.name,
                    suggested_ports: service
                        .suggested_ports
                        .into_iter()
                        .map(|port| SuggestedPublicPort {
                            container_port: port.container_port,
                            transport: port.transport.into(),
                        })
                        .collect(),
                })
                .collect(),
            blockers: workload
                .blockers
                .into_iter()
                .map(|blocker| PublicPortBlocker {
                    code: blocker.code.to_string(),
                    message: blocker.reason,
                })
                .collect(),
        }
    }
}

/// A port to open.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreatePublicPortRequest {
    /// A label, such as `game` or `query`: 1 to 32 letters, digits, `-`, `_`.
    #[schema(example = "game")]
    pub name: String,
    /// The Compose service that listens. Optional when the stack has one.
    #[serde(default)]
    pub service_name: Option<String>,
    pub transport: PublicPortProtocolChoice,
    /// Where the process listens in its container.
    #[schema(minimum = 1, maximum = 65535)]
    pub container_port: u16,
    /// What clients dial. Left out, the container's port when it is free in
    /// the pool, and otherwise the lowest free one.
    #[serde(default)]
    #[schema(minimum = 1, maximum = 65535)]
    pub public_port: Option<u16>,
    /// The server to open it on; `0` is the control plane. Only for an
    /// environment that is not tied to a server yet (`can_choose_server`),
    /// which it then is.
    #[serde(default)]
    pub node_id: Option<i32>,
    /// Required as `true` when `unprotected_by` is not empty.
    #[serde(default)]
    pub acknowledge_unprotected: bool,
}

/// The stored form of a server id, where the control plane is `None`.
pub fn stored_node(node_id: i32) -> Option<i32> {
    (node_id != CONTROL_PLANE_NODE_ID).then_some(node_id)
}

impl From<CreatePublicPortRequest> for NewClaim {
    fn from(request: CreatePublicPortRequest) -> Self {
        Self {
            name: request.name,
            service_name: request.service_name,
            transports: match request.transport {
                PublicPortProtocolChoice::Tcp => vec![PublicPortTransport::Tcp],
                PublicPortProtocolChoice::Udp => vec![PublicPortTransport::Udp],
                PublicPortProtocolChoice::Both => {
                    vec![PublicPortTransport::Tcp, PublicPortTransport::Udp]
                }
            },
            container_port: request.container_port,
            public_port: request.public_port,
            node: request.node_id.map(stored_node),
            acknowledge_unprotected: request.acknowledge_unprotected,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreatedPublicPorts {
    /// One per transport.
    pub ports: Vec<PublicPort>,
}

/// What removing a port did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RemovedPublicPort {
    pub id: i64,
    /// `true` when the port is free already. `false` while its container is
    /// being recreated without it.
    pub freed: bool,
}

/// A port in use on a server, and by whom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicPortInUse {
    pub id: i64,
    pub name: String,
    pub transport: PublicPortProtocol,
    pub public_port: i32,
    pub state: PublicPortStatus,
    pub project_id: i32,
    pub project_name: String,
    pub project_slug: String,
    pub environment_id: Option<i32>,
    pub environment_name: Option<String>,
}

impl From<HeldPort> for PublicPortInUse {
    fn from(held: HeldPort) -> Self {
        Self {
            id: held.claim.id,
            name: held.claim.name,
            transport: held.claim.transport.into(),
            public_port: held.claim.public_port,
            state: held.claim.state.into(),
            project_id: held.claim.project_id,
            project_name: held.project_name,
            project_slug: held.project_slug,
            environment_id: held.claim.environment_id,
            environment_name: held.environment_name,
        }
    }
}

/// One server's pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicPortPool {
    /// `0` is the control plane.
    pub node_id: i32,
    pub name: String,
    pub capability: PublicPortsCapability,
    /// Changes with every save. Send it back with a change, which is then
    /// refused if somebody else saved one in between.
    pub revision: i64,
    /// Empty: no port is open for projects.
    pub ranges: Vec<PortRange>,
    /// The local address ports are published on, when one was set.
    pub publish_address: Option<String>,
    /// The address in effect: the one set, or the server's own.
    pub effective_publish_address: Option<String>,
    /// What clients are given, when one was set.
    pub public_address: Option<String>,
    /// The ports this server uses for outgoing connections, which a pool
    /// cannot hold.
    pub ephemeral_range: PortRange,
    pub ports: Vec<PublicPortInUse>,
}

impl PublicPortPool {
    pub fn of(server: Server, held: Vec<HeldPort>, control_plane_on: bool) -> Self {
        let refusal = server.refuses_claims(control_plane_on);
        let (start, end) = server.ephemeral();
        Self {
            node_id: server.node_id.unwrap_or(CONTROL_PLANE_NODE_ID),
            revision: server.pool_revision,
            capability: PublicPortsCapability::of(&server, refusal.as_ref(), true),
            effective_publish_address: server.publish_address().map(|address| address.to_string()),
            ranges: server.ranges.iter().copied().map(Into::into).collect(),
            name: server.name,
            publish_address: server.configured_publish_address,
            public_address: server.configured_public_address,
            ephemeral_range: PortRange { start, end },
            ports: held.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicPortPoolsResponse {
    /// Every server that runs workloads, the control plane first.
    pub servers: Vec<PublicPortPool>,
}

/// A server's whole pool: what is left out is cleared.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdatePublicPortPoolRequest {
    /// At most 64 after merging. Empty closes the pool.
    #[schema(max_items = 1024)]
    pub ranges: Vec<PortRange>,
    /// The `revision` this change was made from. Left out, it replaces
    /// whatever is there.
    #[serde(default)]
    pub revision: Option<i64>,
    /// A local IPv4 address. Left out, the server's default-route address.
    #[serde(default)]
    pub publish_address: Option<String>,
    /// What clients are given: an IP address or a hostname. Left out, the
    /// address ports are published on.
    #[serde(default)]
    pub public_address: Option<String>,
}

impl From<UpdatePublicPortPoolRequest> for PoolChange {
    fn from(request: UpdatePublicPortPoolRequest) -> Self {
        Self {
            ranges: request.ranges.into_iter().map(Into::into).collect(),
            revision: request.revision,
            publish_address: request.publish_address,
            public_address: request.public_address,
        }
    }
}
