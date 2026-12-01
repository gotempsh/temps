// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Direct worker ingress (ADR 058 D7).
//!
//! The worker decides what its control plane may do, in `agent.json`:
//! `off` binds nothing, `fixed` binds where the worker says, `delegated` binds
//! where the route snapshot says and follows it as it changes. The setting is
//! re-read every few seconds, so `temps agent ingress …` applies without a
//! restart; `--public-ingress-address` on the command line pins this run to
//! `fixed`. The agent reports its mode, the host addresses it could bind and
//! what it bound, so the console can show them.
//!
//! A worker enrolled before worker ingress has no key for certificate
//! bundles: one is generated here and registered with the node token.

use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use temps_core::worker_ingress::{IngressMode, ListenerReport, LocalIngress, ReportedInterface};
use tokio::sync::{watch, Notify};
use tracing::{debug, info, warn};

use crate::public_ingress::{self, PublicIngressConfig, PublicIngressHandle};
use crate::route_store::{PublicListen, SharedRouteStore};

const REPORT_INTERVAL: Duration = Duration::from_secs(60);
const RETRY_INTERVAL: Duration = Duration::from_secs(15);
/// How often `agent.json` is re-read for a changed ingress setting.
const RELOAD_INTERVAL: Duration = Duration::from_secs(5);

static LISTEN: OnceLock<watch::Sender<Option<PublicListen>>> = OnceLock::new();
/// The worker's ingress mode in force, for the other ways in (connectors).
/// Unset until [`start`].
static MODE: OnceLock<watch::Sender<IngressMode>> = OnceLock::new();

/// How long listing Docker's networks may take before the listener admits
/// nobody.
const DOCKER_NETWORKS_TIMEOUT: Duration = Duration::from_secs(5);

/// Every subnet Docker manages on this host, by network name. Interface
/// names alone miss a bridge Docker was told to name (`appnet0`). An error
/// admits nobody: the caller cannot tell a range is clear of them.
async fn docker_networks(
    docker: Option<&bollard::Docker>,
) -> Result<Vec<(String, ipnet::IpNet)>, String> {
    let Some(docker) = docker else {
        return Ok(Vec::new());
    };
    let listed = tokio::time::timeout(
        DOCKER_NETWORKS_TIMEOUT,
        docker.list_networks(None::<bollard::query_parameters::ListNetworksOptions>),
    )
    .await
    .map_err(|_| "listing Docker's networks timed out, so no range is admitted".to_string())?
    .map_err(|error| {
        format!("could not list Docker's networks ({error}), so no range is admitted")
    })?;
    Ok(listed
        .into_iter()
        .flat_map(|network| {
            let name = network.name.unwrap_or_default();
            network
                .ipam
                .and_then(|ipam| ipam.config)
                .unwrap_or_default()
                .into_iter()
                .filter_map(move |config| {
                    let subnet = config.subnet?.parse::<ipnet::IpNet>().ok()?;
                    Some((name.clone(), subnet))
                })
        })
        .collect())
}

/// What this worker allows right now, or `None` before [`start`].
pub fn current_mode() -> Option<IngressMode> {
    MODE.get().map(|sender| *sender.borrow())
}

/// Hold the worker's ingress mode for the other ways in (connectors)
/// without running the public listeners: a Mac worker's edge (ADR-123) has
/// no address the LAN or the internet reaches, so it binds no public
/// ingress, but a tunnel still runs only where the worker delegated.
pub fn hold_mode(mode: IngressMode) {
    if MODE.set(watch::channel(mode).0).is_err() {
        publish_mode(mode);
    }
}

/// Wakes when the worker's ingress mode changes.
pub fn watch_mode() -> Option<watch::Receiver<IngressMode>> {
    MODE.get().map(|sender| sender.subscribe())
}

fn publish_mode(mode: IngressMode) {
    if let Some(sender) = MODE.get() {
        sender.send_if_modified(|current| {
            let changed = *current != mode;
            *current = mode;
            changed
        });
    }
}

/// Hand the latest listen settings from the control plane to the manager.
/// A no-op before [`start`], so the route sync client can call it always.
pub fn apply_listen(listen: Option<PublicListen>) {
    if let Some(sender) = LISTEN.get() {
        sender.send_if_modified(|current| {
            if *current == listen {
                false
            } else {
                *current = listen;
                true
            }
        });
    }
}

pub struct ManagerConfig {
    /// Key saved by `temps join`, if this worker was enrolled with one.
    pub private_key_b64: Option<String>,
    /// Where a self-generated key is kept.
    pub data_dir: PathBuf,
    pub control_plane_url: String,
    pub control_plane_ca: Option<crate::ControlPlaneCa>,
    pub node_id: i32,
    pub node_token: String,
    /// The setting in force at startup.
    pub ingress: LocalIngress,
    /// Started with `--public-ingress-address`: keep `ingress`, ignore
    /// `agent.json`.
    pub pinned: bool,
    /// `agent.json`, re-read for `temps agent ingress` changes.
    pub config_path: PathBuf,
    /// Docker on this worker: a private listener never admits a range over
    /// one of its networks, whatever its bridge is called.
    pub docker: Option<bollard::Docker>,
}

impl ManagerConfig {
    fn key(&self) -> KeyConfig {
        KeyConfig {
            private_key_b64: self.private_key_b64.clone(),
            data_dir: self.data_dir.clone(),
            control_plane_url: self.control_plane_url.clone(),
            control_plane_ca: self.control_plane_ca.clone(),
            node_id: self.node_id,
            node_token: self.node_token.clone(),
        }
    }
}

/// What provisioning this node's ingress key needs.
pub struct KeyConfig {
    /// Key saved by `temps join`, if this worker was enrolled with one.
    pub private_key_b64: Option<String>,
    /// Where a self-generated key is kept (`public-ingress.key`).
    pub data_dir: PathBuf,
    pub control_plane_url: String,
    pub control_plane_ca: Option<crate::ControlPlaneCa>,
    pub node_id: i32,
    pub node_token: String,
}

