// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Control-plane participation in the multi-host overlay.
//!
//! The control plane is deliberately not a schedulable `nodes` row. Its
//! allocation lives in `network_config` and this module reconciles the same
//! kernel/Docker primitives workers use. Both server startup and the operator
//! CLI call the same idempotent entry point.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bollard::Docker;
use ipnet::Ipv4Net;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, Statement, TransactionTrait,
};
use temps_entities::network_config;
use thiserror::Error;
use tracing::{error, info, warn};

use crate::allocator::{
    AllocatorError, ControlPlaneReservation, NodeAllocPersisted, PostgresAllocator,
};
use crate::overlay_routes::RouteSweep;
use crate::{NetworkConfig, NetworkError, NetworkManager, NodeAlloc, Peer, Transport};

const PEER_RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
/// Every reconcile tick gives containers newly attached to the overlay their
/// routes (one container listing, nothing spawned when there are none). A
/// container that starts gets them at once from
/// [`crate::overlay_route_events`], which also refreshes every container
/// when the peers change and otherwise every this many ticks (30 s), the
/// fallback for a missed start: each refresh spawns a process per
/// overlay-attached container.
const ROUTE_SWEEP_EVERY_TICKS: u32 = 6;

/// Why the last attempt to bring up this process's control-plane overlay
/// failed, if it did. Set by whoever drives [`setup`] in the background (the
/// server's watcher) so status endpoints in the same process can show the
/// operator the actual error instead of "check the logs".
static LAST_SETUP_FAILURE: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Record the outcome of a background [`setup`]: `None` on success.
pub fn record_setup_failure(failure: Option<String>) {
    if let Ok(mut slot) = LAST_SETUP_FAILURE.write() {
        *slot = failure;
    }
}

/// The last recorded background [`setup`] failure in this process.
pub fn last_setup_failure() -> Option<String> {
    LAST_SETUP_FAILURE.read().ok().and_then(|slot| slot.clone())
}

