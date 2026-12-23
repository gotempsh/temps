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
//! once in its log and maps no name. The control plane names the endpoint
//! in apps' variables only while every node that runs apps serves it
//! ([`PrimaryEndpointTable::served_everywhere`]); otherwise the variables
//! name the members, as they did before the endpoint existed.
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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, info, warn};

pub mod host_access;

/// The host name apps use for their node's primary endpoints. The node's
/// container runtime maps it to the node's app-network gateway in every app
/// container's `/etc/hosts`. `.internal` is reserved for private use, so it
/// never resolves anywhere else.
pub const NODE_ENDPOINT_HOST: &str = "temps-node.internal";

/// How long between attempts to bind a port that was taken or unavailable.
const BIND_RETRY: Duration = Duration::from_secs(10);

/// How long after its last read a worker still counts as serving the
/// endpoints. Workers read every 2 s once they serve them.
pub const WORKER_SERVING_FRESHNESS: Duration = Duration::from_secs(30);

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
    /// Clusters whose reconciler runs but whose monitor has not answered
    /// yet: workers keep what they last had for them.
    pending: Mutex<BTreeSet<i32>>,
    /// Set once the reconcilers of every cluster that existed at startup
    /// were started: before that, a cluster missing from the table may only
    /// not be loaded yet, so workers change nothing.
    loaded: AtomicBool,
    control_plane: watch::Sender<Vec<PrimaryEndpoint>>,
    workers: watch::Sender<Vec<PrimaryEndpoint>>,
    /// The control plane's own endpoint, when it runs apps.
    control_plane_slot: Mutex<Option<NodeEndpointSlot>>,
    /// When each worker last read the endpoints, and the ports it listened
    /// on then. A worker reads them only while its forwarder runs.
    serving_workers: Mutex<HashMap<i32, (Instant, BTreeSet<u16>)>>,
    /// The control plane enforces network policy: its endpoints are closed,
    /// since a connection forwarded from the host would bypass the policy
    /// of the app that opened it.
    control_plane_enforced: AtomicBool,
}

