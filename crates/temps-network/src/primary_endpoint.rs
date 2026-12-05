// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The stable primary endpoint of PostgreSQL HA clusters.
//!
//! Every member of a cluster listens on a port of its own (the block the
//! cluster was given: `base + 1`, `base + 2`, …), so no name and port pair
//! follows the primary, and an app that baked the primary's address in at
//! deploy time keeps writing to it after a switchover, when it is a read-only
//! standby (SQLSTATE 25006), until it is redeployed.
//!
//! Each node (the control plane and every worker) instead runs a small TCP
//! forwarder per cluster: it listens on one fixed port per cluster (the
//! cluster's block base, the monitor's port, so it is unique per cluster) on
//! the node's app-network gateway, and forwards every connection to the
//! member the control plane's role reconciler last saw as the writable
//! primary. Apps reach it as [`NODE_ENDPOINT_HOST`], which the node's own
//! container runtime maps to that gateway in `/etc/hosts`, so it needs no
//! cluster DNS.
//!
//! Where Docker runs in a VM (Docker Desktop, Colima) the gateway is not an
//! address of this host and the endpoints are not served: the node says so
//! once in its log, maps no name, and apps reach the members through the
//! hosts `POSTGRES_URL` lists after the endpoint.
//!
//! When the primary moves, or none is writable (a switchover or failover in
//! progress), the forwarder closes every connection it holds to the previous
//! member, so pools reconnect instead of writing to a demoted member; new
//! connections wait up to [`ForwarderSettings::no_primary_wait`] for a
//! primary. The forwarder speaks no PostgreSQL: TLS, authentication and
//! every byte pass through unchanged.
//!
//! Load: one task and two socket buffers per open database connection,
//! bounded by [`ForwarderSettings::max_connections`] for the whole node; a
//! connection over the bound is closed at once (and counted in the log)
//! rather than queued. Nothing here is on the HTTP request path.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, info, warn};

/// The host name apps use for their node's primary endpoints. The node's
/// container runtime maps it to the node's app-network gateway (or, where
/// Docker runs in a VM, to the Docker host gateway) in every app container's
/// `/etc/hosts`. `.internal` is reserved for private use, so it never
/// resolves anywhere else.
pub const NODE_ENDPOINT_HOST: &str = "temps-node.internal";

/// How long between attempts to bind a port that was taken or unavailable.
const BIND_RETRY: Duration = Duration::from_secs(10);

/// Where one cluster's connections go: the member that is the writable
/// primary, at an address this node can dial.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Upstream {
    /// The member's container name, for logs.
    pub member: String,
    /// The address this node dials: a host address and the member's
    /// published port, never a name only cluster DNS resolves.
    pub host: String,
    pub port: u16,
}

/// One cluster's endpoint as a node serves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrimaryEndpoint {
    pub service_id: i32,
    /// The fixed port the endpoint listens on, on every node.
    pub listen_port: u16,
    /// `None` while the cluster has no writable primary: connections wait
    /// for one, and none is forwarded to a member that is not primary.
    #[serde(default)]
    pub upstream: Option<Upstream>,
}

/// What the control plane knows about one cluster's primary, for both kinds
/// of node: they dial a member differently (the control plane reaches its
/// own members on loopback, a worker reaches them on the control plane's
/// private address).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterPrimary {
    pub listen_port: u16,
    pub control_plane: Option<Upstream>,
    pub workers: Option<Upstream>,
}

/// The control plane's table of cluster primaries, written by the role
/// reconciler and read by the control plane's own forwarder (a watch
/// channel) and by workers (a snapshot, through the node API).
pub struct PrimaryEndpointTable {
    clusters: Mutex<BTreeMap<i32, ClusterPrimary>>,
    control_plane: watch::Sender<Vec<PrimaryEndpoint>>,
    workers: watch::Sender<Vec<PrimaryEndpoint>>,
}

impl Default for PrimaryEndpointTable {
    fn default() -> Self {
        Self::new()
    }
}

impl PrimaryEndpointTable {
    pub fn new() -> Self {
        Self {
            clusters: Mutex::new(BTreeMap::new()),
            control_plane: watch::Sender::new(Vec::new()),
            workers: watch::Sender::new(Vec::new()),
        }
    }

