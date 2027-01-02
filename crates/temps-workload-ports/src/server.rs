// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One server as public ports see it: whether it opens any, which, and where.

use std::net::Ipv4Addr;

use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use temps_core::docker_socket_grant::CONTROL_PLANE_NODE_NAME;
use temps_core::public_ports::{PublicPortsHost, PUBLIC_PORTS_ENV};
use temps_entities::public_port_pools::{self, PoolRange};
use temps_entities::{node_public_ingress, nodes};
use temps_host_policy::{
    HostCapability, HostPolicyAdvertisement, LocalHostPolicy, HOST_POLICY_CHANGE_INSTRUCTIONS,
};

use crate::error::PublicPortError;
use crate::pool;

/// Why a server opens no ports. In this order: the first that applies is the
/// one worth fixing first.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServerRefusal {
    #[error(
        "public ports are turned off on the control plane. Set {PUBLIC_PORTS_ENV}=true where \
         `temps serve` starts, and restart it"
    )]
    OffOnControlPlane,
    #[error(
        "public ports are turned off on this server. Set {PUBLIC_PORTS_ENV}=true where `temps \
         agent` starts on it, and restart the agent"
    )]
    OffOnWorker,
    #[error(
        "its agent does not report whether it can open ports. Update the agent, then set \
         {PUBLIC_PORTS_ENV}=true where it starts"
    )]
    NotReported,
    #[error("it runs no projects: it is reserved for builds, or only passes web traffic on")]
    NoWorkloads,
    #[error("its host policy denies `public_ports`. {HOST_POLICY_CHANGE_INSTRUCTIONS}")]
    DeniedByHostPolicy,
    #[error("no ports are open for projects on it. An administrator can open some")]
    NoPool,
    #[error(
        "Temps cannot tell which of its addresses to publish on. An administrator can set one \
         with its pool"
    )]
    NoAddress,
}

impl ServerRefusal {
    /// The stable code clients branch on.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::OffOnControlPlane | Self::OffOnWorker | Self::NotReported => "turned_off",
            Self::NoWorkloads => "no_workloads",
            Self::DeniedByHostPolicy => "denied_by_host_policy",
            Self::NoPool => "no_pool",
            Self::NoAddress => "no_address",
        }
    }

    /// Whether an administrator can fix it in the console.
    pub const fn fixed_in_console(&self) -> bool {
        matches!(self, Self::NoPool | Self::NoAddress)
    }
}

#[derive(Debug, Clone)]
pub struct Server {
    /// `None` is the control plane.
    pub node_id: Option<i32>,
    pub name: String,
    /// The gate and the facts this server reported; `None` from an agent that
    /// predates the feature.
    pub host: Option<PublicPortsHost>,
    pub denied_by_policy: bool,
    /// Whether projects are ever placed on it.
    pub runs_workloads: bool,
    pub ranges: Vec<PoolRange>,
    /// What the pool sets, when it sets one.
    pub configured_publish_address: Option<String>,
    pub configured_public_address: Option<String>,
    /// Which version of the pool this is: it changes with every save. `0`
    /// while none was ever saved.
    pub pool_revision: i64,
    /// Ports in use by Temps on this server besides the ones reserved
    /// everywhere, with what uses them.
    pub own_ports: Vec<(u16, String)>,
}

impl Server {
    /// Why this server publishes nothing at all, pool or not.
    fn closed(&self) -> Option<ServerRefusal> {
        if !self.runs_workloads {
            return Some(ServerRefusal::NoWorkloads);
        }
        match &self.host {
            None => Some(ServerRefusal::NotReported),
            Some(host) if !host.enabled => Some(if self.node_id.is_none() {
                ServerRefusal::OffOnControlPlane
            } else {
                ServerRefusal::OffOnWorker
            }),
            Some(_) if self.denied_by_policy => Some(ServerRefusal::DeniedByHostPolicy),
            Some(_) => None,
        }
    }