/// What a worker reads: the endpoints, and which clusters it must leave as
/// they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerEndpoints {
    /// `false` until the control plane has started every cluster's
    /// reconciler since it started: the worker changes nothing meanwhile.
    pub loaded: bool,
    pub endpoints: Vec<PrimaryEndpoint>,
    /// Clusters whose primary is not known yet (their monitor has not
    /// answered since the control plane started): the worker keeps the
    /// endpoint it has for each.
    #[serde(default)]
    pub pending: Vec<i32>,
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
            pending: Mutex::new(BTreeSet::new()),
            loaded: AtomicBool::new(false),
            control_plane: watch::Sender::new(Vec::new()),
            workers: watch::Sender::new(Vec::new()),
            control_plane_slot: Mutex::new(None),
            serving_workers: Mutex::new(HashMap::new()),
            control_plane_enforced: AtomicBool::new(false),
        }
    }

    /// The control plane's network policy mode changed. While it enforces
    /// policy its endpoints serve nothing (their connections are closed),
    /// and apps get the members' addresses, which the policy governs.
    pub fn set_control_plane_policy_enforced(&self, enforced: bool) {
        if self.control_plane_enforced.swap(enforced, Ordering::AcqRel) != enforced {
            let clusters = self.clusters.lock().unwrap_or_else(PoisonError::into_inner);
            self.publish(&clusters);
        }
    }

    /// Worker `node_id` does not serve the endpoints now (it enforces
    /// network policy, or a port failed to bind).
    pub fn worker_stops_serving(&self, node_id: i32) {
        self.serving_workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&node_id);
    }

    /// A cluster's reconciler started: until its monitor answers, workers
    /// keep the endpoint they have for it.
    pub fn expect(&self, service_id: i32) {
        let clusters = self.clusters.lock().unwrap_or_else(PoisonError::into_inner);
        if !clusters.contains_key(&service_id) {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(service_id);
        }
    }

    /// Every cluster that existed at startup has its reconciler: a cluster
    /// that is neither in the table nor pending is gone.
    pub fn mark_loaded(&self) {
        self.loaded.store(true, Ordering::Release);
    }

    /// Record what the monitor last reported for `service_id`. Readers are
    /// woken only when something changed.
    pub fn set(&self, service_id: i32, cluster: ClusterPrimary) {
        let mut clusters = self.clusters.lock().unwrap_or_else(PoisonError::into_inner);
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&service_id);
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
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&service_id);
        if clusters.remove(&service_id).is_some() {
            self.publish(&clusters);
        }
    }

    /// The control plane's view, followed as it changes.
    pub fn control_plane(&self) -> watch::Receiver<Vec<PrimaryEndpoint>> {
        self.control_plane.subscribe()
    }

    /// The workers' view now. Read under the lock [`Self::set`] holds, so a
    /// cluster leaving `pending` is in `endpoints` of the same answer: a
    /// worker keeps its target only for a cluster that is pending.
    pub fn workers(&self) -> WorkerEndpoints {
        let _clusters = self.clusters.lock().unwrap_or_else(PoisonError::into_inner);
        WorkerEndpoints {
            loaded: self.loaded.load(Ordering::Acquire),
            endpoints: self.workers.borrow().clone(),
            pending: self
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .copied()
                .collect(),
        }
    }

    /// The control plane runs apps, and serves the endpoints for them
    /// through `slot`.
    pub fn serve_control_plane(&self, slot: NodeEndpointSlot) {
        *self
            .control_plane_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(slot);
    }

    /// Worker `node_id` read the endpoints, listening on `ports`. A worker
    /// reads them only while its forwarder runs.
    pub fn worker_serves(&self, node_id: i32, ports: impl IntoIterator<Item = u16>) {
        self.serving_workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(node_id, (Instant::now(), ports.into_iter().collect()));
    }

    /// Whether the endpoint on `port` is served now by every node that runs
    /// apps: the control plane, if it runs apps, and each of `workers`, all
    /// listening on that port. Apps get the endpoint in their variables only
    /// then, since a node that does not listen on it (Docker in a VM, an
    /// agent older than the endpoints, a node still starting or not yet told
    /// about the cluster, a port another process holds, network policy
    /// enforced) gives its containers no endpoint to reach.
    pub fn served_everywhere(&self, workers: &[i32], port: u16) -> bool {
        let control_plane = self
            .control_plane_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_none_or(|slot| {
                slot.listens_on(port) && !self.control_plane_enforced.load(Ordering::Acquire)
            });
        if !control_plane {
            return false;
        }
        let serving = self
            .serving_workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        workers.iter().all(|node_id| {
            serving.get(node_id).is_some_and(|(seen, ports)| {
                seen.elapsed() <= WORKER_SERVING_FRESHNESS && ports.contains(&port)
            })
        })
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
        let control_plane = if self.control_plane_enforced.load(Ordering::Acquire) {
            Vec::new()
        } else {
            view(|c| &c.control_plane)
        };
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

/// Whether this node serves the primary endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointState {
    /// The node is still finding its app network's gateway.
    Pending,
    /// The forwarder listens on this address.
    Served(IpAddr),
    /// The node cannot serve them (Docker in a VM), or stopped.
    NotServed,
}

/// Where this node's forwarder listens, for the container runtime to map
/// [`NODE_ENDPOINT_HOST`]. A container created while the node is still
/// starting waits for it ([`Self::settled`]), so it never misses the name
/// its variables use.
#[derive(Debug, Clone)]
pub struct NodeEndpointSlot {
    state: watch::Sender<EndpointState>,
    /// The ports the forwarder listens on now. A cluster whose port another
    /// process holds, or that the node was not told about yet, is not
    /// among them, so apps must not be given its endpoint.
    listening: Arc<Mutex<BTreeSet<u16>>>,
    /// Ports the forwarder listens on that a container on the app network
    /// could not connect to (a host firewall drops them; see
    /// [`host_access`]). They are not reported as served, so apps are given
    /// the members' addresses instead of waiting out a connect timeout on
    /// every new connection.
    unreachable: Arc<Mutex<BTreeSet<u16>>>,
    /// Whether this node enforces network policy now. A connection the
    /// forwarder opens from the host would not be checked against the app's
    /// policy, so while this holds the forwarder serves nothing, whatever
    /// endpoints it was last given.
    policy_enforced: watch::Sender<bool>,
    /// The value of `policy_enforced` the forwarder has carried out: for
    /// `true`, its listeners have stopped and every connection through them
    /// has finished.
    policy_applied: watch::Sender<bool>,
}

impl Default for NodeEndpointSlot {
    fn default() -> Self {
        Self {
            state: watch::Sender::new(EndpointState::Pending),
            listening: Arc::new(Mutex::new(BTreeSet::new())),
            unreachable: Arc::new(Mutex::new(BTreeSet::new())),
            policy_enforced: watch::Sender::new(false),
            policy_applied: watch::Sender::new(false),
        }
    }
}