    /// Record what the monitor last reported for `service_id`. Readers are
    /// woken only when something changed.
    pub fn set(&self, service_id: i32, cluster: ClusterPrimary) {
        let mut clusters = self.clusters.lock().unwrap_or_else(PoisonError::into_inner);
        if clusters.get(&service_id) == Some(&cluster) {
            return;
        }
        clusters.insert(service_id, cluster);
        self.publish(&clusters);
    }

    /// Forget a cluster (deleted, or its reconciler stopped): its endpoint
    /// stops listening on every node and its connections are closed.
    pub fn remove(&self, service_id: i32) {
        let mut clusters = self.clusters.lock().unwrap_or_else(PoisonError::into_inner);
        if clusters.remove(&service_id).is_some() {
            self.publish(&clusters);
        }
    }

    /// The control plane's view, followed as it changes.
    pub fn control_plane(&self) -> watch::Receiver<Vec<PrimaryEndpoint>> {
        self.control_plane.subscribe()
    }

    /// The workers' view now.
    pub fn workers(&self) -> Vec<PrimaryEndpoint> {
        self.workers.borrow().clone()
    }

    fn publish(&self, clusters: &BTreeMap<i32, ClusterPrimary>) {
        let view = |pick: fn(&ClusterPrimary) -> &Option<Upstream>| {
            clusters
                .iter()
                .map(|(service_id, cluster)| PrimaryEndpoint {
                    service_id: *service_id,
                    listen_port: cluster.listen_port,
                    upstream: pick(cluster).clone(),
                })
                .collect::<Vec<_>>()
        };
        let control_plane = view(|c| &c.control_plane);
        let workers = view(|c| &c.workers);
        self.control_plane.send_if_modified(|current| {
            let changed = *current != control_plane;
            *current = control_plane;
            changed
        });
        self.workers.send_if_modified(|current| {
            let changed = *current != workers;
            *current = workers;
            changed
        });
    }
}

/// The `ExtraHosts` entry mapping [`NODE_ENDPOINT_HOST`] to `address`.
pub fn extra_host(address: IpAddr) -> String {
    match address {
        IpAddr::V6(ip) => format!("{NODE_ENDPOINT_HOST}:[{ip}]"),
        IpAddr::V4(ip) => format!("{NODE_ENDPOINT_HOST}:{ip}"),
    }
}

/// Where this node's forwarder listens, published once it does, for the
/// container runtime to map [`NODE_ENDPOINT_HOST`]. Empty until then, and on
/// a node that cannot serve the endpoints: containers created meanwhile get
/// no mapping, and their `POSTGRES_URL` falls through to the members it also
/// lists.
#[derive(Debug, Clone, Default)]
pub struct NodeEndpointSlot(Arc<RwLock<Option<IpAddr>>>);

impl NodeEndpointSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn publish(&self, address: Option<IpAddr>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = address;
    }

    pub fn current(&self) -> Option<IpAddr> {
        *self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// The `ExtraHosts` entry new app containers get, if the forwarder runs.
    pub fn extra_host(&self) -> Option<String> {
        self.current().map(extra_host)
    }
}

#[derive(Debug, Error)]
pub enum PrimaryEndpointError {
    #[error("cannot listen for the primary endpoint on {address}: {reason}")]
    Bind { address: SocketAddr, reason: String },

    #[error("cannot inspect Docker network '{network}' for its gateway: {reason}")]
    InspectNetwork { network: String, reason: String },

    #[error("Docker network '{network}' has no gateway in its IPAM configuration")]
    NoGateway { network: String },

    #[error("Docker network '{network}' reports gateway '{gateway}', which is not an IP address")]
    InvalidGateway { network: String, gateway: String },

    #[error(
        "the gateway {gateway} of Docker network '{network}' is not an address of this host \
         (Docker runs in a VM or on another host), so containers cannot reach a listener here"
    )]
    GatewayNotLocal { network: String, gateway: IpAddr },
}