    /// Why a port that is already claimed here cannot be published.
    /// `control_plane_on` is the control plane's own gate, which turns the
    /// whole feature on.
    pub fn refuses_publishing(&self, control_plane_on: bool) -> Option<ServerRefusal> {
        if !control_plane_on {
            return Some(ServerRefusal::OffOnControlPlane);
        }
        self.closed().or_else(|| {
            self.publish_address()
                .is_none()
                .then_some(ServerRefusal::NoAddress)
        })
    }

    /// Why no port can be claimed here.
    pub fn refuses_claims(&self, control_plane_on: bool) -> Option<ServerRefusal> {
        if !control_plane_on {
            return Some(ServerRefusal::OffOnControlPlane);
        }
        self.closed()
            .or_else(|| self.ranges.is_empty().then_some(ServerRefusal::NoPool))
            .or_else(|| self.refuses_publishing(control_plane_on))
    }

    /// The local address ports are bound on.
    pub fn publish_address(&self) -> Option<Ipv4Addr> {
        match &self.configured_publish_address {
            // Stored by this crate, so it parses; one that does not is no
            // address rather than a guess.
            Some(configured) => pool::parse_publish_address(configured).ok(),
            None => self.host.as_ref().and_then(|host| host.address),
        }
    }

    /// What clients are told to dial.
    pub fn public_address(&self) -> Option<String> {
        self.configured_public_address
            .clone()
            .or_else(|| self.publish_address().map(|address| address.to_string()))
    }

    /// `public address:port`, or only the port when no address is known.
    pub fn address_of(&self, port: i32) -> String {
        match self.public_address() {
            Some(address) if address.contains(':') => format!("[{address}]:{port}"),
            Some(address) => format!("{address}:{port}"),
            None => format!(":{port}"),
        }
    }

    pub fn ephemeral(&self) -> (u16, u16) {
        self.host
            .as_ref()
            .map_or(temps_core::public_ports::DEFAULT_EPHEMERAL_RANGE, |host| {
                host.ephemeral
            })
    }

    /// The console page where an administrator opens ports on it.
    pub fn setup_path(&self) -> String {
        format!(
            "/settings/nodes/{}/networking#public-ports",
            self.node_id.unwrap_or_default()
        )
    }
}

/// This process's own facts, which are not in the database.
#[derive(Debug, Clone)]
pub struct ControlPlane {
    pub host: PublicPortsHost,
    pub policy: LocalHostPolicy,
}

/// Whether workloads ever run on a node: not on an edge, and not on a server
/// reserved for builds.
fn runs_workloads(node: &nodes::Model) -> bool {
    let role = node
        .labels
        .get("temps.sh/role")
        .and_then(|role| role.as_str());
    !temps_core::node_labels::is_edge_node(&node.role, &node.labels) && role != Some("builder")
}

fn revision(pool: Option<&public_port_pools::Model>) -> i64 {
    pool.map_or(0, |pool| pool.updated_at.timestamp_micros())
}

fn control_plane_server(
    control_plane: &ControlPlane,
    pool: Option<public_port_pools::Model>,
) -> Server {
    Server {
        node_id: None,
        name: CONTROL_PLANE_NODE_NAME.to_string(),
        host: Some(control_plane.host.clone()),
        denied_by_policy: control_plane.policy.denies(HostCapability::PublicPorts),
        runs_workloads: true,
        pool_revision: revision(pool.as_ref()),
        own_ports: Vec::new(),
        ranges: pool
            .as_ref()
            .map(|pool| pool.ranges.0.clone())
            .unwrap_or_default(),
        configured_publish_address: pool.as_ref().and_then(|pool| pool.publish_address.clone()),
        configured_public_address: pool.and_then(|pool| pool.public_address),
    }
}