/// How long a container create waits for a starting node to find out
/// whether it serves the endpoints.
pub const SLOT_SETTLE_WAIT: Duration = Duration::from_secs(10);

impl NodeEndpointSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn publish(&self, state: EndpointState) {
        self.state.send_replace(state);
    }

    pub fn state(&self) -> EndpointState {
        *self.state.borrow()
    }

    /// Record whether this node enforces network policy: while it does,
    /// the forwarder closes every endpoint and the connections through it.
    pub fn set_policy_enforced(&self, enforced: bool) {
        self.policy_enforced.send_if_modified(|current| {
            let changed = *current != enforced;
            *current = enforced;
            changed
        });
    }

    /// Whether this node enforces network policy, as last recorded.
    pub fn policy_enforced(&self) -> bool {
        *self.policy_enforced.borrow()
    }

    /// Wait up to `max_wait` until the forwarder has carried out
    /// [`Self::set_policy_enforced`]`(true)`: it accepts nothing and every
    /// connection it forwarded has finished. True once it has, or at once
    /// where no forwarder serves; false on timeout.
    pub async fn wait_closed(&self, max_wait: Duration) -> bool {
        let mut applied = self.policy_applied.subscribe();
        let mut state = self.state.subscribe();
        tokio::time::timeout(max_wait, async {
            loop {
                let serving = matches!(*state.borrow_and_update(), EndpointState::Served(_));
                if !serving || *applied.borrow_and_update() {
                    return;
                }
                tokio::select! {
                    changed = applied.changed() => if changed.is_err() { return },
                    changed = state.changed() => if changed.is_err() { return },
                }
            }
        })
        .await
        .is_ok()
    }

    /// The ports this node serves its endpoints on now: those the forwarder
    /// listens on, less any containers were found unable to reach.
    pub fn listening_ports(&self) -> Vec<u16> {
        let unreachable = self.unreachable_ports();
        self.bound_ports()
            .into_iter()
            .filter(|port| !unreachable.contains(port))
            .collect()
    }

    /// Every port the forwarder listens on, reachable or not: what the host
    /// firewall must let containers through to.
    pub fn bound_ports(&self) -> Vec<u16> {
        self.listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .copied()
            .collect()
    }

    /// Whether this node serves the endpoint on `port` now.
    pub fn listens_on(&self, port: u16) -> bool {
        self.current().is_some() && self.listening_ports().contains(&port)
    }

    /// Record the ports containers could not reach on the last probe.
    pub fn set_unreachable(&self, ports: impl IntoIterator<Item = u16>) {
        *self
            .unreachable
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ports.into_iter().collect();
    }

    /// The ports containers could not reach on the last probe.
    pub fn unreachable_ports(&self) -> BTreeSet<u16> {
        self.unreachable
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_listening(&self, ports: impl IntoIterator<Item = u16>) {
        *self
            .listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ports.into_iter().collect();
    }

    /// The address the forwarder listens on, if it does.
    pub fn current(&self) -> Option<IpAddr> {
        match self.state() {
            EndpointState::Served(address) => Some(address),
            EndpointState::Pending | EndpointState::NotServed => None,
        }
    }

    /// The state once the node knows whether it serves the endpoints, or
    /// `Pending` after `max_wait`.
    pub async fn settled(&self, max_wait: Duration) -> EndpointState {
        let mut receiver = self.state.subscribe();
        let settled = tokio::time::timeout(
            max_wait,
            receiver.wait_for(|state| *state != EndpointState::Pending),
        )
        .await;
        match settled {
            Ok(Ok(state)) => *state,
            Ok(Err(_)) | Err(_) => self.state(),
        }
    }

    /// The `ExtraHosts` entry a new app container gets: waits up to
    /// [`SLOT_SETTLE_WAIT`] for a starting node, and is `None` where the
    /// node does not serve the endpoints.
    pub async fn extra_host(&self) -> Option<String> {
        match self.settled(SLOT_SETTLE_WAIT).await {
            EndpointState::Served(address) => Some(extra_host(address)),
            EndpointState::Pending | EndpointState::NotServed => None,
        }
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

    #[error("Docker network '{network}' uses the '{driver}' driver, not a bridge the host firewall can name")]
    NotABridge { network: String, driver: String },

    #[error(
        "Docker network '{network}' names no bridge interface (no id and no bridge name option)"
    )]
    NoBridgeInterface { network: String },

    #[error("Docker network '{network}' cannot be described for the host firewall: {reason}")]
    InvalidBridge { network: String, reason: String },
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
///
/// Beside it, [`host_access::keep_reachable`] keeps the host firewall open
/// from the app network to every port it listens on, under
/// `firewall_owner` (an endpoints owner), and checks from inside a
/// container that they are reachable.
pub fn spawn_node_endpoints(
    docker: Arc<bollard::Docker>,
    network: String,
    slot: NodeEndpointSlot,
    endpoints: watch::Receiver<Vec<PrimaryEndpoint>>,
    firewall_owner: crate::resolver_access::ResolverAccessOwner,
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
                        "PostgreSQL HA primary endpoints are not served on this node, so apps' \
                         POSTGRES_PRIMARY_URL and POSTGRES_URL name the cluster members directly"
                    );
                    slot.publish(EndpointState::NotServed);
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
        slot.publish(EndpointState::Served(listen));
        let _clear = ClearSlotOnDrop(slot.clone());
        let access = tokio::spawn(host_access::keep_reachable(
            docker.clone(),
            network.clone(),
            firewall_owner,
            slot.clone(),
        ));
        let _access = AbortOnDrop(access);
        manage(listen, endpoints, ForwarderSettings::default(), Some(slot)).await;
    })
}