/// Provision and register this node's ingress key without running the
/// listeners, retrying until the control plane has it or `shutdown`: an edge
/// that binds no public ingress (a Mac worker's, ADR-123) still opens the
/// certificate bundles and sealed requests the control plane sends the node.
/// Reuses the key from `temps join` or a saved `public-ingress.key`, and
/// generates one only when there is neither, as [`start`] does.
pub fn provision_key(config: KeyConfig, shutdown: Arc<Notify>) {
    tokio::spawn(async move {
        let client = match crate::with_control_plane_trust(
            reqwest::Client::builder().timeout(Duration::from_secs(15)),
            config.control_plane_ca.clone(),
        )
        .build()
        {
            Ok(client) => client,
            Err(error) => {
                warn!(%error, "cannot provision the ingress key: building the control-plane client failed");
                return;
            }
        };
        let base = config.control_plane_url.trim_end_matches('/').to_string();
        let mut have_key = false;
        loop {
            match ensure_key(&config, &client, &base, have_key).await {
                Ok((_, true)) => return,
                Ok((_, false)) => have_key = true,
                Err(error) => warn!(%error, "public ingress key unavailable"),
            }
            tokio::select! {
                _ = shutdown.notified() => return,
                _ = tokio::time::sleep(RETRY_INTERVAL) => {}
            }
        }
    });
}

pub fn start(
    config: ManagerConfig,
    store: SharedRouteStore,
    shutdown: Arc<Notify>,
    initial: Option<PublicListen>,
) {
    let _ = MODE.set(watch::channel(config.ingress.mode).0);
    let (sender, receiver) = watch::channel(initial);
    if LISTEN.set(sender).is_err() {
        warn!("public ingress manager already started");
        return;
    }
    tokio::spawn(run(config, store, shutdown, receiver));
}

struct Bound {
    http: SocketAddr,
    https: SocketAddr,
    /// The private listener (ADR 064 D5), not a public one.
    private: bool,
    handle: PublicIngressHandle,
}

/// How often the private listener's addresses are checked from inside
/// (ADR 064 D7), when nothing changed.
const PRIVATE_CHECK_INTERVAL: Duration = Duration::from_secs(300);
/// Most private addresses checked in one pass, as `private_check::check_all`.
const PRIVATE_CHECK_LIMIT: usize = 64;
/// Private addresses checked at once. Each check can take ~20 s (lookup and
/// connect timeouts), and the manager loop waits for the pass: one at a time,
/// 64 addresses would hold off re-reading agent.json, rebinding and the
/// listener report for over 20 minutes.
const PRIVATE_CHECK_CONCURRENCY: usize = 8;

/// Check the private listener's addresses (ADR 064 D7) a few at a time,
/// reporting them in the snapshot's order.
async fn check_private_routes(
    routes: &[crate::route_store::PrivateRouteEntry],
) -> Vec<temps_core::worker_ingress::PrivateCheck> {
    use futures::StreamExt;
    use temps_core::worker_ingress::PRIVATE_HTTPS_PORT;

    use crate::private_check::{check, SystemResolver};

    // The futures are built up front: a lazily mapped stream inside the
    // spawned manager task trips rustc's "FnOnce is not general enough".
    let checks: Vec<_> = routes
        .iter()
        .take(PRIVATE_CHECK_LIMIT)
        .map(|entry| check(entry, &SystemResolver, None, PRIVATE_HTTPS_PORT))
        .collect();
    futures::stream::iter(checks)
        .buffered(PRIVATE_CHECK_CONCURRENCY)
        .collect()
        .await
}