fn worker_server(
    node: nodes::Model,
    pool: Option<public_port_pools::Model>,
    ingress: Option<&node_public_ingress::Model>,
) -> Server {
    let mut own_ports = Vec::new();
    // `https://10.0.0.4:3100`: the agent's own API.
    if let Some(port) = node
        .address
        .rsplit_once(':')
        .and_then(|(_, port)| port.trim_end_matches('/').parse().ok())
    {
        own_ports.push((port, "this server's Temps agent".to_string()));
    }
    for port in ingress
        .into_iter()
        .flat_map(|ingress| [ingress.http_port, ingress.https_port])
    {
        if let Ok(port) = u16::try_from(port) {
            own_ports.push((port, "this server's proxy".to_string()));
        }
    }
    Server {
        runs_workloads: runs_workloads(&node),
        pool_revision: revision(pool.as_ref()),
        node_id: Some(node.id),
        name: node.name,
        host: PublicPortsHost::from_capacity(&node.capacity),
        denied_by_policy: node
            .capacity
            .get(temps_host_policy::NODE_CAPACITY_KEY)
            .and_then(HostPolicyAdvertisement::from_reported)
            .is_some_and(|policy| policy.denies(HostCapability::PublicPorts)),
        own_ports,
        ranges: pool
            .as_ref()
            .map(|pool| pool.ranges.0.clone())
            .unwrap_or_default(),
        configured_publish_address: pool.as_ref().and_then(|pool| pool.publish_address.clone()),
        configured_public_address: pool.and_then(|pool| pool.public_address),
    }
}

/// The row filter for one server, where `None` is the control plane.
pub(crate) fn on_server<C: ColumnTrait>(column: C, node_id: Option<i32>) -> sea_orm::Condition {
    sea_orm::Condition::all().add(match node_id {
        Some(node_id) => column.eq(node_id),
        None => column.is_null(),
    })
}

/// One server, as it is now.
pub async fn load<C: ConnectionTrait>(
    conn: &C,
    control_plane: &ControlPlane,
    node_id: Option<i32>,
) -> Result<Server, PublicPortError> {
    let pool = public_port_pools::Entity::find()
        .filter(on_server(public_port_pools::Column::NodeId, node_id))
        .one(conn)
        .await
        .map_err(PublicPortError::db("reading a server's port pool"))?;
    let Some(node_id) = node_id else {
        return Ok(control_plane_server(control_plane, pool));
    };
    let node = nodes::Entity::find_by_id(node_id)
        .one(conn)
        .await
        .map_err(PublicPortError::db("reading the server of a port pool"))?
        .ok_or(PublicPortError::ServerNotFound { node_id })?;
    let ingress = node_public_ingress::Entity::find_by_id(node_id)
        .one(conn)
        .await
        .map_err(PublicPortError::db("reading a server's ingress ports"))?;
    Ok(worker_server(node, pool, ingress.as_ref()))
}

/// Every server that runs workloads, the control plane first, then by name.
pub async fn load_all<C: ConnectionTrait>(
    conn: &C,
    control_plane: &ControlPlane,
) -> Result<Vec<Server>, PublicPortError> {
    let mut pools = public_port_pools::Entity::find()
        .all(conn)
        .await
        .map_err(PublicPortError::db("reading the port pools"))?;
    let mut take = |node_id: Option<i32>| {
        pools
            .iter()
            .position(|pool| pool.node_id == node_id)
            .map(|index| pools.swap_remove(index))
    };
    let mut servers = vec![control_plane_server(control_plane, take(None))];
    let ingress = node_public_ingress::Entity::find()
        .all(conn)
        .await
        .map_err(PublicPortError::db("reading the servers' ingress ports"))?;
    let mut workers: Vec<_> = nodes::Entity::find()
        .all(conn)
        .await
        .map_err(PublicPortError::db("reading the servers of the port pools"))?
        .into_iter()
        .filter(runs_workloads)
        .map(|node| {
            let pool = take(Some(node.id));
            let ingress = ingress.iter().find(|row| row.node_id == node.id);
            worker_server(node, pool, ingress)
        })
        .collect();
    workers.sort_by(|a, b| a.name.cmp(&b.name));
    servers.extend(workers);
    Ok(servers)
}