struct ClearSlotOnDrop(NodeEndpointSlot);

impl Drop for ClearSlotOnDrop {
    fn drop(&mut self) {
        self.0.publish(EndpointState::NotServed);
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
            task: tokio::spawn(manage(listen, endpoints, settings, None)),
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
    /// Tells the accept loop to stop and finish every connection.
    stop: watch::Sender<bool>,
    accept: AbortOnDrop,
}

impl Listener {
    /// Stop accepting, and return once every connection it forwarded has
    /// finished.
    async fn close(mut self) {
        self.stop.send_replace(true);
        let handle = &mut self.accept.0;
        if let Err(error) = handle.await {
            if !error.is_cancelled() {
                warn!(port = self.port, error = %error, "Primary endpoint listener ended abnormally");
            }
        }
    }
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
    slot: Option<NodeEndpointSlot>,
) {
    let limits = Arc::new(Limits {
        settings,
        permits: Arc::new(Semaphore::new(settings.max_connections)),
        refused: AtomicU64::new(0),
    });
    let mut listeners: HashMap<i32, Listener> = HashMap::new();
    let mut bind_failures: HashMap<i32, String> = HashMap::new();
    let mut enforced = slot.as_ref().map(|slot| slot.policy_enforced.subscribe());
    loop {
        let given = endpoints.borrow_and_update().clone();
        let policy_enforced = enforced
            .as_mut()
            .is_some_and(|enforced| *enforced.borrow_and_update());
        if policy_enforced {
            for (_, listener) in listeners.drain() {
                listener.close().await;
            }
            bind_failures.clear();
        } else {
            reconcile_listeners(listen, &given, &mut listeners, &mut bind_failures, &limits);
        }
        let retry = !bind_failures.is_empty();
        if let Some(slot) = &slot {
            slot.set_listening(listeners.values().map(|listener| listener.port));
            slot.policy_applied.send_replace(policy_enforced);
        }
        tokio::select! {
            changed = endpoints.changed() => {
                if changed.is_err() {
                    debug!("Primary endpoint table closed; stopping the forwarder");
                    return;
                }
            }
            Some(Ok(())) = async {
                match enforced.as_mut() {
                    Some(enforced) => Some(enforced.changed().await),
                    None => None,
                }
            } => {}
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
                let (stop, stopped) = watch::channel(false);
                let accept = tokio::spawn(accept_loop(
                    listener,
                    endpoint.service_id,
                    receiver,
                    stopped,
                    limits.clone(),
                ));
                listeners.insert(
                    endpoint.service_id,
                    Listener {
                        port: endpoint.listen_port,
                        upstream,
                        stop,
                        accept: AbortOnDrop(accept),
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
    mut stop: watch::Receiver<bool>,
    limits: Arc<Limits>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            // Only `close` sends, and only `true`; a closed channel (the
            // listener dropped) aborts this task instead.
            Ok(()) = stop.changed() => {
                drop(listener);
                connections.shutdown().await;
                return;
            }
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