async fn run(
    config: ManagerConfig,
    store: SharedRouteStore,
    shutdown: Arc<Notify>,
    mut listen: watch::Receiver<Option<PublicListen>>,
) {
    let client = match crate::with_control_plane_trust(
        reqwest::Client::builder().timeout(Duration::from_secs(15)),
        config.control_plane_ca.clone(),
    )
    .build()
    {
        Ok(client) => client,
        Err(error) => {
            public_ingress::record_failure(format!("control-plane client: {error}"));
            return;
        }
    };
    let base = config.control_plane_url.trim_end_matches('/').to_string();
    let mut key: Option<String> = None;
    let mut key_registered = false;
    let mut bound: Option<Bound> = None;
    let mut last_reported: Option<ListenerReport> = None;
    let mut last_report_at = tokio::time::Instant::now() - REPORT_INTERVAL;
    let mut local = config.ingress.clone();
    let mut retry_at = tokio::time::Instant::now();
    // The last failed bind, so it is retried every RETRY_INTERVAL rather
    // than on every pass.
    let mut failed: Option<((SocketAddr, SocketAddr), String, tokio::time::Instant)> = None;
    // Inside checks of the private addresses (ADR 064 D7), and what they
    // were run against, so a changed snapshot is checked at once.
    let mut private_checks: Vec<temps_core::worker_ingress::PrivateCheck> = Vec::new();
    let mut private_checked: Option<(
        Vec<crate::route_store::PrivateRouteEntry>,
        tokio::time::Instant,
    )> = None;
    // ADR 065: tailscaled, driven only with `--tailscale-serve`.
    let mut tailscale = crate::tailscale_serve::ServeManager::new(store.clone());
    let node_name = host_name();

    loop {
        if !config.pinned {
            if let Some(saved) = read_local_ingress(&config.config_path) {
                if saved != local {
                    info!(
                        mode = saved.mode.as_str(),
                        "ingress setting changed on this worker"
                    );
                    local = saved;
                }
            }
        }
        publish_mode(local.mode);

        // In every ingress mode: this key also opens the requests the control
        // plane seals to this node, so a worker that joined before keys existed
        // needs one even if it never serves public traffic.
        if (key.is_none() || !key_registered) && tokio::time::Instant::now() >= retry_at {
            retry_at = tokio::time::Instant::now() + RETRY_INTERVAL;
            match ensure_key(&config.key(), &client, &base, key.is_some()).await {
                Ok((private, registered)) => {
                    key = Some(private);
                    key_registered = registered;
                }
                Err(error) => warn!(%error, "public ingress key unavailable"),
            }
        }

        let desired = listen.borrow_and_update().clone();
        let target = resolve(&local, desired.as_ref());
        let private = local.mode == IngressMode::Private;
        let mut error = None;

        // ADR-115 D8: who the private listener admits, decided from where it
        // is to listen and published before it is bound, moved or checked: a
        // new listener never serves with nobody admitted, a narrowed consent
        // stops admitting a removed range before a slow check batch rather
        // than after it, and the checks below run against the ranges in
        // force. A range over a container network, or no range to admit,
        // admits nobody, with the reason.
        // Docker's own networks too: a bridge it was told to name has no
        // telltale interface name. Unreadable, they admit nobody.
        let docker = if private {
            docker_networks(config.docker.as_ref()).await
        } else {
            Ok(Vec::new())
        };
        let admit_decision = match docker {
            Ok(docker) => admit_for_target(&local, &target, &local_networks(), &docker),
            Err(why) => admit_for_target(&local, &target, &local_networks(), &[]).map(|_| Err(why)),
        };
        let admit = match &admit_decision {
            Some(Ok(admit)) => admit.clone(),
            _ => Vec::new(),
        };
        store.set_private_admit(admit.clone());
        match target {
            Ok(None) => {
                if let Some(current) = bound.take() {
                    info!(http = %current.http, https = %current.https, "public worker ingress turned off; releasing ports");
                    current.handle.stop();
                }
            }
            Ok(Some((http, https))) => {
                let unchanged = bound.as_ref().is_some_and(|b| {
                    b.http == http
                        && b.https == https
                        && b.private == private
                        && b.handle.is_ready()
                });
                let backing_off = failed.as_ref().filter(|(target, _, at)| {
                    *target == (http, https) && tokio::time::Instant::now() < *at
                });
                if let (false, Some((_, message, _))) = (unchanged, backing_off) {
                    error = Some(message.clone());
                } else if !unchanged {
                    if let Some(current) = bound.take() {
                        info!(from = %current.http, to = %http, "public worker ingress moving");
                        current.handle.stop();
                        // Let the aborted accept loops drop their sockets.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    match key.clone() {
                        None => error = Some(
                            "no ingress key yet: waiting to register one with the control plane"
                                .to_string(),
                        ),
                        Some(private_key_b64) => {
                            let ingress = PublicIngressConfig {
                                http_address: http,
                                https_address: https,
                                private_key_b64,
                                control_plane_url: config.control_plane_url.clone(),
                                control_plane_ca: config.control_plane_ca.clone(),
                                node_id: config.node_id,
                                node_token: config.node_token.clone(),
                                private,
                                tailnet: Some(tailscale.identity()),
                            };
                            match public_ingress::spawn(ingress, store.clone(), shutdown.clone())
                                .await
                            {
                                Ok(handle) => {
                                    failed = None;
                                    info!(http = %handle.http_address(), https = %handle.https_address(), mode = local.mode.as_str(), "public worker ingress started");
                                    bound = Some(Bound {
                                        http: handle.http_address(),
                                        https: handle.https_address(),
                                        private,
                                        handle,
                                    });
                                }
                                Err(e) => {
                                    let message = explain_bind_error(&e.to_string(), http, https);
                                    warn!(error = %message, "public worker ingress failed to start");
                                    public_ingress::record_failure(message.clone());
                                    failed = Some((
                                        (http, https),
                                        message.clone(),
                                        tokio::time::Instant::now() + RETRY_INTERVAL,
                                    ));
                                    error = Some(message);
                                }
                            }
                        }
                    }
                }
            }
            Err(message) => {
                if let Some(current) = bound.take() {
                    current.handle.stop();
                }
                public_ingress::record_failure(message.clone());
                error = Some(message);
            }
        }

        // ADR 064 D7: the private listener's addresses, checked from here.
        match bound.as_ref().filter(|b| b.private && b.handle.is_ready()) {
            Some(_) => {
                let routes = store.private_routes();
                let due = private_checked.as_ref().is_none_or(|(checked, at)| {
                    *checked != routes || at.elapsed() >= PRIVATE_CHECK_INTERVAL
                });
                if due {
                    private_checks = check_private_routes(&routes).await;
                    private_checked = Some((routes, tokio::time::Instant::now()));
                }
            }
            None => {
                private_checks.clear();
                private_checked = None;
            }
        }

        // ADR 065 D11: a worker that never opted in and serves nothing
        // through tailscaled reports nothing about it, and its agent never
        // opens tailscaled's socket.
        let tailscale_report = if local.tailscale_serve || !store.serve_entries().is_empty() {
            Some(
                tailscale
                    .pass(&crate::tailscale_serve::PassInput {
                        consent: local.tailscale_serve,
                        node: node_name.clone(),
                        private_listener: bound
                            .as_ref()
                            .filter(|b| b.private && b.handle.is_ready())
                            .map(|b| b.https),
                    })
                    .await,
            )
        } else {
            // D11: without consent tailscaled is never asked who anyone is.
            tailscale.identity().set_api(None);
            None
        };

        // What was admitted above, reported only while a private listener
        // is bound. A refusal stops the control plane from making new
        // addresses private here, with the reason; the same ranges gate
        // every private request here, so routes already in the snapshot
        // follow the consent as it is now, not as it was when their address
        // was applied.
        let admit = if bound.as_ref().is_some_and(|b| b.private) {
            if let (None, Some(Err(why))) = (&error, &admit_decision) {
                error = Some(why.clone());
            }
            admit
        } else {
            Vec::new()
        };
        let report = ListenerReport {
            admit: admit.iter().map(ToString::to_string).collect(),
            interfaces: host_interfaces(),
            http: bound.as_ref().map(|b| b.http.to_string()),
            https: bound.as_ref().map(|b| b.https.to_string()),
            mode: Some(local.mode),
            error: error.clone(),
            private_checks: private_checks.clone(),
            tailscale: tailscale_report,
            // What this agent enforces: the signed-in gate on every listener
            // (ADR 065 D7) and who a tailnet visitor is (D6). Informational
            // for the console; snapshots trust only what each request
            // declares.
            capabilities: crate::route_sync_client::DECLARED_CAPABILITIES
                .iter()
                .map(|c| c.to_string())
                .collect(),
        };
        if last_reported.as_ref() != Some(&report) || last_report_at.elapsed() >= REPORT_INTERVAL {
            match send_report(&client, &base, &config, &report).await {
                Ok(()) => {
                    last_reported = Some(report);
                    last_report_at = tokio::time::Instant::now();
                }
                Err(e) => debug!(error = %e, "could not report public ingress listener"),
            }
        }

        tokio::select! {
            _ = shutdown.notified() => {
                if let Some(current) = bound.take() {
                    current.handle.stop();
                }
                return;
            }
            changed = listen.changed() => if changed.is_err() { return },
            _ = tokio::time::sleep(RELOAD_INTERVAL) => {}
        }
    }
}