/// Whether the forwarder can listen on `gateway`, the app network's
/// gateway: on a Linux host it is one of the host's own addresses, and
/// listening there keeps the endpoint off every other interface. Where
/// Docker runs in a VM the gateway lives in the VM and cannot be bound.
pub fn check_listen_address(
    network: &str,
    gateway: IpAddr,
) -> Result<IpAddr, PrimaryEndpointError> {
    match std::net::TcpListener::bind((gateway, 0)) {
        Ok(_) => Ok(gateway),
        Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable => {
            Err(PrimaryEndpointError::GatewayNotLocal {
                network: network.to_string(),
                gateway,
            })
        }
        Err(error) => Err(PrimaryEndpointError::Bind {
            address: SocketAddr::new(gateway, 0),
            reason: error.to_string(),
        }),
    }
}

/// The gateway of Docker network `network`.
pub async fn app_network_gateway(
    docker: &bollard::Docker,
    network: &str,
) -> Result<IpAddr, PrimaryEndpointError> {
    let inspected = docker
        .inspect_network(
            network,
            None::<bollard::query_parameters::InspectNetworkOptions>,
        )
        .await
        .map_err(|error| PrimaryEndpointError::InspectNetwork {
            network: network.to_string(),
            reason: error.to_string(),
        })?;
    let gateway = inspected
        .ipam
        .and_then(|ipam| ipam.config)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|config| config.gateway)
        .find(|gateway| !gateway.is_empty())
        .ok_or_else(|| PrimaryEndpointError::NoGateway {
            network: network.to_string(),
        })?;
    gateway
        .parse()
        .map_err(|_| PrimaryEndpointError::InvalidGateway {
            network: network.to_string(),
            gateway,
        })
}

/// Run this node's forwarder for as long as the returned task lives: find
/// the gateway of Docker network `network` (retrying until Docker answers),
/// listen there, publish the address in `slot` for the container runtime,
/// and serve `endpoints`.
pub fn spawn_node_endpoints(
    docker: Arc<bollard::Docker>,
    network: String,
    slot: NodeEndpointSlot,
    endpoints: watch::Receiver<Vec<PrimaryEndpoint>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut delay = Duration::from_secs(1);
        let mut last_error = None;
        let listen = loop {
            let chosen = match app_network_gateway(&docker, &network).await {
                Ok(gateway) => check_listen_address(&network, gateway),
                Err(error) => Err(error),
            };
            match chosen {
                Ok(listen) => break listen,
                Err(error @ PrimaryEndpointError::GatewayNotLocal { .. }) => {
                    warn!(
                        error = %error,
                        "PostgreSQL HA primary endpoints are not served on this node: \
                         POSTGRES_PRIMARY_URL does not resolve in apps here, and POSTGRES_URL \
                         reaches the cluster members directly"
                    );
                    return;
                }
                Err(error) => {
                    let reason = error.to_string();
                    if last_error.as_ref() != Some(&reason) {
                        warn!(
                            network = %network,
                            error = %reason,
                            "PostgreSQL HA primary endpoints are not served on this node yet; \
                             retrying"
                        );
                        last_error = Some(reason);
                    }
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(60));
                }
            }
        };
        info!(
            network = %network,
            listen = %listen,
            hosts_entry = %extra_host(listen),
            "Serving PostgreSQL HA primary endpoints on this node"
        );
        slot.publish(Some(listen));
        let _clear = ClearSlotOnDrop(slot);
        manage(listen, endpoints, ForwarderSettings::default()).await;
    })
}

struct ClearSlotOnDrop(NodeEndpointSlot);

impl Drop for ClearSlotOnDrop {
    fn drop(&mut self) {
        self.0.publish(None);
    }
}

/// Bounds of one node's forwarder.
#[derive(Debug, Clone, Copy)]
pub struct ForwarderSettings {
    /// How long a connection to the primary may take to open.
    pub connect_timeout: Duration,
    /// How long a new connection waits for a writable primary before it is
    /// closed. Clients bound their own wait (`PGCONNECT_TIMEOUT`).
    pub no_primary_wait: Duration,
    /// Open database connections through this node's endpoints, all
    /// clusters together.
    pub max_connections: usize,
}

impl Default for ForwarderSettings {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(3),
            no_primary_wait: Duration::from_secs(5),
            max_connections: 1024,
        }
    }
}