/// When the cluster network settings last changed (`network_config.updated_at`),
/// so a setup parked on a configuration error can retry once they do.
pub async fn network_config_revision(
    db: &DatabaseConnection,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, sea_orm::DbErr> {
    Ok(network_config::Entity::find_by_id(1)
        .one(db)
        .await?
        .map(|cfg| cfg.updated_at))
}
// "TEMPSNET" as a stable signed 64-bit PostgreSQL advisory-lock key.
const CONTROL_PLANE_SETUP_LOCK_KEY: i64 = 0x5445_4D50_534E_4554;

#[derive(Debug, Error)]
pub enum ControlPlaneSetupError {
    #[error("control-plane underlay address {value:?} is invalid: {reason}")]
    InvalidUnderlayAddress { value: String, reason: String },
    #[error("VXLAN requires a private underlay address; {address} is publicly routable")]
    PublicUnderlayAddress { address: IpAddr },
    #[error("control-plane overlay allocation failed: {0}")]
    Allocation(#[from] AllocatorError),
    #[error("control-plane overlay network failed: {0}")]
    Network(#[from] NetworkError),
    #[error("network_config singleton row is missing")]
    MissingNetworkConfig,
    #[error("network_config transport {value:?} is unsupported")]
    InvalidTransport { value: String },
    #[error("network_config contains an invalid VXLAN value: {reason}")]
    InvalidVxlanConfig { reason: String },
    #[error("database error while loading network_config: {0}")]
    Database(#[from] sea_orm::DbErr),
    #[error("WireGuard mesh: {0}")]
    Mesh(#[from] crate::mesh::MeshError),
    #[error("WireGuard mesh interface: {0}")]
    WireGuard(#[from] temps_wireguard::WireGuardError),
    #[error("the WireGuard mesh is enabled but no data directory was given for its key")]
    MeshKeyDirMissing,
}

#[derive(Clone)]
pub struct ControlPlaneOverlay {
    pub alloc: NodeAlloc,
    pub config: NetworkConfig,
    manager: NetworkManager,
    docker: Docker,
    /// The control plane's end of the managed WireGuard mesh, when that is
    /// the underlay; the reconciler keeps its peers in step with the cluster.
    mesh: Option<MeshEnd>,
    /// Where the mesh key is, while the mesh is off: the reconciler takes back
    /// what was opened for the mesh until that worked.
    mesh_off_key_dir: Option<PathBuf>,
}

/// What the control plane needs to (re)create its mesh interface.
#[derive(Clone)]
struct MeshEnd {
    interface: temps_wireguard::mesh::MeshInterface,
    key: temps_wireguard::mesh::MeshKey,
    /// Where workers dial this end; published once setup succeeds. `None`
    /// when nobody can dial it (no reachable address configured): it dials
    /// the nodes that publish an endpoint instead.
    endpoint: Option<SocketAddr>,
    /// The pool it was built for: a change means setup must run again.
    settings: crate::mesh::MeshSettings,
    vxlan_port: u16,
}

impl MeshEnd {
    /// `relay`: the control plane is the mesh hub (ADR 048 D4).
    fn lockdown(&self, relay: bool) -> crate::mesh::MeshLockdown {
        crate::mesh::MeshLockdown {
            vxlan_port: self.vxlan_port,
            mesh: self.settings.cidr,
            node_api_port: Some(self.settings.node_api_port),
            agent_api: None,
            relay,
        }
    }
}

/// Whether the control plane is the mesh hub. A read failure keeps it from
/// relaying: forwarding is only ever opened on a positive answer.
async fn is_hub(db: &DatabaseConnection) -> bool {
    match crate::mesh_links::load_hub(db).await {
        Ok(hub) => hub == Some(crate::mesh_links::Hub::ControlPlane),
        Err(error) => {
            warn!(error = %error, "could not read the WireGuard mesh hub");
            false
        }
    }
}

/// Create or repair the mesh interface, lockdown first. Returns whether the
/// interface changed, in which case the overlay on it must be rebuilt (a
/// recreated interface takes its VXLAN device with it).
async fn ensure_mesh_interface(end: &MeshEnd, relay: bool) -> Result<bool, ControlPlaneSetupError> {
    crate::mesh::ensure_lockdown(&end.lockdown(relay)).await?;
    let end = end.clone();
    let changed = tokio::task::spawn_blocking(move || {
        temps_wireguard::mesh::ensure_interface(&end.interface, &end.key)
    })
    .await
    .map_err(|error| temps_wireguard::WireGuardError::OperationFailed {
        operation: "configure WireGuard interface".into(),
        reason: error.to_string(),
    })??;
    Ok(changed)
}

impl ControlPlaneOverlay {
    /// Keep the overlay (and the mesh, when on) in step with the cluster.
    /// The task ends when the cluster's mesh setting no longer matches what
    /// this overlay was built for; the caller then runs [`setup`] again.
    pub fn spawn_peer_reconciler(
        &self,
        db: Arc<DatabaseConnection>,
    ) -> tokio::task::JoinHandle<()> {
        let manager = self.manager.clone();
        let docker = self.docker.clone();
        let config = self.config.clone();
        let alloc = self.alloc.clone();
        let mesh = self.mesh.clone();
        let mesh_off_key_dir = self.mesh_off_key_dir.clone();
        tokio::spawn(async move {
            let allocator = PostgresAllocator::new(db.clone());
            let mut tick: u32 = 0;
            // Containers already given their overlay routes by the cheap
            // pass below.
            let mut routed = std::collections::HashSet::new();
            // A container gets its routes when it starts; each target
            // published here also runs a full pass (a restarted container
            // keeps its id, so the cheap pass skips it). Stopped with this
            // task.
            let (route_targets, route_targets_rx) = tokio::sync::watch::channel(None);
            let _route_events =
                crate::overlay_route_events::spawn(docker.clone(), route_targets_rx);
            // Set when the mesh interface was recreated or reconfigured: the
            // overlay must be bootstrapped again, not just reconciled.
            let mut rebootstrap = false;
            loop {
                tick = tick.wrapping_add(1);
                match crate::mesh::load_settings(db.as_ref()).await {
                    Ok(settings) if settings.as_ref() != mesh.as_ref().map(|end| &end.settings) => {
                        info!(
                            mesh = settings.is_some(),
                            "the cluster's WireGuard mesh setting changed; setting the control-plane overlay up again"
                        );
                        return;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        warn!(error = %error, "could not read the WireGuard mesh settings")
                    }
                }
                // A new network ID (ADR 062) means a new VXLAN device:
                // setup builds the overlay again on it.
                match network_config::Entity::find_by_id(1).one(db.as_ref()).await {
                    Ok(Some(cfg)) if transport_changed(&config.transport, &cfg) => {
                        info!(
                            vni = cfg.vxlan_vni,
                            port = cfg.vxlan_port,
                            "the cluster's VXLAN network ID changed; setting the control-plane overlay up again"
                        );
                        return;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        warn!(error = %error, "could not read the cluster's VXLAN network ID")
                    }
                }
                // WireGuard first: a new node's VXLAN peer is useless until
                // its tunnel exists.
                rebootstrap |= mesh_tick(
                    mesh.as_ref(),
                    mesh_off_key_dir.as_deref(),
                    &db,
                    crate::mesh_host_access::remove,
                )
                .await;
                match allocator.control_plane_peer_list().await {
                    Ok(peers) => {
                        let peers: Vec<_> = peers
                            .into_iter()
                            .filter(|peer| {
                                let allowed =
                                    crate::allocator::is_private_underlay(peer.underlay_address);
                                if !allowed {
                                    // Expected on the mesh until the node's
                                    // agent registers and the mesh address
                                    // becomes its underlay.
                                    tracing::debug!(
                                        node_id = %peer.node_id,
                                        underlay = %peer.underlay_address,
                                        "skipping publicly-routable control-plane overlay peer"
                                    );
                                }
                                allowed
                            })
                            .collect();
                        let sweep_peers = peers.clone();
                        let result = if rebootstrap {
                            manager
                                .bootstrap(alloc.clone(), peers)
                                .await
                                .map(|()| {
                                    info!("control-plane overlay rebuilt on the recreated WireGuard interface");
                                    true
                                })
                        } else {
                            reconcile_peer_snapshot(&manager, &docker, &config, &alloc, peers).await
                        };
                        let published = route_targets.borrow().is_some();
                        if publishes_route_target(published, matches!(result, Ok(true)), tick) {
                            route_targets.send_replace(Some(RouteSweep {
                                overlay_network: config.docker_network_name.clone(),
                                bridge_gateway: alloc.bridge_address.to_string(),
                                peers: sweep_peers.clone(),
                            }));
                        }
                        sweep_routes(&docker, &config, &alloc, &sweep_peers, &mut routed).await;
                        match result {
                            Ok(_) => rebootstrap = false,
                            Err(error) => {
                                warn!(error = %error, "control-plane overlay peer reconciliation failed")
                            }
                        }
                    }
                    Err(error) => {
                        warn!(error = %error, "could not load control-plane overlay peers")
                    }
                }
                tokio::time::sleep(PEER_RECONCILE_INTERVAL).await;
            }
        })
    }
}

/// Whether a tick that loaded the peers publishes a route target, which
/// also runs a full route pass. The first successful load always does,
/// whichever tick it comes on: until a target exists the reconciler drops
/// every started container's event. After that, a peer change and every
/// [`ROUTE_SWEEP_EVERY_TICKS`]th tick do.
fn publishes_route_target(published: bool, peers_changed: bool, tick: u32) -> bool {
    !published || peers_changed || tick.is_multiple_of(ROUTE_SWEEP_EVERY_TICKS)
}

/// Whether the stored VXLAN network ID or port differ from the transport the
/// overlay was built with. A native overlay has neither.
fn transport_changed(built: &Transport, stored: &network_config::Model) -> bool {
    match built {
        Transport::Vxlan { vni, port } => {
            i64::from(*vni) != i64::from(stored.vxlan_vni)
                || i64::from(*port) != i64::from(stored.vxlan_port)
        }
        Transport::Native => false,
    }
}

/// The mesh's part of one overlay tick. On: [`tend_mesh`]. Off: `remove`, given
/// the mesh key's directory, takes back what was opened for the mesh in the
/// host firewall, on every tick because an earlier attempt may have failed.
async fn mesh_tick<'a, F, Fut>(
    mesh: Option<&MeshEnd>,
    mesh_off_key_dir: Option<&'a Path>,
    db: &DatabaseConnection,
    remove: F,
) -> bool
where
    F: FnOnce(&'a Path) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    match (mesh, mesh_off_key_dir) {
        (Some(end), _) => tend_mesh(end, db).await,
        (None, Some(key_dir)) => {
            remove(key_dir).await;
            false
        }
        (None, None) => false,
    }
}

/// One reconcile tick for the control plane's mesh end: lockdown, then
/// peers, recreating the interface when it is gone. Returns whether the
/// interface was recreated or reconfigured.
async fn tend_mesh(end: &MeshEnd, db: &DatabaseConnection) -> bool {
    let relay = is_hub(db).await;
    // Every tick: another tool flushing the ruleset (a firewalld reload,
    // `nft flush ruleset`) must not leave the mesh open for long. Checking
    // is one `nft list`.
    let lockdown = crate::mesh::ensure_lockdown(&end.lockdown(relay)).await;
    if lockdown.is_ok() {
        ensure_mesh_host_access(end, relay).await;
    }
    tend_mesh_after_lockdown(end, db, relay, lockdown).await
}

/// Let what the lockdown admits through the host firewall too (ufw,
/// firewalld): VXLAN and the node API from the mesh. Best effort and
/// throttled; see [`crate::mesh_host_access::ensure`].
async fn ensure_mesh_host_access(end: &MeshEnd, relay: bool) {
    match crate::mesh_host_access::MeshHostAccess::new(end.interface.address, &end.lockdown(relay))
    {
        Ok(access) => crate::mesh_host_access::ensure(&access).await,
        Err(error) => warn!(
            error = %error,
            address = %end.interface.address,
            "cannot describe the WireGuard mesh paths for the host firewall"
        ),
    }
}

/// [`tend_mesh`] once the lockdown check has run.
///
/// Fails closed, like a worker's mesh sync: without a verified lockdown no
/// peer is added or changed and relaying is not touched, so the tunnel
/// never grows into an open way into this host. Peers already on the
/// interface stay: they were admitted under a verified lockdown, removing
/// them would cut every node (and its node API) off the mesh over what is
/// often a transient `nft` failure, and the next tick that verifies the
/// lockdown reconciles them. Established relay routes remain unchanged: a
/// failed verification does not establish that forwarding stopped.
async fn tend_mesh_after_lockdown(
    end: &MeshEnd,
    db: &DatabaseConnection,
    relay: bool,
    lockdown: Result<bool, NetworkError>,
) -> bool {
    if let Err(lockdown_error) = lockdown {
        error!(
            error = %lockdown_error,
            mesh = %end.settings.cidr,
            relay,
            "could not verify the WireGuard mesh firewall lockdown; not reconciling mesh peers \
             or relaying until it is verified"
        );
        // Preserve the last verified relay state and existing pair routes.
        // Re-check forwarding on recovery without tearing working paths down.
        crate::mesh::forget_relay();
        return false;
    }
    // Route pairs that cannot reach each other through the hub (ADR 048
    // D4), from the handshakes every member reports and our own.
    if let Err(error) = evaluate_mesh_links(db).await {
        warn!(error = %error, "could not re-evaluate the WireGuard mesh links");
    }
    let reconciled = reconcile_mesh_peers(db).await;
    if reconciled.is_ok() {
        let relayed = crate::mesh::ensure_relay(end.settings.cidr, relay).await;
        crate::mesh_links::record_control_plane_relay(relay, relayed.is_ok());
        if let Err(error) = relayed {
            warn!(
                error = %error,
                relay,
                "could not update WireGuard mesh relaying; no pair is routed through this \
                 control plane until it works"
            );
        }
    }
    let Err(error) = reconciled else {
        return false;
    };
    warn!(error = %error, "control-plane WireGuard peer reconciliation failed");
    // Whatever relaying was verified may be gone with the peers (or the
    // interface): a hub without them drops what is routed through it. Stop
    // routing through this control plane until a tick reconciles and
    // verifies relaying again, and make that tick check from scratch.
    crate::mesh_links::record_control_plane_relay(relay, false);
    crate::mesh::forget_relay();
    // The interface may be gone (deleted, module reloaded); recreate it so
    // the next tick can repopulate its peers.
    match ensure_mesh_interface(end, relay).await {
        Ok(changed) => changed,
        Err(error) => {
            warn!(error = %error, "could not restore the control-plane WireGuard interface");
            false
        }
    }
}

/// The control plane's end of the mesh on a server that runs no workloads:
/// there is no local container network, so no overlay, but nodes still
/// reach the control plane (and it reaches their published ports) over the
/// mesh.
pub struct ControlPlaneMesh {
    end: MeshEnd,
}

impl ControlPlaneMesh {
    /// Keep the mesh end in step with the cluster. The task ends when the
    /// cluster's mesh setting no longer matches what it was set up for; the
    /// caller then runs [`setup_mesh_only`] again.
    pub fn spawn_reconciler(self, db: Arc<DatabaseConnection>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                match crate::mesh::load_settings(db.as_ref()).await {
                    Ok(settings) if settings.as_ref() != Some(&self.end.settings) => {
                        info!(
                            mesh = settings.is_some(),
                            "the cluster's WireGuard mesh setting changed; setting the control-plane mesh up again"
                        );
                        return;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        warn!(error = %error, "could not read the WireGuard mesh settings")
                    }
                }
                tend_mesh(&self.end, db.as_ref()).await;
                tokio::time::sleep(PEER_RECONCILE_INTERVAL).await;
            }
        })
    }
}

/// Bring up the control plane's mesh end without an overlay (a server that
/// runs no workloads). `None` while the mesh is off.
///
/// `configured_address` is the operator's `--private-address`, where nodes
/// dial WireGuard, and `advertised_endpoint` its `--wg-endpoint`, which takes
/// precedence; with neither the control plane publishes no endpoint.
pub async fn setup_mesh_only(
    db: &DatabaseConnection,
    configured_address: Option<&str>,
    advertised_endpoint: Option<&str>,
    mesh_key_dir: &Path,
) -> Result<Option<ControlPlaneMesh>, ControlPlaneSetupError> {
    let Some(settings) = crate::mesh::load_settings(db).await? else {
        // Mesh off: take back what was opened for it in the host firewall.
        crate::mesh_host_access::remove(mesh_key_dir).await;
        return Ok(None);
    };
    let end = setup_mesh(
        db,
        &settings,
        configured_address,
        advertised_endpoint,
        mesh_key_dir,
    )
    .await?;
    publish_end(db, &end).await?;
    Ok(Some(ControlPlaneMesh { end }))
}

/// Reconcile one authoritative peer snapshot after repeating all local
/// collision checks. Public for the privileged DinD lifecycle test; normal
/// callers should use [`ControlPlaneOverlay::spawn_peer_reconciler`].
#[doc(hidden)]
pub async fn reconcile_peer_snapshot(
    manager: &NetworkManager,
    docker: &Docker,
    config: &NetworkConfig,
    alloc: &NodeAlloc,
    peers: Vec<Peer>,
) -> Result<bool, NetworkError> {
    let routed = routed_subnets(alloc, &peers);
    crate::preflight_compute_routes(config, &routed).await?;
    crate::docker::ensure_network_for_subnets(docker, config, alloc, &routed).await?;
    manager.reconcile_peers(peers).await
}

/// Gives every overlay-attached container on the control plane a route to
/// each peer's subnet, as worker agents do on theirs: a managed service is
/// attached to `temps-app-network` first, so without these its replies to
/// a worker would leave by its default route. Best-effort, retried on the
/// next tick.
pub async fn sweep_routes(
    docker: &Docker,
    config: &NetworkConfig,
    alloc: &NodeAlloc,
    peers: &[Peer],
    routed: &mut std::collections::HashSet<String>,
) {
    let gateway = alloc.bridge_address.to_string();
    if let Err(error) = crate::overlay_routes::sweep_container_routes(
        docker,
        &config.docker_network_name,
        &gateway,
        peers,
        // The cheap pass only enters new containers; departed peers' routes
        // are withdrawn by the route reconciler's full pass.
        &[],
        routed,
    )
    .await
    {
        warn!(%error, "could not refresh overlay routes in control-plane containers; retrying next tick");
    }
}

/// The overlay subnets a host routes: its own and every peer's (ADR 056).
/// Collision checks look at these, not at the whole cluster pool.
pub fn routed_subnets(alloc: &NodeAlloc, peers: &[Peer]) -> Vec<Ipv4Net> {
    std::iter::once(alloc.compute_cidr)
        .chain(peers.iter().map(|peer| peer.compute_cidr))
        .collect()
}

/// Re-decide which pairs go through the hub, with the control plane's own
/// handshakes read from its interface.
async fn evaluate_mesh_links(db: &DatabaseConnection) -> Result<(), ControlPlaneSetupError> {
    let statuses = tokio::task::spawn_blocking(temps_wireguard::mesh::peer_status)
        .await
        .map_err(|error| temps_wireguard::WireGuardError::OperationFailed {
            operation: "read WireGuard handshakes".into(),
            reason: error.to_string(),
        })??;
    let handshakes = statuses
        .into_iter()
        .filter_map(|status| {
            let at = status.last_handshake?;
            Some((status.public_key, chrono::DateTime::<chrono::Utc>::from(at)))
        })
        .collect();
    crate::mesh_links::evaluate(db, &handshakes).await?;
    Ok(())
}

/// Make the control plane's WireGuard peers exactly the registered nodes.
async fn reconcile_mesh_peers(db: &DatabaseConnection) -> Result<(), ControlPlaneSetupError> {
    let desired: Vec<_> = crate::mesh::peers(db, None)
        .await?
        .into_iter()
        .map(|named| named.peer)
        .collect();
    let changes =
        tokio::task::spawn_blocking(move || temps_wireguard::mesh::reconcile_peers(&desired))
            .await
            .map_err(|error| temps_wireguard::WireGuardError::OperationFailed {
                operation: "reconcile WireGuard peers".into(),
                reason: error.to_string(),
            })??;
    if !changes.is_empty() {
        info!(
            added = changes.added,
            updated = changes.updated,
            removed = changes.removed,
            "control-plane WireGuard peers reconciled"
        );
    }
    Ok(())
}

/// Bring up the control plane's end of the WireGuard mesh. Its address is the
/// overlay underlay. Workers are only told about it (the key is published)
/// once the whole overlay setup has succeeded, see [`setup`].
///
/// `advertised_endpoint` is the operator's `--wg-endpoint`: when set it is
/// published exactly as given, for a control plane whose reachable `ip:port`
/// is not its own address and listen port (NAT, port forwarding).
///
/// Otherwise `configured_address` is the operator's `--private-address`: with
/// the mesh on it is where workers dial WireGuard, and may be public. On a
/// restart without it, the caller passes the persisted underlay (already the
/// mesh address) or nothing, and the previously published endpoint, if any,
/// is reused. With no endpoint at all the control plane is still on the mesh:
/// it dials every node that publishes one. See
/// [`crate::mesh::resolve_control_plane_endpoint`].
/// Publish the control plane's end for workers. When the mesh settings
/// changed while it was being set up (turned off, or on again with another
/// pool or port), nothing is published: the reconciler notices the change
/// and sets the end up again for the new settings.
///
/// Returns whether it was published.
async fn publish_end(
    db: &DatabaseConnection,
    end: &MeshEnd,
) -> Result<bool, ControlPlaneSetupError> {
    let published =
        crate::mesh::publish_control_plane(db, end.key.public_key(), end.endpoint, &end.settings)
            .await?;
    if !published {
        warn!(
            mesh = %end.settings.cidr,
            listen_port = end.settings.port,
            "the WireGuard mesh settings changed while the control plane set its end up; \
             not publishing it, the end is set up again for the current settings"
        );
    }
    Ok(published)
}

async fn setup_mesh(
    db: &DatabaseConnection,
    settings: &crate::mesh::MeshSettings,
    configured_address: Option<&str>,
    advertised_endpoint: Option<&str>,
    key_dir: &Path,
) -> Result<MeshEnd, ControlPlaneSetupError> {
    let cfg = network_config::Entity::find_by_id(1)
        .one(db)
        .await?
        .ok_or(ControlPlaneSetupError::MissingNetworkConfig)?;
    let mesh_address = settings.control_plane_address();
    let endpoint = crate::mesh::resolve_control_plane_endpoint(
        advertised_endpoint,
        configured_address,
        cfg.control_plane_wg_endpoint.as_deref(),
        settings.cidr,
        settings.port,
    )?;
    if let Some(advertised) = advertised_endpoint.filter(|value| !value.trim().is_empty()) {
        info!(
            advertised = %advertised.trim(),
            listen_port = settings.port,
            "publishing the operator's --wg-endpoint as the control plane's WireGuard endpoint"
        );
    }
    let vxlan_port =
        u16::try_from(cfg.vxlan_port).map_err(|_| ControlPlaneSetupError::InvalidVxlanConfig {
            reason: format!("vxlan_port {} is outside 0..=65535", cfg.vxlan_port),
        })?;
    let key_dir = key_dir.to_path_buf();
    let key = tokio::task::spawn_blocking(move || {
        temps_wireguard::mesh::MeshKey::load_or_create(&key_dir)
    })
    .await
    .map_err(|error| temps_wireguard::WireGuardError::OperationFailed {
        operation: "load the WireGuard key".into(),
        reason: error.to_string(),
    })??;
    let mtu = crate::mesh::detect_mtu(u32::try_from(cfg.underlay_mtu).ok()).await?;
    crate::mesh::preflight_routes(settings.cidr).await?;
    let end = MeshEnd {
        interface: temps_wireguard::mesh::MeshInterface {
            address: mesh_address,
            prefix_len: settings.cidr.prefix_len(),
            listen_port: settings.port,
            mtu,
        },
        key,
        endpoint,
        settings: settings.clone(),
        vxlan_port,
    };
    let relay = is_hub(db).await;
    ensure_mesh_interface(&end, relay).await?;
    reconcile_mesh_peers(db).await?;
    // Relaying only serves the pairs routed through the hub; failing here
    // would keep every node off the mesh, direct pairs and the control
    // plane's own links included. `tend_mesh` retries it on every tick and
    // logs the reason until it succeeds.
    let relayed = crate::mesh::ensure_relay(settings.cidr, relay).await;
    crate::mesh_links::record_control_plane_relay(relay, relayed.is_ok());
    if let Err(error) = relayed {
        warn!(
            error = %error,
            relay,
            mesh = %settings.cidr,
            "could not set up WireGuard mesh relaying; the mesh comes up without it, no pair \
             is routed through this control plane, and the next mesh tick retries"
        );
    }
    info!(
        interface = crate::mesh::MESH_INTERFACE,
        address = %mesh_address,
        endpoint = ?endpoint,
        mtu,
        "control-plane WireGuard mesh is up"
    );
    Ok(end)
}

/// What one [`setup_reporting`] run saved in the database and left there,
/// also when it then failed. Unlike the stored configuration, it never shows
/// what another setup saved meanwhile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedControlPlane {
    /// The addresses it reserved.
    pub reserved: Option<NodeAllocPersisted>,
    /// The WireGuard endpoint it published for workers.
    pub published_endpoint: Option<SocketAddr>,
}