/// Where to bind under `local`, given what the control plane asks for.
fn resolve(
    local: &LocalIngress,
    desired: Option<&PublicListen>,
) -> Result<Option<(SocketAddr, SocketAddr)>, String> {
    let (address, http_port, https_port) = match local.mode {
        IngressMode::Off => return Ok(None),
        // `--tailscale-serve` alone (ADR 065 D2): served only through
        // Tailscale Serve, no listener of its own.
        IngressMode::Private
            if local.tailscale_serve && local.listen.is_none() && local.interface.is_none() =>
        {
            return Ok(None)
        }
        IngressMode::Private => {
            let ip = private_listen_address(local, &own_addresses())?;
            return Ok(Some((
                SocketAddr::new(ip, temps_core::worker_ingress::PRIVATE_HTTP_PORT),
                SocketAddr::new(ip, temps_core::worker_ingress::PRIVATE_HTTPS_PORT),
            )));
        }
        IngressMode::Fixed => (local.listen, local.http_port, local.https_port),
        IngressMode::Delegated => {
            // Off in the console, or a control plane that predates modes.
            let Some(desired) = desired else {
                return Ok(None);
            };
            let address = match desired.address.as_deref() {
                Some(text) => {
                    let ip = text.parse::<IpAddr>().map_err(|_| {
                        format!(
                            "listen address '{text}' from the control plane is not an IP address"
                        )
                    })?;
                    check_delegated_address(ip, &own_addresses())?;
                    Some(ip)
                }
                None => None,
            };
            (address, desired.http_port, desired.https_port)
        }
    };
    let address = match address {
        Some(ip) => ip,
        None => default_route_address().ok_or_else(|| {
            "listen address is automatic, but this worker has no IPv4 default route to take it from; choose an address".to_string()
        })?,
    };
    Ok(Some((
        SocketAddr::new(address, http_port),
        SocketAddr::new(address, https_port),
    )))
}

/// Where `private` mode binds (ADR 064 D5): the saved address, or the named
/// interface's (`tailscale0`), IPv4 first; only ever a private address. The
/// control plane checks the same on what the worker reports.
fn private_listen_address(
    local: &LocalIngress,
    own: &[(String, IpAddr)],
) -> Result<IpAddr, String> {
    use temps_core::worker_ingress::{check_private_listen, TAILSCALE_INTERFACE};
    let ip = match (&local.interface, local.listen) {
        (Some(interface), _) => {
            let mut found: Vec<IpAddr> = own
                .iter()
                .filter(|(name, ip)| name == interface && check_private_listen(*ip).is_ok())
                .map(|(_, ip)| *ip)
                .collect();
            found.sort_by_key(|ip| !ip.is_ipv4());
            match found.first() {
                Some(ip) => *ip,
                None if interface == TAILSCALE_INTERFACE => {
                    return Err(format!(
                        "private ingress listens on Tailscale, but this worker has no \
                         {TAILSCALE_INTERFACE} address. Start Tailscale (`tailscale up`), or run \
                         `temps agent ingress private --listen <a private address of this machine>`."
                    ))
                }
                None => {
                    return Err(format!(
                        "private ingress listens on {interface}, which has no private address on \
                         this worker. Run `temps agent ingress private --listen tailscale` or with \
                         a private address of this machine."
                    ))
                }
            }
        }
        (None, Some(ip)) => ip,
        (None, None) => {
            return Err(
                "private ingress has no listen address. Run `temps agent ingress private \
                 --listen tailscale`."
                    .to_string(),
            )
        }
    };
    check_private_listen(ip).map_err(|why| format!("refused private listen address: {why}"))?;
    if !own.iter().any(|(_, address)| *address == ip) {
        return Err(format!(
            "{ip} is not an address of this worker. Run `temps agent ingress private --listen \
             tailscale`, or with one of this machine's private addresses."
        ));
    }
    Ok(ip)
}

/// Interface name prefixes that are Temps' own or container networking: the
/// WireGuard mesh (`temps-wg0`), the overlay, Docker and CNI bridges. Never a
/// public listener, and never reported as a candidate.
const NON_PUBLIC_INTERFACES: &[&str] = &[
    "docker", "br-", "veth", "temps", "cni", "virbr", "flannel", "lo",
];