/// A forwarder serving `endpoints` on `listen`, until dropped.
pub struct PrimaryEndpointServer {
    task: JoinHandle<()>,
}

impl PrimaryEndpointServer {
    pub fn spawn(
        listen: IpAddr,
        endpoints: watch::Receiver<Vec<PrimaryEndpoint>>,
        settings: ForwarderSettings,
    ) -> Self {
        Self {
            task: tokio::spawn(manage(listen, endpoints, settings)),
        }
    }
}

impl Drop for PrimaryEndpointServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One cluster's listener. Dropping it stops accepting and closes every
/// connection it forwards.
struct Listener {
    port: u16,
    upstream: watch::Sender<Option<Upstream>>,
    _accept: AbortOnDrop,
}

struct Limits {
    settings: ForwarderSettings,
    permits: Arc<Semaphore>,
    refused: AtomicU64,
}

async fn manage(
    listen: IpAddr,
    mut endpoints: watch::Receiver<Vec<PrimaryEndpoint>>,
    settings: ForwarderSettings,
) {
    let limits = Arc::new(Limits {
        settings,
        permits: Arc::new(Semaphore::new(settings.max_connections)),
        refused: AtomicU64::new(0),
    });
    let mut listeners: HashMap<i32, Listener> = HashMap::new();
    let mut bind_failures: HashMap<i32, String> = HashMap::new();
    loop {
        let wanted = endpoints.borrow_and_update().clone();
        reconcile_listeners(listen, &wanted, &mut listeners, &mut bind_failures, &limits);
        let retry = !bind_failures.is_empty();
        tokio::select! {
            changed = endpoints.changed() => {
                if changed.is_err() {
                    debug!("Primary endpoint table closed; stopping the forwarder");
                    return;
                }
            }
            () = tokio::time::sleep(BIND_RETRY), if retry => {}
        }
    }
}

fn reconcile_listeners(
    listen: IpAddr,
    wanted: &[PrimaryEndpoint],
    listeners: &mut HashMap<i32, Listener>,
    bind_failures: &mut HashMap<i32, String>,
    limits: &Arc<Limits>,
) {
    let wanted_ids: HashSet<i32> = wanted.iter().map(|e| e.service_id).collect();
    listeners.retain(|service_id, listener| {
        let keep = wanted
            .iter()
            .any(|e| e.service_id == *service_id && e.listen_port == listener.port);
        if !keep {
            info!(
                service_id,
                port = listener.port,
                "Closing the primary endpoint of a cluster this node no longer serves"
            );
        }
        keep
    });
    bind_failures.retain(|service_id, _| wanted_ids.contains(service_id));

    for endpoint in wanted {
        if let Some(listener) = listeners.get(&endpoint.service_id) {
            listener.upstream.send_if_modified(|current| {
                if *current == endpoint.upstream {
                    return false;
                }
                info!(
                    service_id = endpoint.service_id,
                    port = endpoint.listen_port,
                    from = current.as_ref().map_or("none", |u| u.member.as_str()),
                    to = endpoint.upstream.as_ref().map_or("none", |u| u.member.as_str()),
                    "Cluster primary changed; closing the endpoint's connections to the previous member"
                );
                *current = endpoint.upstream.clone();
                true
            });
            continue;
        }
        let address = SocketAddr::new(listen, endpoint.listen_port);
        match bind(address) {
            Ok(listener) => {
                let (upstream, receiver) = watch::channel(endpoint.upstream.clone());
                let accept = tokio::spawn(accept_loop(
                    listener,
                    endpoint.service_id,
                    receiver,
                    limits.clone(),
                ));
                listeners.insert(
                    endpoint.service_id,
                    Listener {
                        port: endpoint.listen_port,
                        upstream,
                        _accept: AbortOnDrop(accept),
                    },
                );
                if bind_failures.remove(&endpoint.service_id).is_some() {
                    info!(service_id = endpoint.service_id, %address, "Primary endpoint is listening again");
                } else {
                    info!(
                        service_id = endpoint.service_id,
                        %address,
                        primary = endpoint.upstream.as_ref().map_or("none", |u| u.member.as_str()),
                        "Primary endpoint listening"
                    );
                }
            }
            Err(error) => {
                let reason = error.to_string();
                if bind_failures.get(&endpoint.service_id) != Some(&reason) {
                    warn!(
                        service_id = endpoint.service_id,
                        error = %reason,
                        "Primary endpoint cannot listen; apps on this node reach the cluster's \
                         members directly until it can (retrying every {}s)",
                        BIND_RETRY.as_secs()
                    );
                }
                bind_failures.insert(endpoint.service_id, reason);
            }
        }
    }
}