/// Settle the reservation of a setup that failed: release it, unless the host
/// may already have been changed for it or it was serving before.
///
/// Public for the database test only.
#[doc(hidden)]
pub async fn settle_failed_setup(
    allocator: &PostgresAllocator,
    reservation: &ControlPlaneReservation,
    privileged_setup_started: bool,
    saved: &mut SavedControlPlane,
) -> Result<(), AllocatorError> {
    if reservation.was_ready || privileged_setup_started {
        return Ok(());
    }
    // Route/Docker collision checks happen before privileged mutation. Their
    // failure can safely release this exact unpublished generation so the
    // operator may choose a corrected pool. Once mutation starts, retain the
    // reservation and rely on idempotent retry: teardown here could destroy a
    // newer concurrent attempt's healthy overlay.
    match allocator
        .release_unready_control_plane_reservation(reservation)
        .await
    {
        // Released, or replaced by a newer setup: nothing of it is left.
        Ok(()) | Err(AllocatorError::SupersededControlPlaneSetup { .. }) => {
            saved.reserved = None;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// [`setup_reporting`] for a caller that does not need to know what was saved.
pub async fn setup(
    db: Arc<DatabaseConnection>,
    docker: &Docker,
    underlay_address: Option<&str>,
    advertised_endpoint: Option<&str>,
    underlay_device: Option<&str>,
    mesh_key_dir: Option<&Path>,
) -> Result<ControlPlaneOverlay, ControlPlaneSetupError> {
    setup_reporting(
        db,
        docker,
        underlay_address,
        advertised_endpoint,
        underlay_device,
        mesh_key_dir,
        &mut SavedControlPlane::default(),
    )
    .await
}

/// `mesh_key_dir` holds the control plane's WireGuard private key; it is only
/// read when `network_config.wireguard_enabled` is set.
/// `underlay_address` is the operator's `--private-address` (or the persisted
/// underlay); it may only be absent while the mesh is on, whose address is
/// then the underlay. `advertised_endpoint` is its `--wg-endpoint`, the
/// WireGuard endpoint published for workers when set (see [`setup_mesh`]).
/// `saved` is kept up to date with what this run stored, so it is right on
/// failure too.
pub async fn setup_reporting(
    db: Arc<DatabaseConnection>,
    docker: &Docker,
    underlay_address: Option<&str>,
    advertised_endpoint: Option<&str>,
    underlay_device: Option<&str>,
    mesh_key_dir: Option<&Path>,
    saved: &mut SavedControlPlane,
) -> Result<ControlPlaneOverlay, ControlPlaneSetupError> {
    let mesh_settings = crate::mesh::load_settings(db.as_ref()).await?;
    let mut mesh_end = None;
    let (underlay_address, underlay_device) = match &mesh_settings {
        Some(settings) => {
            let key_dir = mesh_key_dir.ok_or(ControlPlaneSetupError::MeshKeyDirMissing)?;
            let end = setup_mesh(
                db.as_ref(),
                settings,
                underlay_address,
                advertised_endpoint,
                key_dir,
            )
            .await?;
            let address = IpAddr::V4(end.interface.address);
            mesh_end = Some(end);
            (address, Some(crate::mesh::MESH_INTERFACE))
        }
        None => {
            // Mesh off: take back what was opened for it in the host firewall.
            if let Some(key_dir) = mesh_key_dir {
                crate::mesh_host_access::remove(key_dir).await;
            }
            let underlay_address = underlay_address.unwrap_or_default();
            let address: IpAddr =
                underlay_address
                    .parse()
                    .map_err(|error: std::net::AddrParseError| {
                        ControlPlaneSetupError::InvalidUnderlayAddress {
                            value: underlay_address.to_owned(),
                            reason: error.to_string(),
                        }
                    })?;
            (address, underlay_device)
        }
    };
    if !crate::allocator::is_private_underlay(underlay_address) {
        return Err(ControlPlaneSetupError::PublicUnderlayAddress {
            address: underlay_address,
        });
    }
    // Take the advisory lock in a short transaction to serialize concurrent
    // reservation attempts, then commit immediately. The generation counter
    // written by ensure_control_plane_reservation fences any concurrent
    // completion in set_control_plane_ready_for, so there is no need to hold
    // a DB transaction (and a connection-pool slot) open across the slow
    // privileged I/O below (subprocess ip/nft, Docker network create/inspect,
    // manager.bootstrap). Holding it open risks pool exhaustion under load.
    let setup_lock = db.begin().await?;
    setup_lock
        .execute(Statement::from_string(
            DatabaseBackend::Postgres,
            format!("SELECT pg_advisory_xact_lock({CONTROL_PLANE_SETUP_LOCK_KEY})"),
        ))
        .await?;
    let allocator = PostgresAllocator::new(db.clone());
    let reservation = allocator
        .ensure_control_plane_reservation(underlay_address)
        .await?;
    saved.reserved = Some(reservation.alloc.clone());
    // Release the advisory lock and the connection-pool slot before the slow
    // privileged I/O begins. The generation counter in the reservation now
    // acts as the serialization backstop.
    setup_lock.commit().await?;
    let mut privileged_setup_started = false;
    let attempt = async {
        let alloc: NodeAlloc = reservation.alloc.clone().into();
        let mut peers = allocator.control_plane_peer_list().await?;
        if mesh_settings.is_some() {
            // A worker that has not registered its mesh key yet still has its
            // public join address as underlay. It joins the overlay once its
            // agent registers (the reconciler picks it up); it must not block
            // the control plane.
            peers.retain(|peer| crate::allocator::is_private_underlay(peer.underlay_address));
        }
        let persisted = network_config::Entity::find_by_id(1)
            .one(db.as_ref())
            .await?
            .ok_or(ControlPlaneSetupError::MissingNetworkConfig)?;

        let underlay_dev = match underlay_device
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(value) => value.to_owned(),
            None => crate::detect_device_for_address(underlay_address).await?,
        };
        let detected_mtu = crate::detect_underlay_mtu(&underlay_dev).await?;
        let configured_mtu = u32::try_from(persisted.underlay_mtu).map_err(|_| {
            ControlPlaneSetupError::InvalidVxlanConfig {
                reason: format!("underlay_mtu {} is negative", persisted.underlay_mtu),
            }
        })?;
        let transport = match persisted.transport.as_str() {
            "vxlan" => Transport::Vxlan {
                vni: u32::try_from(persisted.vxlan_vni).map_err(|_| {
                    ControlPlaneSetupError::InvalidVxlanConfig {
                        reason: format!("vxlan_vni {} is negative", persisted.vxlan_vni),
                    }
                })?,
                port: u16::try_from(persisted.vxlan_port).map_err(|_| {
                    ControlPlaneSetupError::InvalidVxlanConfig {
                        reason: format!("vxlan_port {} is outside 0..=65535", persisted.vxlan_port),
                    }
                })?,
            },
            "native" => Transport::Native,
            value => {
                return Err(ControlPlaneSetupError::InvalidTransport {
                    value: value.into(),
                });
            }
        };
        if matches!(transport, Transport::Vxlan { .. }) {
            if let Some(peer) = peers
                .iter()
                .find(|peer| !crate::allocator::is_private_underlay(peer.underlay_address))
            {
                return Err(ControlPlaneSetupError::PublicUnderlayAddress {
                    address: peer.underlay_address,
                });
            }
        }
        // The control plane runs the cluster's own overlay name (ADR 059).
        let names = crate::OverlayNames::new(&persisted.docker_network_name).map_err(|e| {
            ControlPlaneSetupError::InvalidVxlanConfig {
                reason: e.to_string(),
            }
        })?;
        let config = NetworkConfig {
            transport,
            underlay_mtu: detected_mtu.min(configured_mtu),
            underlay_dev,
            ..NetworkConfig::default()
        }
        .with_overlay_names(&names);
        let routed = routed_subnets(&alloc, &peers);
        crate::preflight_compute_routes(&config, &routed).await?;
        crate::docker::preflight_network_for_subnets(docker, &config, &alloc, &routed).await?;
        let manager = NetworkManager::new(config.clone())?;
        // All operations from here are idempotent for this topology, but they
        // mutate shared host state. A failed attempt must not tear that state
        // down because a newer generation may already be using it.
        privileged_setup_started = true;
        manager.bootstrap(alloc.clone(), peers.clone()).await?;
        crate::docker::ensure_network_for_subnets(docker, &config, &alloc, &routed).await?;
        if let Some(previous) = crate::overlay_name::set_current(names) {
            tracing::warn!(
                previous_network = %previous.docker_network,
                network = %config.docker_network_name,
                "the cluster's overlay network name changed; the control plane now runs '{}'. \
                 '{}' is left in place with its containers until they are redeployed",
                config.docker_network_name,
                previous.docker_network,
            );
        }
        Ok::<_, ControlPlaneSetupError>((alloc, peers, config, manager))
    }
    .await;

    let outcome = match attempt {
        Ok(overlay) => {
            allocator
                .set_control_plane_ready_for(&reservation, true)
                .await?;
            // Only now tell workers the mesh has a hub: a setup that failed
            // above must never move them onto it.
            if let Some(end) = &mesh_end {
                if publish_end(db.as_ref(), end).await? {
                    saved.published_endpoint = end.endpoint;
                }
            }
            Ok(overlay)
        }
        Err(setup_error) => {
            settle_failed_setup(&allocator, &reservation, privileged_setup_started, saved).await?;
            Err(setup_error)
        }
    };
    let (alloc, peers, config, manager) = outcome?;
    info!(
        cidr = %alloc.compute_cidr,
        bridge = %alloc.bridge_address,
        underlay = %alloc.underlay_address,
        peers = peers.len(),
        "control-plane overlay is ready"
    );
    Ok(ControlPlaneOverlay {
        alloc,
        config,
        manager,
        docker: docker.clone(),
        mesh_off_key_dir: mesh_key_dir
            .filter(|_| mesh_end.is_none())
            .map(Path::to_path_buf),
        mesh: mesh_end,
    })
}

/// The control plane's end of the mesh as its database describes it, for
/// `temps doctor mesh`. `None` while the mesh is off or the control plane has
/// not brought its end up (published its key) yet.
pub async fn mesh_doctor_expectations(
    db: &DatabaseConnection,
) -> Result<Option<crate::mesh_doctor::Expected>, crate::mesh::MeshError> {
    use crate::mesh_doctor::{Expected, ExpectedPeer, HostRole};

    let Some(settings) = crate::mesh::load_settings(db).await? else {
        return Ok(None);
    };
    let Some(published) = crate::mesh::published_control_plane(db).await? else {
        return Ok(None);
    };
    let cfg = network_config::Entity::find_by_id(1)
        .one(db)
        .await?
        .ok_or_else(|| crate::mesh::MeshError::Corrupt {
            what: "network_config".into(),
            reason: "singleton row missing".into(),
        })?;
    let vxlan_port =
        u16::try_from(cfg.vxlan_port).map_err(|_| crate::mesh::MeshError::Corrupt {
            what: "vxlan_port".into(),
            reason: format!("{} is outside 0..=65535", cfg.vxlan_port),
        })?;
    // What the doctor probes over the mesh, from one read of the nodes:
    // each worker's agent API where the control plane calls it on the mesh,
    // and its overlay bridge when both ends run a VXLAN overlay.
    let overlay = cfg.control_plane_overlay_ready && cfg.transport == "vxlan";
    use sea_orm::{ColumnTrait, QueryFilter};
    let nodes = temps_entities::nodes::Entity::find()
        .filter(temps_entities::nodes::Column::MeshWgAddress.is_not_null())
        .all(db)
        .await?;
    // Every member, including those reached through the hub, which are not
    // direct WireGuard peers.
    let probe_targets = mesh_probe_targets(&nodes, overlay);
    // A node the cluster marked offline is reported as such, not as a
    // firewall or hub problem on this host.
    let offline_keys: std::collections::HashSet<&str> = nodes
        .iter()
        .filter(|node| is_offline(node))
        .filter_map(|node| node.mesh_wg_public_key.as_deref())
        .collect();
    let peers = crate::mesh::peers(db, None)
        .await?
        .into_iter()
        .map(|named| ExpectedPeer {
            offline: offline_keys.contains(named.peer.public_key.as_str()),
            name: named.name,
            public_key: named.peer.public_key,
            endpoint: named.peer.endpoint,
            address: named.peer.address,
            relayed: named.peer.relayed,
        })
        .collect();
    Ok(Some(Expected {
        role: HostRole::ControlPlane,
        public_key: published.public_key,
        address: settings.control_plane_address(),
        prefix_len: settings.cidr.prefix_len(),
        listen_port: settings.port,
        endpoint: published
            .endpoint
            .as_deref()
            .and_then(|endpoint| endpoint.parse().ok()),
        peers,
        lockdown: crate::mesh::MeshLockdown {
            vxlan_port,
            mesh: settings.cidr,
            node_api_port: Some(settings.node_api_port),
            agent_api: None,
            relay: cfg.mesh_hub_control_plane,
        },
        probe_targets,
    }))
}

/// Whether the control plane has marked `node` offline (its heartbeats
/// stopped).
fn is_offline(node: &temps_entities::nodes::Model) -> bool {
    node.status == "offline"
}

/// Every node on the mesh, with where the control plane calls its agent API
/// over the mesh and the first address of its overlay subnet (its bridge).
fn mesh_probe_targets(
    nodes: &[temps_entities::nodes::Model],
    overlay: bool,
) -> Vec<crate::mesh_doctor::ProbeTarget> {
    let mut targets: Vec<_> = nodes
        .iter()
        .filter_map(|node| {
            let (address, (agent_api, overlay_gateway)) = mesh_probe_target(
                node.mesh_wg_address.as_deref()?,
                &node.agent_endpoint().dial_url,
                node.compute_cidr.as_deref(),
                overlay,
            )?;
            Some(crate::mesh_doctor::ProbeTarget {
                name: node.name.clone(),
                address,
                overlay_gateway,
                agent_api,
                offline: is_offline(node),
            })
        })
        .collect();
    targets.sort_by(|left, right| left.name.cmp(&right.name));
    targets
}

/// `(agent API on the mesh, overlay bridge)` for one node.
type MeshProbeTarget = (Option<SocketAddr>, Option<std::net::Ipv4Addr>);

/// One node's probe targets: its agent API only when `dial_url` (where the
/// control plane calls it) is on its mesh address, and its overlay bridge
/// only when `overlay` (the control plane has a VXLAN overlay of its own to
/// route through).
fn mesh_probe_target(
    mesh_address: &str,
    dial_url: &str,
    compute_cidr: Option<&str>,
    overlay: bool,
) -> Option<(std::net::Ipv4Addr, MeshProbeTarget)> {
    let address: std::net::Ipv4Addr = mesh_address.trim().parse().ok()?;
    let agent_api = dial_url
        .split_once("://")
        .map_or(dial_url, |(_, rest)| rest)
        .split('/')
        .next()
        .and_then(|authority| authority.parse::<SocketAddr>().ok())
        .filter(|dialed| dialed.ip() == IpAddr::V4(address));
    let overlay_gateway = overlay
        .then(|| compute_cidr?.parse::<Ipv4Net>().ok())
        .flatten()
        .and_then(|cidr| cidr.hosts().next());
    Some((address, (agent_api, overlay_gateway)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase};

    /// The doctor probes a worker's agent API over the mesh only where the
    /// control plane really calls it there, and its overlay only when the
    /// control plane has one to route through.
    #[test]
    fn mesh_probe_targets_follow_what_the_control_plane_dials() {
        let mesh: std::net::Ipv4Addr = "10.201.0.2".parse().unwrap();
        assert_eq!(
            mesh_probe_target(
                "10.201.0.2",
                "https://10.201.0.2:3100",
                Some("10.202.2.0/24"),
                true
            ),
            Some((
                mesh,
                (
                    Some("10.201.0.2:3100".parse().unwrap()),
                    Some("10.202.2.1".parse().unwrap())
                )
            ))
        );
        // Called at its registered address: not a mesh path.
        assert_eq!(
            mesh_probe_target("10.201.0.2", "https://192.0.2.20:3100", None, true),
            Some((mesh, (None, None)))
        );
        // No overlay on the control plane: nothing to route a probe through.
        assert_eq!(
            mesh_probe_target(
                "10.201.0.2",
                "https://10.201.0.2:3100",
                Some("10.202.2.0/24"),
                false
            )
            .map(|(_, (_, gateway))| gateway),
            Some(None)
        );
        assert_eq!(mesh_probe_target("not-an-ip", "", None, true), None);
    }

    fn mesh_node(name: &str, status: &str, mesh_address: &str) -> temps_entities::nodes::Model {
        serde_json::from_value(serde_json::json!({
            "id": 7,
            "name": name,
            "token_hash": "unused",
            "address": "https://192.0.2.20:3100",
            "private_address": "192.0.2.20",
            "role": "worker",
            "status": status,
            "labels": {},
            "capacity": {},
            "mesh_wg_address": mesh_address,
            "mesh_wg_public_key": "key",
            "dns_resolver_consecutive_failures": 0,
            "public_ingress_enabled": false,
            "public_ingress_unsupported_reasons": [],
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        }))
        .expect("node fixture matches the entity")
    }

    /// A node the cluster marked offline is a probe target the doctor
    /// reports as offline instead of probing it and blaming the firewall.
    #[test]
    fn an_offline_node_is_a_probe_target_marked_offline() {
        let targets = mesh_probe_targets(
            &[
                mesh_node("worker-up", "active", "10.201.0.2"),
                mesh_node("worker-down", "offline", "10.201.0.3"),
            ],
            true,
        );
        let offline: Vec<(&str, bool)> = targets
            .iter()
            .map(|target| (target.name.as_str(), target.offline))
            .collect();
        assert_eq!(offline, vec![("worker-down", true), ("worker-up", false)]);
    }

    /// The peer list failed to load on tick one and loads unchanged on tick
    /// two: that load still publishes the first target, so a container
    /// started meanwhile is not left waiting for tick six.
    #[test]
    fn the_first_successful_peer_load_publishes_a_target_on_any_tick() {
        assert!(publishes_route_target(false, false, 2));
        assert!(publishes_route_target(false, false, 1));
        // Once published, an unchanged tick waits for the periodic one.
        assert!(!publishes_route_target(true, false, 2));
        assert!(publishes_route_target(true, true, 2));
        assert!(publishes_route_target(true, false, ROUTE_SWEEP_EVERY_TICKS));
    }

    #[tokio::test]
    async fn the_control_plane_relays_only_on_a_positive_answer() {
        // A read failure must not open forwarding.
        let failing = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .into_connection();
        assert!(!is_hub(&failing).await);

        // Neither must a missing configuration row.
        let empty = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::network_config::Model>::new()])
            .into_connection();
        assert!(!is_hub(&empty).await);
    }

    /// A clean-up that iptables refused at first works once the operator has
    /// fixed that, without a restart: every tick asks for it again.
    #[tokio::test]
    async fn every_overlay_tick_with_the_mesh_off_removes_its_firewall_rules() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let removed = std::sync::Mutex::new(Vec::new());
        let remove = |key_dir: &Path| {
            removed.lock().unwrap().push(key_dir.to_path_buf());
            std::future::ready(())
        };
        let key_dir = Path::new("/data/wireguard");
        for _ in 0..2 {
            // Nothing was rebuilt, so the overlay is not set up again.
            assert!(!mesh_tick(None, Some(key_dir), &db, remove).await);
        }
        assert_eq!(*removed.lock().unwrap(), [key_dir, key_dir]);
        // Nowhere to read whether this node was ever on the mesh.
        assert!(!mesh_tick(None, None, &db, remove).await);
        assert_eq!(removed.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_unverified_lockdown_leaves_the_peers_alone() {
        let key_dir = tempfile::tempdir().unwrap();
        let cidr: Ipv4Net = "10.201.0.0/24".parse().unwrap();
        let end = MeshEnd {
            interface: temps_wireguard::mesh::MeshInterface {
                address: crate::mesh::control_plane_mesh_address(cidr),
                prefix_len: cidr.prefix_len(),
                listen_port: 51820,
                mtu: 1420,
            },
            key: temps_wireguard::mesh::MeshKey::load_or_create(key_dir.path()).unwrap(),
            endpoint: None,
            settings: crate::mesh::MeshSettings {
                cidr,
                port: 51820,
                node_api_port: 51820,
            },
            vxlan_port: 4789,
        };
        // Nothing queued: reading the peers to reconcile would be a query.
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let lockdown = Err(NetworkError::UnsupportedPlatform { target: "test" });

        // Not the hub, so the process-wide relay flag other tests read stays
        // as it was.
        assert!(!tend_mesh_after_lockdown(&end, &db, false, lockdown).await);
        assert!(
            db.into_transaction_log().is_empty(),
            "the mesh peers were read for reconciliation despite the failed lockdown"
        );
    }
}