/// Every address on this host with its interface name.
/// Every address on this host with its interface, prefix and whether it is
/// Tailscale's (ADR-115 D8). The control plane reads its own the same way.
pub fn local_networks() -> Vec<temps_core::private_network::LocalNetwork> {
    if_addrs::get_if_addrs()
        .map(|interfaces| {
            interfaces
                .iter()
                .map(|interface| {
                    let prefix = match &interface.addr {
                        if_addrs::IfAddr::V4(v4) => u32::from(v4.netmask).count_ones(),
                        if_addrs::IfAddr::V6(v6) => u128::from(v6.netmask).count_ones(),
                    } as u8;
                    let address = interface.ip();
                    temps_core::private_network::LocalNetwork {
                        interface: interface.name.clone(),
                        address,
                        prefix,
                        tailscale: temps_core::private_network::is_tailscale_interface(
                            &interface.name,
                            address,
                            prefix,
                        ),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Who a private listener at `target` admits, before it is bound: `None`
/// when nothing private is to be served there.
pub fn admit_for_target(
    local: &LocalIngress,
    target: &Result<Option<(SocketAddr, SocketAddr)>, String>,
    own: &[temps_core::private_network::LocalNetwork],
    docker: &[(String, temps_core::private_network::IpNet)],
) -> Option<Result<Vec<temps_core::private_network::IpNet>, String>> {
    match target {
        Ok(Some((_, https))) if local.mode == IngressMode::Private => {
            Some(private_admit(local, https.ip(), own, docker))
        }
        _ => None,
    }
}

/// What a private listener on `listener` admits (ADR-115 D8): the ranges
/// its owner named, else the listen interface's subnet (Tailscale's ranges
/// on Tailscale), never a range over one of this host's container bridges
/// or Docker's networks (`docker`).
pub fn private_admit(
    local: &LocalIngress,
    listener: IpAddr,
    own: &[temps_core::private_network::LocalNetwork],
    docker: &[(String, temps_core::private_network::IpNet)],
) -> Result<Vec<temps_core::private_network::IpNet>, String> {
    use temps_core::private_network::{
        container_overlap, default_admit, is_container_interface, parse_admits,
    };
    let admit = if local.admit.is_empty() {
        let network = own
            .iter()
            .find(|n| n.address == listener)
            .ok_or_else(|| format!("{listener} is no longer an address of this worker"))?;
        default_admit(network)?
    } else {
        parse_admits(&local.admit)?
    };
    let containers: Vec<(String, temps_core::private_network::IpNet)> = own
        .iter()
        .filter(|n| is_container_interface(&n.interface))
        .filter_map(|n| Some((n.interface.clone(), n.subnet()?)))
        .chain(docker.iter().cloned())
        .collect();
    if let Some(why) = container_overlap(&admit, &containers) {
        return Err(why.replace("`--admit`", "`temps agent ingress private --admit`"));
    }
    Ok(admit)
}

fn own_addresses() -> Vec<(String, IpAddr)> {
    if_addrs::get_if_addrs()
        .map(|interfaces| {
            interfaces
                .into_iter()
                .map(|i| (i.name.clone(), i.ip()))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the control plane may make this worker listen on `ip` in
/// `delegated` mode. Delegation lets it pick among the worker's public-facing
/// addresses, nothing more: not every address at once, not loopback, and not
/// the mesh, overlay or a container network, which would expose services the
/// worker only shares with the cluster.
fn check_delegated_address(ip: IpAddr, own: &[(String, IpAddr)]) -> Result<(), String> {
    let refuse = |why: String| {
        Err(format!(
            "refused listen address {ip} from the control plane: {why}. Choose one of this worker's own addresses in the console, or set `temps agent ingress fixed` on the worker."
        ))
    };
    if ip.is_unspecified() {
        return refuse(
            "it would listen on every address of this worker, including the private mesh".into(),
        );
    }
    if ip.is_loopback() {
        return refuse("it is a loopback address".into());
    }
    match own.iter().find(|(_, address)| *address == ip) {
        None => refuse("it is not an address of this worker".into()),
        Some((name, _)) if NON_PUBLIC_INTERFACES.iter().any(|p| name.starts_with(p)) => refuse(
            format!("it belongs to {name}, a private mesh, overlay or container network"),
        ),
        Some(_) => Ok(()),
    }
}

/// The ingress setting saved in `agent.json`, or `None` when it can't be
/// read (keep the current one).
fn read_local_ingress(path: &std::path::Path) -> Option<LocalIngress> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<crate::AgentConfig>(&text) {
        Ok(config) => Some(config.local_ingress()),
        Err(error) => {
            debug!(%error, path = %path.display(), "agent config unreadable; keeping the current ingress setting");
            None
        }
    }
}

fn explain_bind_error(error: &str, http: SocketAddr, https: SocketAddr) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("address already in use") {
        format!("another program already listens on {http} or {https} (a web server such as nginx, Caddy or Traefik?). Stop it, or choose other local ports in the console and forward 80 and 443 to them.")
    } else if lower.contains("cannot assign requested address")
        || lower.contains("address not available")
    {
        format!("{} is not an address of this machine. Behind NAT, listen on the local interface address and enter the router's public IP as the public address.", http.ip())
    } else if lower.contains("permission denied") {
        format!("the agent may not bind ports {} and {}: ports below 1024 need root or CAP_NET_BIND_SERVICE. Run the agent service as root, or choose ports above 1024 and forward 80 and 443 to them.", http.port(), https.port())
    } else {
        error.to_string()
    }
}

/// This machine's host name, for the worker's own messages.
fn host_name() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname writes at most
    // that many bytes.
    let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
    match (result, std::str::from_utf8(&buffer[..end])) {
        (0, Ok(name)) if !name.is_empty() => name.split('.').next().unwrap_or(name).to_string(),
        _ => "this worker".to_string(),
    }
}

/// The source address the kernel picks for the default IPv4 route. Connecting
/// a UDP socket sends nothing; it only resolves the route.
fn default_route_address() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

/// Host addresses a public listener could bind: Temps' own devices, container
/// bridges, loopback and link-local left out.
fn host_interfaces() -> Vec<ReportedInterface> {
    const SKIP: &[&str] = NON_PUBLIC_INTERFACES;
    let default = default_route_address();
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut out: Vec<ReportedInterface> = interfaces
        .into_iter()
        .filter(|i| !i.is_loopback() && !SKIP.iter().any(|p| i.name.starts_with(p)))
        .filter(|i| match i.ip() {
            IpAddr::V4(v4) => !v4.is_link_local(),
            IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
        })
        .map(|i| ReportedInterface {
            default_route: Some(i.ip()) == default,
            tailscale: is_tailscale(&i.name, i.ip()),
            address: i.ip().to_string(),
            name: i.name,
        })
        .collect();
    out.sort_by(|a, b| {
        b.default_route
            .cmp(&a.default_route)
            .then(a.name.cmp(&b.name))
    });
    out.dedup();
    out
}

/// Tailscale's interface, as `--listen tailscale` finds it.
fn is_tailscale(name: &str, ip: IpAddr) -> bool {
    name == temps_core::worker_ingress::TAILSCALE_INTERFACE
        && temps_core::worker_ingress::check_private_listen(ip).is_ok()
}

/// The private key to bind with, and whether the control plane has its
/// public half. A key from `temps join` was registered at enrollment.
async fn ensure_key(
    config: &KeyConfig,
    client: &reqwest::Client,
    base: &str,
    have_key: bool,
) -> Result<(String, bool), String> {
    if let Some(key) = &config.private_key_b64 {
        return Ok((key.clone(), true));
    }
    let path = config.data_dir.join("public-ingress.key");
    let (private, public) = match std::fs::read_to_string(&path) {
        Ok(saved) => {
            let private = saved.trim().to_string();
            let public = public_half(&private)?;
            (private, public)
        }
        Err(_) if !have_key => {
            let (private, public) = temps_core::worker_ingress::generate_ingress_key()
                .map_err(|e| format!("generate ingress key: {e}"))?;
            write_private(&path, &private)?;
            info!(path = %path.display(), "generated an ingress key for certificate bundles");
            (private, public)
        }
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let url = format!(
        "{base}/api/internal/nodes/{}/public-ingress/key",
        config.node_id
    );
    let registered = match client
        .post(&url)
        .bearer_auth(&config.node_token)
        .json(&serde_json::json!({ "public_key": public }))
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => true,
        Ok(response) => {
            let status = response.status();
            let reason = response.text().await.unwrap_or_default();
            let reason = reason.chars().take(500).collect::<String>();
            warn!(%status, %reason, "control plane did not accept the ingress key; HTTPS certificates cannot reach this worker until it does");
            public_ingress::record_failure(format!(
                "the control plane did not accept this worker's ingress key ({status}): {reason}"
            ));
            false
        }
        Err(e) => {
            debug!(error = %e, "could not register the ingress key yet");
            false
        }
    };
    Ok((private, registered))
}

fn public_half(private_b64: &str) -> Result<String, String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let bytes: [u8; 32] = STANDARD
        .decode(private_b64)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or("saved ingress key is not a base64 X25519 key")?;
    let secret = x25519_dalek::StaticSecret::from(bytes);
    Ok(STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()))
}

fn write_private(path: &std::path::Path, private: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("key.part");
    std::fs::write(&tmp, private).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("save {}: {e}", path.display()))
}

async fn send_report(
    client: &reqwest::Client,
    base: &str,
    config: &ManagerConfig,
    report: &ListenerReport,
) -> Result<(), String> {
    let url = format!(
        "{base}/api/internal/nodes/{}/public-ingress/report",
        config.node_id
    );
    let response = client
        .post(&url)
        .bearer_auth(&config.node_token)
        .json(report)
        .send()
        .await
        .map_err(|e| format!("POST {url}: {e}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        // A control plane that predates console-managed ingress.
        return Ok(());
    }
    response
        .error_for_status()
        .map(|_| ())
        .map_err(|e| format!("POST {url}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worker that joined before keys existed must get one even if it
    /// never serves public traffic: the control plane has nothing else to
    /// encrypt its environment variables and secrets to.
    #[tokio::test]
    async fn a_worker_with_ingress_off_still_provisions_and_registers_its_key() {
        use axum::{extract::Json, http::HeaderMap, routing::post, Router};

        type Seen = Arc<std::sync::Mutex<Option<(String, String)>>>;
        let seen: Seen = Default::default();
        let recorded = seen.clone();
        let registered = Arc::new(Notify::new());
        let notify = registered.clone();
        let app = Router::new().route(
            "/api/internal/nodes/7/public-ingress/key",
            post(
                move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                    let recorded = recorded.clone();
                    let notify = notify.clone();
                    async move {
                        *recorded.lock().unwrap() = Some((
                            headers["authorization"].to_str().unwrap().to_string(),
                            body["public_key"].as_str().unwrap().to_string(),
                        ));
                        notify.notify_one();
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let data = tempfile::tempdir().unwrap();
        let shutdown = Arc::new(Notify::new());
        let (_listen, receiver) = watch::channel(None);
        let manager = tokio::spawn(run(
            ManagerConfig {
                private_key_b64: None,
                data_dir: data.path().to_path_buf(),
                control_plane_url: format!("http://{address}"),
                control_plane_ca: None,
                node_id: 7,
                node_token: "node-token".to_string(),
                ingress: LocalIngress::default(),
                pinned: true,
                config_path: data.path().join("agent.json"),
                docker: None,
            },
            Arc::new(crate::route_store::RouteStore::new(
                data.path().join("routes.json"),
            )),
            shutdown,
            receiver,
        ));
        assert_eq!(LocalIngress::default().mode, IngressMode::Off);

        tokio::time::timeout(Duration::from_secs(30), registered.notified())
            .await
            .expect("the worker never registered a key with ingress off");
        manager.abort();

        let (authorization, public) = seen.lock().unwrap().take().unwrap();
        assert_eq!(authorization, "Bearer node-token");
        let saved = std::fs::read_to_string(data.path().join("public-ingress.key")).unwrap();
        assert_eq!(public_half(saved.trim()).unwrap(), public);
    }

    /// A Mac worker's edge binds no listener (ADR-123) but still gives a
    /// worker enrolled without a key one, and registers it.
    #[tokio::test]
    async fn an_edge_without_listeners_provisions_and_registers_the_key() {
        use axum::{extract::Json, routing::post, Router};

        type Seen = Arc<std::sync::Mutex<Option<String>>>;
        let seen: Seen = Default::default();
        let recorded = seen.clone();
        let registered = Arc::new(Notify::new());
        let notify = registered.clone();
        let app = Router::new().route(
            "/api/internal/nodes/7/public-ingress/key",
            post(move |Json(body): Json<serde_json::Value>| {
                let recorded = recorded.clone();
                let notify = notify.clone();
                async move {
                    *recorded.lock().unwrap() = Some(body["public_key"].as_str().unwrap().into());
                    notify.notify_one();
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let data = tempfile::tempdir().unwrap();
        let shutdown = Arc::new(Notify::new());
        provision_key(
            KeyConfig {
                private_key_b64: None,
                data_dir: data.path().to_path_buf(),
                control_plane_url: format!("http://{address}"),
                control_plane_ca: None,
                node_id: 7,
                node_token: "node-token".to_string(),
            },
            shutdown.clone(),
        );
        tokio::time::timeout(Duration::from_secs(30), registered.notified())
            .await
            .expect("the edge never registered a key");
        shutdown.notify_waiters();

        let public = seen.lock().unwrap().take().unwrap();
        let saved = std::fs::read_to_string(data.path().join("public-ingress.key")).unwrap();
        assert_eq!(public_half(saved.trim()).unwrap(), public);
    }

    // Checked a few at a time, the results keep the snapshot's order and the
    // pass stops at the limit. A listener that is not an address fails
    // before any lookup, so nothing here touches the network.
    #[tokio::test]
    async fn private_checks_keep_the_snapshot_order_and_stop_at_the_limit() {
        use crate::route_store::{PrivateRouteEntry, RouteEntry};
        let routes: Vec<PrivateRouteEntry> = (0..PRIVATE_CHECK_LIMIT + 6)
            .map(|i| PrivateRouteEntry {
                route: RouteEntry {
                    host: format!("app{i}.tail.example"),
                    backends: Vec::new(),
                    deployment_id: None,
                    project_id: None,
                    environment_id: None,
                    gate: None,
                    shield: None,
                    allowed_callers: Vec::new(),
                    allowed_sandboxes: Vec::new(),
                },
                address_id: format!("a{i}"),
                range: "100.64.0.0/10".into(),
                listener: "not-an-address".into(),
                principals: None,
            })
            .collect();
        let checks = check_private_routes(&routes).await;
        assert_eq!(checks.len(), PRIVATE_CHECK_LIMIT);
        for (i, check) in checks.iter().enumerate() {
            assert_eq!(check.address_id, format!("a{i}"));
        }
    }

    fn host() -> Vec<(String, IpAddr)> {
        vec![
            ("lo".into(), "127.0.0.1".parse().unwrap()),
            ("eth0".into(), "192.168.1.8".parse().unwrap()),
            ("temps-wg0".into(), "10.201.0.3".parse().unwrap()),
            ("docker0".into(), "172.17.0.1".parse().unwrap()),
        ]
    }

    #[test]
    fn delegated_bind_takes_only_a_public_facing_address_of_this_worker() {
        assert!(check_delegated_address("192.168.1.8".parse().unwrap(), &host()).is_ok());
        for (ip, why) in [
            ("0.0.0.0", "every address"),
            ("::", "every address"),
            ("127.0.0.1", "loopback"),
            ("10.201.0.3", "temps-wg0"),
            ("172.17.0.1", "docker0"),
            ("203.0.113.9", "not an address of this worker"),
        ] {
            let error = check_delegated_address(ip.parse().unwrap(), &host()).unwrap_err();
            assert!(error.contains(why), "{ip}: {error}");
        }
    }

    #[test]
    fn private_mode_binds_only_a_private_address_of_this_worker_on_443() {
        let own = vec![
            ("eth0".to_string(), "203.0.113.7".parse().unwrap()),
            (
                "tailscale0".to_string(),
                "fd7a:115c:a1e0::5".parse().unwrap(),
            ),
            ("tailscale0".to_string(), "100.101.102.103".parse().unwrap()),
            ("wlan0".to_string(), "192.168.1.8".parse().unwrap()),
        ];
        let tailscale = LocalIngress {
            mode: IngressMode::Private,
            interface: Some("tailscale0".into()),
            ..LocalIngress::default()
        };
        assert_eq!(
            private_listen_address(&tailscale, &own),
            Ok("100.101.102.103".parse().unwrap())
        );
        let missing = private_listen_address(&tailscale, &own[..1]).unwrap_err();
        assert!(missing.contains("tailscale up"), "{missing}");
        let lan = LocalIngress {
            mode: IngressMode::Private,
            listen: Some("192.168.1.8".parse().unwrap()),
            ..LocalIngress::default()
        };
        assert_eq!(
            private_listen_address(&lan, &own),
            Ok("192.168.1.8".parse().unwrap())
        );
        // agent.json edited by hand: still refused.
        for refused in ["203.0.113.7", "0.0.0.0", "10.9.9.9"] {
            let local = LocalIngress {
                mode: IngressMode::Private,
                listen: Some(refused.parse().unwrap()),
                ..LocalIngress::default()
            };
            assert!(private_listen_address(&local, &own).is_err(), "{refused}");
        }
        assert!(is_tailscale(
            "tailscale0",
            "100.101.102.103".parse().unwrap()
        ));
        assert!(!is_tailscale("eth0", "100.101.102.103".parse().unwrap()));
    }

    #[test]
    fn tailscale_serve_alone_binds_no_listener() {
        let serve_only = LocalIngress {
            mode: IngressMode::Private,
            tailscale_serve: true,
            ..LocalIngress::default()
        };
        assert_eq!(resolve(&serve_only, None), Ok(None));
        // Without consent a private worker still needs an address.
        let neither = LocalIngress {
            mode: IngressMode::Private,
            ..LocalIngress::default()
        };
        assert!(resolve(&neither, None).is_err());
    }

    #[test]
    fn fixed_mode_keeps_the_workers_own_choice() {
        let local = LocalIngress {
            mode: IngressMode::Fixed,
            listen: Some("0.0.0.0".parse().unwrap()),
            interface: None,
            http_port: 80,
            https_port: 443,
            tailscale_serve: false,
            admit: Vec::new(),
        };
        let (http, _) = resolve(&local, None).unwrap().unwrap();
        assert!(http.ip().is_unspecified());
    }

    /// The ranges are decided from where the listener is to be bound, so
    /// they are published before it is: a private target admits its
    /// network, anything else admits nobody.
    #[test]
    fn who_a_listener_admits_is_known_before_it_is_bound() {
        use temps_core::private_network::LocalNetwork;
        let own = vec![LocalNetwork {
            interface: "wg0".into(),
            address: "10.8.0.1".parse().unwrap(),
            prefix: 24,
            tailscale: false,
        }];
        let target = |https: &str| -> Result<Option<(SocketAddr, SocketAddr)>, String> {
            let https: SocketAddr = https.parse().unwrap();
            Ok(Some((SocketAddr::new(https.ip(), 80), https)))
        };
        let private = LocalIngress {
            mode: IngressMode::Private,
            ..LocalIngress::default()
        };
        let admitted = admit_for_target(&private, &target("10.8.0.1:443"), &own, &[])
            .expect("a private target")
            .expect("its network is admitted");
        assert_eq!(admitted, vec!["10.8.0.0/24".parse().unwrap()]);
        // An address that is not this worker's admits nobody, with the reason.
        let refused = admit_for_target(&private, &target("10.9.0.1:443"), &own, &[])
            .expect("a private target")
            .unwrap_err();
        assert!(refused.contains("no longer an address"), "{refused}");
        assert_eq!(admit_for_target(&private, &Ok(None), &own, &[]), None);
        assert_eq!(
            admit_for_target(&private, &Err("unbound".into()), &own, &[]),
            None
        );
        let public = LocalIngress {
            mode: IngressMode::Fixed,
            ..LocalIngress::default()
        };
        assert_eq!(
            admit_for_target(&public, &target("10.8.0.1:443"), &own, &[]),
            None
        );
    }

    #[test]
    fn a_private_listener_admits_its_network_never_the_containers() {
        use temps_core::private_network::LocalNetwork;
        let net = |interface: &str, address: &str, prefix: u8, tailscale: bool| LocalNetwork {
            interface: interface.into(),
            address: address.parse().unwrap(),
            prefix,
            tailscale,
        };
        let own = vec![
            net("wg0", "10.8.0.1", 24, false),
            net("eth0", "172.20.0.5", 16, false),
            net("docker0", "172.17.0.1", 16, false),
            net("tailscale0", "100.101.102.103", 32, true),
        ];
        let local = |admit: &[&str]| LocalIngress {
            mode: IngressMode::Private,
            admit: admit.iter().map(|a| a.to_string()).collect(),
            ..LocalIngress::default()
        };
        let ip = |t: &str| t.parse::<IpAddr>().unwrap();
        let text = |admit: Vec<temps_core::private_network::IpNet>| -> Vec<String> {
            admit.iter().map(ToString::to_string).collect()
        };
        assert_eq!(
            text(private_admit(&local(&[]), ip("10.8.0.1"), &own, &[]).unwrap()),
            ["10.8.0.0/24"]
        );
        assert_eq!(
            text(private_admit(&local(&[]), ip("100.101.102.103"), &own, &[]).unwrap()),
            ["100.64.0.0/10", "fd7a:115c:a1e0::/48"]
        );
        assert_eq!(
            text(private_admit(&local(&["10.8.0.0/28"]), ip("10.8.0.1"), &own, &[]).unwrap()),
            ["10.8.0.0/28"]
        );
        let why =
            private_admit(&local(&["172.16.0.0/12"]), ip("172.20.0.5"), &own, &[]).unwrap_err();
        assert!(why.contains("container network docker0"), "{why}");
        assert!(why.contains("temps agent ingress private --admit"), "{why}");

        // A bridge Docker was told to name `appnet0` has no telltale
        // interface name; its subnet comes from Docker itself.
        let docker = vec![("appnet".to_string(), "10.8.0.0/26".parse().unwrap())];
        let why =
            private_admit(&local(&["10.8.0.0/24"]), ip("10.8.0.1"), &own, &docker).unwrap_err();
        assert!(why.contains("container network appnet"), "{why}");
        assert_eq!(
            text(private_admit(&local(&["10.8.0.128/28"]), ip("10.8.0.1"), &own, &docker).unwrap()),
            ["10.8.0.128/28"]
        );
    }
}