fn bind(address: SocketAddr) -> Result<TcpListener, PrimaryEndpointError> {
    let failed = |error: std::io::Error| PrimaryEndpointError::Bind {
        address,
        reason: error.to_string(),
    };
    let listener = std::net::TcpListener::bind(address).map_err(failed)?;
    listener.set_nonblocking(true).map_err(failed)?;
    TcpListener::from_std(listener).map_err(failed)
}

async fn accept_loop(
    listener: TcpListener,
    service_id: i32,
    upstream: watch::Receiver<Option<Upstream>>,
    limits: Arc<Limits>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((client, peer)) => match limits.permits.clone().try_acquire_owned() {
                    Ok(permit) => {
                        connections.spawn(forward(client, peer, service_id, upstream.clone(), limits.settings, permit));
                    }
                    Err(_) => {
                        let refused = limits.refused.fetch_add(1, Ordering::Relaxed) + 1;
                        if refused.is_power_of_two() {
                            warn!(
                                service_id,
                                %peer,
                                refused_total = refused,
                                max_connections = limits.settings.max_connections,
                                "Primary endpoint is at its connection limit; closing a new connection"
                            );
                        }
                    }
                },
                Err(error) => {
                    // Out of file descriptors, most likely: back off rather
                    // than spin.
                    warn!(service_id, error = %error, "Primary endpoint could not accept a connection");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn forward(
    mut client: TcpStream,
    peer: SocketAddr,
    service_id: i32,
    mut upstream: watch::Receiver<Option<Upstream>>,
    settings: ForwarderSettings,
    _permit: OwnedSemaphorePermit,
) {
    let Some(target) = await_upstream(&mut upstream, settings.no_primary_wait).await else {
        debug!(service_id, %peer, "No writable primary; closing the new connection");
        return;
    };
    let connect = TcpStream::connect((target.host.as_str(), target.port));
    let mut server = match tokio::time::timeout(settings.connect_timeout, connect).await {
        Ok(Ok(server)) => server,
        Ok(Err(error)) => {
            warn!(
                service_id,
                member = %target.member,
                upstream = %format_args!("{}:{}", target.host, target.port),
                error = %error,
                "Primary endpoint could not reach the primary"
            );
            return;
        }
        Err(_) => {
            warn!(
                service_id,
                member = %target.member,
                upstream = %format_args!("{}:{}", target.host, target.port),
                timeout_secs = settings.connect_timeout.as_secs(),
                "Primary endpoint timed out reaching the primary"
            );
            return;
        }
    };
    let _ = client.set_nodelay(true);
    let _ = server.set_nodelay(true);
    tokio::select! {
        biased;
        () = moved_away(&mut upstream, &target) => {
            debug!(service_id, %peer, member = %target.member, "Closed a connection to a member that is no longer primary");
        }
        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
    }
}

/// The current upstream, waiting up to `wait` for one.
async fn await_upstream(
    upstream: &mut watch::Receiver<Option<Upstream>>,
    wait: Duration,
) -> Option<Upstream> {
    tokio::time::timeout(wait, async {
        loop {
            if let Some(current) = upstream.borrow_and_update().clone() {
                return Some(current);
            }
            if upstream.changed().await.is_err() {
                return None;
            }
        }
    })
    .await
    .ok()
    .flatten()
}

/// Resolves once the endpoint stops pointing at `target`, or is removed.
async fn moved_away(upstream: &mut watch::Receiver<Option<Upstream>>, target: &Upstream) {
    loop {
        if upstream.borrow_and_update().as_ref() != Some(target) {
            return;
        }
        if upstream.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
