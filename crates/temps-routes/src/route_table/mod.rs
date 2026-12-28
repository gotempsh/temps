// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Route table with O(1) lookup and automatic PostgreSQL LISTEN/NOTIFY synchronization
//!
//! This module provides a cached routing table that maps hostnames to backend addresses
//! and project IDs. The cache is automatically kept in sync with the database using
//! PostgreSQL triggers and LISTEN/NOTIFY.
//!
//! ## Route Types
//!
//! Routes can be of two types:
//! - **HTTP**: Match on HTTP Host header (Layer 7) - default for most routes
//! - **TLS**: Match on TLS SNI hostname (Layer 4/5) - for TCP passthrough
//!
//! ## Wildcard Support
//!
//! Wildcard patterns like `*.example.com` are supported for both route types.
//! Matching follows DNS/Cloudflare conventions:
//! - `*.example.com` matches `api.example.com` ✓
//! - `*.example.com` does NOT match `sub.api.example.com` ✗
//! - `*.example.com` does NOT match `example.com` ✗

use crate::direct_dial::{DirectBackend, DirectDialRegistry, DirectDialUsed};
use crate::wildcard_matcher::WildcardMatcher;
use arc_swap::ArcSwap;
use parking_lot::RwLock;
use sea_orm::{DatabaseConnection, EntityTrait};
use sqlx::postgres::{PgListener, PgPool};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use temps_config::AppSettings;
use temps_core::gate::{AccessGate, GateKind, GatePolicy, TempsGate};
use temps_core::public_hostname_resolver::match_strategy;
use temps_core::{
    ExecutionEnvironment, PublicHostnameStrategy, RuntimeContext, ServiceEndpointScheme,
};
use temps_entities::custom_routes::RouteType;
use temps_entities::preset::ComposePublicPort;
use temps_entities::{deployments, environments, nodes, project_custom_domains, projects};
use tracing::{debug, error, info, warn};

mod load;
mod node_liveness;
mod pinned_upstream;
mod private_view;
mod redirects;
pub use pinned_upstream::{PinnedUpstream, UpstreamAddresses, REFRESH_INTERVAL};
use redirects::{redirect_target, same_host};

/// Look up the address a container's node publishes its ports on (see
/// `nodes::Model::data_address`: the mesh address for a node that joined with
/// a public one), caching results. Returns None for local containers
/// (node_id is None).
async fn resolve_node_private_address(
    node_id: Option<i32>,
    nodes_cache: &mut HashMap<i32, String>,
    db: &sea_orm::DatabaseConnection,
) -> Option<String> {
    let node_id = node_id?;
    if let Some(addr) = nodes_cache.get(&node_id) {
        return Some(addr.clone());
    }
    // Fetch node from DB and cache
    if let Ok(Some(node)) = nodes::Entity::find_by_id(node_id).one(db).await {
        let addr = node.data_address().to_string();
        nodes_cache.insert(node_id, addr.clone());
        Some(addr)
    } else {
        warn!(
            node_id,
            "Node not found for container routing; remote backend will be skipped"
        );
        None
    }
}

/// Build a `BackendEntry` for a container, including its network address and metadata.
fn build_backend_entry(
    container: &temps_entities::deployment_containers::Model,
    node_private_address: Option<&str>,
    runtime_context: &RuntimeContext,
    direct_dial: Option<&DirectDialRegistry>,
) -> Option<BackendEntry> {
    if container.node_id.is_some() && node_private_address.is_none() {
        return None;
    }
    // Host-routed and remote containers are reachable only through a live,
    // Docker-discovered published port. Falling back to container_port could
    // dial an unrelated process after the old binding was released.
    if (node_private_address.is_some()
        || runtime_context.execution_environment() == ExecutionEnvironment::Host)
        && container.host_port.is_none()
    {
        return None;
    }
    let container_port = container.container_port?;
    let address = build_container_backend_addr(
        &container.container_name,
        container_port,
        container.host_port,
        node_private_address,
        runtime_context,
    );
    Some(BackendEntry {
        direct: direct_dial_slot(
            container,
            node_private_address,
            container_port,
            &address,
            runtime_context,
            direct_dial,
        ),
        compose_service: container.service_name.clone().zip(container.container_port),
        node_id: container.node_id,
        state: Default::default(),
        tier: 0,
        capacity: None,
        check_health: false,
        address,
        container_id: Some(container.container_id.clone()),
        container_name: Some(container.container_name.clone()),
        pinned: None,
    })
}

/// The direct-dial slot for a container this host runs behind a published
/// port, which the proxy can also reach on the container's Docker network.
/// `None` for a container on another node (reached over the node's private
/// address) and in Docker mode, where `address` already names the container
/// on a shared network. `published` is the backend's published-port address,
/// which a request whose direct connect fails retries on.
fn direct_dial_slot(
    container: &temps_entities::deployment_containers::Model,
    node_private_address: Option<&str>,
    container_port: i32,
    published: &str,
    runtime_context: &RuntimeContext,
    direct_dial: Option<&DirectDialRegistry>,
) -> Option<DirectBackend> {
    let registry = direct_dial?;
    if container.node_id.is_some()
        || node_private_address.is_some()
        || runtime_context.execution_environment() != ExecutionEnvironment::Host
        || container.host_port.is_none()
        || container.container_id.is_empty()
    {
        return None;
    }
    let port = u16::try_from(container_port).ok().filter(|p| *p != 0)?;
    let published = published.parse().ok()?;
    Some(DirectBackend {
        slot: registry.slot(&container.container_id, port),
        published,
    })
}

/// Build the route backend for an explicitly published Compose mapping.
///
/// `ComposePublicPort::port` selects the stable container target. The public
/// configuration's `published` value is only a repository/UI hint: it is
/// user-controlled and must never select an arbitrary host or remote-node
/// socket. Routing uses the live Docker-discovered host mapping exclusively.
fn build_public_compose_backend_addr(
    container_name: &str,
    recorded_container_port: i32,
    recorded_host_port: Option<i32>,
    node_private_address: Option<&str>,
    public_port: &ComposePublicPort,
    runtime_context: &RuntimeContext,
) -> Option<String> {
    if recorded_container_port != i32::from(public_port.port) {
        return None;
    }
    if (node_private_address.is_some()
        || runtime_context.execution_environment() == ExecutionEnvironment::Host)
        && recorded_host_port.is_none()
    {
        return None;
    }
    Some(build_container_backend_addr(
        container_name,
        i32::from(public_port.port),
        recorded_host_port,
        node_private_address,
        runtime_context,
    ))
}

/// Build the route backend for a Traefik-label discovered container.
///
/// Returns `None` when this deployment mode cannot actually reach the
/// container, in which case the caller must skip the route rather than build an
/// address that points somewhere else.
///
/// Discovered containers are always local to this node (remote workers run
/// their own discovery against their own daemon), so there is never a node
/// private address to fall back to. What is left is exactly the distinction
/// [`build_public_compose_backend_addr`] already encodes:
///
/// * **Docker mode** — Temps runs on the Docker network and reaches the
///   container as `container_name:target_port` over the internal DNS. The
///   container port is genuinely reachable, published or not.
/// * **Baremetal mode** — Temps runs on the host and
///   [`build_container_backend_addr`] would resolve to
///   `127.0.0.1:<host_port>`. With no published host port it falls back to
///   `host_port.unwrap_or(container_port)`, i.e. `127.0.0.1:<container port>`,
///   which is a *different, unrelated service on the host* — very possibly a
///   database or the Docker API. Refuse to build an address at all.
fn build_discovered_backend_addr(
    container_name: &str,
    container_port: i32,
    host_port: Option<i32>,
    runtime_context: &RuntimeContext,
) -> Option<String> {
    if runtime_context.execution_environment() == ExecutionEnvironment::Host && host_port.is_none()
    {
        return None;
    }
    Some(build_container_backend_addr(
        container_name,
        container_port,
        host_port,
        None,
        runtime_context,
    ))
}

fn build_public_compose_backend_entry(
    container: &temps_entities::deployment_containers::Model,
    node_private_address: Option<&str>,
    public_port: &ComposePublicPort,
    runtime_context: &RuntimeContext,
    direct_dial: Option<&DirectDialRegistry>,
) -> Option<BackendEntry> {
    if container.node_id.is_some() && node_private_address.is_none() {
        return None;
    }
    // A service may expose several public ports; each routes through the
    // binding Docker published for that specific target.
    let target = i32::from(public_port.port);
    let (recorded_container_port, recorded_host_port) = if container.exposes_port(target) {
        (target, container.host_port_for(target))
    } else {
        (container.container_port?, container.host_port)
    };
    let address = build_public_compose_backend_addr(
        &container.container_name,
        recorded_container_port,
        recorded_host_port,
        node_private_address,
        public_port,
        runtime_context,
    )?;
    Some(BackendEntry {
        direct: direct_dial_slot(
            container,
            node_private_address,
            recorded_container_port,
            &address,
            runtime_context,
            direct_dial,
        ),
        compose_service: Some((public_port.service.clone(), target)),
        node_id: container.node_id,
        state: Default::default(),
        tier: 0,
        capacity: None,
        check_health: false,
        address,
        container_id: Some(container.container_id.clone()),
        container_name: Some(container.container_name.clone()),
        pinned: None,
    })
}

/// Select only the explicitly public Compose service for a generic project URL.
/// Non-Compose deployments continue to route across all replicas. A Compose
/// stack without a public-port selection stays private instead of accidentally
/// round-robining requests across databases, queues, and application services.
fn select_public_route_containers<'a>(
    containers: &'a [temps_entities::deployment_containers::Model],
    public_port: Option<&ComposePublicPort>,
) -> Option<Vec<&'a temps_entities::deployment_containers::Model>> {
    if !containers
        .iter()
        .any(|container| container.service_name.is_some())
    {
        return Some(containers.iter().collect());
    }

    let public_port = public_port?;
    let selected: Vec<_> = containers
        .iter()
        .filter(|container| {
            container.service_name.as_deref() == Some(public_port.service.as_str())
                && container.exposes_port(i32::from(public_port.port))
        })
        .collect();

    (!selected.is_empty()).then_some(selected)
}

/// Public per-service hostnames of a Compose project's environment, one per
/// configured public port, in `public_ports` order. Empty for non-Compose
/// projects. Sleeping on-demand environments register these alongside the
/// environment hostname so a request to any public service URL wakes them.
/// ADR 068 D3: a public Compose service beside each host a tunnel generated
/// for its environment, `<label>--<service>.<tunnel domain>` (the Flat form:
/// one level under the tunnel's zone).
fn tunnel_service_hostnames(hosts: Option<&Vec<String>>, route_label: &str) -> Vec<String> {
    hosts
        .into_iter()
        .flatten()
        .filter_map(|host| host.split_once('.'))
        .map(|(label, domain)| {
            PublicHostnameStrategy::Flat.service_hostname(domain, label, route_label)
        })
        .collect()
}

/// Every public Compose service beside each tunnel host of an environment
/// (ADR 068 D3): the same names the awake path routes, so a sleeping
/// environment still wakes on them and a control-plane tunnel keeps
/// publishing them (ADR-107 D4).
fn compose_tunnel_service_hostnames(
    preset_config: Option<&temps_entities::preset::PresetConfig>,
    tunnel_hosts: Option<&Vec<String>>,
) -> Vec<String> {
    let Some(temps_entities::preset::PresetConfig::DockerCompose(config)) = preset_config else {
        return Vec::new();
    };
    temps_entities::preset::compose_public_route_labels(&config.public_ports)
        .iter()
        .flat_map(|label| tunnel_service_hostnames(tunnel_hosts, label))
        .collect()
}

fn compose_public_service_hostnames(
    preset_config: Option<&temps_entities::preset::PresetConfig>,
    preview_domain: &str,
    strategy: PublicHostnameStrategy,
    environment_subdomain: &str,
) -> Vec<String> {
    let Some(temps_entities::preset::PresetConfig::DockerCompose(config)) = preset_config else {
        return Vec::new();
    };
    temps_entities::preset::compose_public_route_labels(&config.public_ports)
        .iter()
        .map(|label| strategy.service_hostname(preview_domain, environment_subdomain, label))
        .collect()
}

/// Build a backend address for a container based on deployment mode and node location
///
/// For local containers (node_private_address is None):
///   Docker mode: Returns container_name:container_port for container-to-container communication
///   Baremetal mode: Returns 127.0.0.1:host_port for host-based access
///
/// For remote containers (node_private_address is Some):
///   Always returns node_private_address:host_port (reachable via WireGuard or private network)
fn build_container_backend_addr(
    container_name: &str,
    container_port: i32,
    host_port: Option<i32>,
    node_private_address: Option<&str>,
    runtime_context: &RuntimeContext,
) -> String {
    if let Some(private_addr) = node_private_address {
        // Remote node: use the node's private/WireGuard IP with host_port.
        // `SocketAddr`'s own Display brackets IPv6 automatically
        // ("[fc00::1]:5432") -- a bare `format!("{ip}:{port}")` produces an
        // unparsable authority for any IPv6 private address, since nothing
        // marks where the address ends and the port begins.
        let port = host_port.unwrap_or(container_port);
        match private_addr.parse::<std::net::IpAddr>() {
            Ok(ip) => std::net::SocketAddr::new(ip, port as u16).to_string(),
            // nodes.private_address is validated as a bare IP at
            // registration; this only defends a pre-existing row from
            // before that validation existed.
            Err(_) => format!("{}:{}", private_addr, port),
        }
    } else {
        let endpoint = runtime_context.resolve_service_endpoint(
            container_name,
            ServiceEndpointScheme::Http,
            container_port as u16,
            host_port.unwrap_or(container_port) as u16,
        );
        endpoint.authority()
    }
}

/// Serializes tests that mutate the process-global `DEPLOYMENT_MODE` env var.
///
/// Lives at module scope (not inside `mod tests`) because `route_table_test.rs`
/// needs the same lock: its database-backed tests assert addresses that depend
/// on the deployment mode, and would race a unit test flipping it.
#[cfg(test)]
pub(crate) static DEPLOYMENT_MODE_ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Information about a sleeping on-demand environment, returned from route loading.
#[derive(Clone, Debug)]
pub struct SleepingEnvironmentEntry {
    pub domain: String,
    pub environment_id: i32,
    pub project_id: i32,
    pub deployment_id: i32,
    pub wake_timeout_seconds: i32,
}

/// On-demand config for an awake environment that should be tracked for idle timeout.
#[derive(Clone, Debug)]
pub struct OnDemandConfigEntry {
    pub environment_id: i32,
    pub idle_timeout_seconds: i32,
    pub wake_timeout_seconds: i32,
}

/// Why an application hostname currently has no live upstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnavailableReason {
    /// The current deployment has no running container the proxy can reach:
    /// every container exited, was stopped, or lost its published port.
    NoLiveBackend,
    /// The current deployment was paused by the user.
    Paused,
}

impl UnavailableReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoLiveBackend => "no_live_backend",
            Self::Paused => "paused",
        }
    }
}

/// An application hostname whose deployment exists but cannot serve traffic
/// right now (issue #1334).
///
/// These hosts are kept out of the routable maps, so nothing ever dials a
/// dead or reassigned port, but they are remembered so the proxy can answer
/// with a 503 instead of falling back to the console. Without this, a
/// stopped app's hostname served the console SPA with HTTP 200 and uptime
/// monitors reported the app as operational.
#[derive(Clone, Debug)]
pub struct UnavailableRoute {
    pub project: Arc<projects::Model>,
    pub environment: Arc<environments::Model>,
    pub deployment: Arc<deployments::Model>,
    pub reason: UnavailableReason,
}

/// Hostnames of a deployment that has no live upstream, keyed like the route
/// maps. Wildcard hosts are stored by their base domain so a lookup never
/// allocates.
#[derive(Clone, Debug, Default)]
struct UnavailableHosts {
    exact: HashMap<String, UnavailableRoute>,
    wildcard_bases: HashMap<String, UnavailableRoute>,
}

impl UnavailableHosts {
    /// Record `host` unless an earlier pass already did. Like the live route
    /// maps, the first section of `load_routes` to claim a host owns it.
    fn record(&mut self, host: &str, route: &UnavailableRoute) {
        let (map, key) = match host.strip_prefix("*.") {
            Some(base) if !base.is_empty() => (&mut self.wildcard_bases, base),
            Some(_) => return,
            None => (&mut self.exact, host),
        };
        if !map.contains_key(key) {
            map.insert(key.to_string(), route.clone());
        }
    }

    fn get(&self, host: &str) -> Option<&UnavailableRoute> {
        self.exact.get(host).or_else(|| {
            let (label, base) = host.split_once('.')?;
            if label.is_empty() {
                return None;
            }
            self.wildcard_bases.get(base)
        })
    }

    fn len(&self) -> usize {
        self.exact.len() + self.wildcard_bases.len()
    }
}

/// Describe a deployment whose hostnames are skipped for lack of a live
/// upstream. `None` when the project is unknown, since the proxy needs the
/// full context to attribute the failed request.
fn unavailable_route_for(
    project: Option<&Arc<projects::Model>>,
    environment: &Arc<environments::Model>,
    deployment: &Arc<deployments::Model>,
) -> Option<UnavailableRoute> {
    let reason = if deployment.state == "paused" {
        UnavailableReason::Paused
    } else {
        UnavailableReason::NoLiveBackend
    };
    Some(UnavailableRoute {
        project: Arc::clone(project?),
        environment: Arc::clone(environment),
        deployment: Arc::clone(deployment),
        reason,
    })
}

/// Whether a Compose project deliberately has no public URL: without a
/// public-port selection its generic hostnames stay private, so an empty
/// backend there is the configured state, not an outage.
fn compose_without_public_ports(project: Option<&projects::Model>) -> bool {
    matches!(
        project.and_then(|project| project.preset_config.as_ref()),
        Some(temps_entities::preset::PresetConfig::DockerCompose(config))
            if config.public_ports.is_empty()
    )
}

/// A single backend entry: network address plus container metadata for tracking.
#[derive(Clone, Debug)]
pub struct BackendEntry {
    /// Network address (e.g., "127.0.0.1:8080" or "container-name:3000")
    pub address: String,
    /// Docker container ID (short hash), if available
    pub container_id: Option<String>,
    /// Human-readable container name (e.g., "my-app-abc123")
    pub container_name: Option<String>,
    /// Set for a custom route upstream named by hostname: requests go to the
    /// checked addresses held here, never to `address`, which is kept for
    /// display. `None` for every platform backend.
    pub pinned: Option<Arc<PinnedUpstream>>,
    /// For a container on this host reached through a published port: its
    /// address on its Docker network, once verified. Requests dial it instead
    /// of `address` while it holds one (see [`crate::direct_dial`]).
    pub direct: Option<DirectBackend>,
    /// Compose service and container port, independent of the published dial port.
    pub compose_service: Option<(String, i32)>,
    pub node_id: Option<i32>,
    pub state: Arc<crate::replica_policy::ReplicaState>,
    pub tier: usize,
    pub capacity: Option<u32>,
    pub check_health: bool,
}

/// Result of selecting a backend via round-robin.
#[derive(Debug)]
pub struct BackendSelection {
    /// Network address to connect to
    pub address: String,
    /// Docker container ID that will handle the request
    pub container_id: Option<String>,
    /// Human-readable container name
    pub container_name: Option<String>,
    /// Why this backend must not be dialled right now (a pinned upstream with
    /// no allowed address). The caller fails the request instead of
    /// connecting to `address`.
    pub refused: Option<String>,
    pub in_flight: Option<crate::replica_policy::InFlightGuard>,
    /// Set when `address` is the container's Docker network address rather
    /// than its published port. A failed connect reports it, so the next
    /// request goes through the published port until the address is verified
    /// again.
    pub direct: Option<DirectDialUsed>,
}

/// Backend type for a route
#[derive(Clone, Debug)]
pub enum BackendType {
    /// Proxy to backend addresses (containers)
    Upstream {
        /// Backend entries for load balancing
        backends: Vec<BackendEntry>,
        /// Round-robin counter for load balancing
        round_robin_counter: Arc<AtomicUsize>,
    },
    /// Serve static files from a directory
    StaticDir {
        /// Path to the static files directory
        path: String,
    },
}

impl BackendType {
    /// Get the next backend using round-robin load balancing.
    /// Returns None for StaticDir backends.
    pub fn get_backend(&self) -> Option<BackendSelection> {
        self.get_backend_avoiding(&[])
    }

    /// Like [`Self::get_backend`], skipping `avoid` unless nothing else is left:
    /// a retry after a failed connect must not depend on the shared round-robin
    /// counter, which other requests are advancing, to reach a different replica.
    pub fn get_backend_avoiding(&self, avoid: &[String]) -> Option<BackendSelection> {
        match self {
            BackendType::Upstream {
                backends,
                round_robin_counter,
            } => {
                if backends.is_empty() {
                    return Some(BackendSelection {
                        in_flight: None,
                        refused: None,
                        direct: None,
                        address: "127.0.0.1:8080".to_string(),
                        container_id: None,
                        container_name: None,
                    });
                }

                let cursor = round_robin_counter.fetch_add(1, Ordering::Relaxed);
                let (index, guard) =
                    crate::replica_policy::reserve_avoiding(backends, cursor, avoid)?;
                let entry = &backends[index];

                let direct = entry
                    .direct
                    .as_ref()
                    .and_then(|backend| DirectDialUsed::pick(backend, avoid));
                let (address, refused) = match (&entry.pinned, &direct) {
                    (_, Some(direct)) => (direct.address().to_string(), None),
                    (None, None) => (entry.address.clone(), None),
                    (Some(pin), None) => match pin.pick_avoiding(avoid) {
                        Ok(address) => (address.to_string(), None),
                        Err(reason) => (entry.address.clone(), Some(reason)),
                    },
                };
                Some(BackendSelection {
                    in_flight: Some(guard),
                    address,
                    container_id: entry.container_id.clone(),
                    container_name: entry.container_name.clone(),
                    refused,
                    direct,
                })
            }
            BackendType::StaticDir { .. } => None,
        }
    }

    /// Get the next backend address string using round-robin.
    /// Convenience wrapper for callers that only need the address.
    pub fn get_backend_addr(&self) -> Option<String> {
        self.get_backend().map(|s| s.address)
    }

    /// Check if this is a static directory backend
    pub fn is_static(&self) -> bool {
        matches!(self, BackendType::StaticDir { .. })
    }

    /// Get the static directory path if this is a StaticDir backend
    pub fn static_dir(&self) -> Option<&str> {
        match self {
            BackendType::StaticDir { path } => Some(path),
            _ => None,
        }
    }
}

/// Route information for a single host with cached models
#[derive(Clone, Debug)]
pub struct RouteInfo {
    /// Backend type (upstream addresses or static directory)
    pub backend: BackendType,
    /// Optional redirect URL for project custom domains
    pub redirect_to: Option<String>,
    /// Stored status code of that redirect; [`RouteInfo::redirect_for`] fills
    /// in the default for a redirect saved without one.
    pub status_code: Option<i32>,
    /// Cached project model (None for custom_routes without project)
    pub project: Option<Arc<projects::Model>>,
    /// Cached environment model (None for custom_routes)
    pub environment: Option<Arc<environments::Model>>,
    /// Cached deployment model (None for custom_routes)
    pub deployment: Option<Arc<deployments::Model>>,
    /// Whether this hostname is eligible for on-demand TLS issuance (ADR-018 §2,
    /// third gate check). `true` for STABLE, low-cardinality hostnames — the
    /// per-environment alias and console host — whose cert lives for the life of
    /// the environment. `false` for EPHEMERAL, high-cardinality per-deployment
    /// hostnames (the deployment-slug fallback) and for operator-configured
    /// custom domains / internal-only names, which must NOT trigger on-demand
    /// issuance (issuing a cert for `myapp-prod-42` is wasted against the shared
    /// sslip.io community bucket and trips the LE per-hostname limits on a
    /// redeploy loop). The proxy's on-demand cert gate reads this O(1) so the
    /// TLS callback never needs a DB lookup to exclude ephemeral hostnames.
    pub cert_eligible: bool,
}

impl RouteInfo {
    /// Whether the route's project answers Temps' own public paths
    /// (`/api/_temps*`, `/api/otel*`) itself, so the proxy must hand them to
    /// it rather than to this instance's console. `false` for routes without
    /// a project (custom routes).
    pub fn serves_own_temps_api(&self) -> bool {
        self.project
            .as_ref()
            .is_some_and(|project| project.serves_own_temps_api)
    }

    /// Where a request for `host` on this route is redirected, and with which
    /// status. A redirect saved without a status answers 301.
    ///
    /// `None` when the redirect leads back to `host` itself, which is how
    /// `*.example.com` → `https://www.example.com` looks from
    /// `www.example.com`: that name serves the environment instead of
    /// redirecting to itself forever.
    pub fn redirect_for(&self, host: &str) -> Option<(&str, u16)> {
        let target = self.redirect_to.as_deref()?;
        let host = host.trim_end_matches('.');
        if redirect_target(target)
            .is_some_and(|url| url.host_str().is_some_and(|name| same_host(name, host)))
        {
            return None;
        }
        Some((
            target,
            project_custom_domains::effective_redirect_status_code(self.status_code),
        ))
    }

    /// Select the next backend (address + container metadata) using round-robin.
    /// Returns a fallback selection if this is a static directory backend.
    pub fn select_backend(&self) -> BackendSelection {
        self.select_backend_avoiding(&[])
    }

    /// Like [`Self::select_backend`], skipping backends this request already
    /// failed to connect to, unless nothing else is left.
    pub fn select_backend_avoiding(&self, avoid: &[String]) -> BackendSelection {
        self.backend
            .get_backend_avoiding(avoid)
            .unwrap_or_else(|| BackendSelection {
                in_flight: None,
                refused: None,
                direct: None,
                address: "127.0.0.1:8080".to_string(),
                container_id: None,
                container_name: None,
            })
    }

    /// Get the next backend address using round-robin load balancing.
    /// Convenience wrapper — use `select_backend()` when you also need container info.
    pub fn get_backend_addr(&self) -> String {
        self.select_backend().address
    }

    /// Check if this route serves static files
    pub fn is_static(&self) -> bool {
        self.backend.is_static()
    }

    /// Get the static directory path if this is a static deployment
    pub fn static_dir(&self) -> Option<&str> {
        self.backend.static_dir()
    }
}

/// A path route (ADR 050) resolved for one source environment: requests to
/// that environment's hostnames under `prefix` are served by `target`.
#[derive(Clone, Debug)]
pub struct PathRoute {
    /// Normalized prefix: leading slash, no trailing slash, e.g. `/api`.
    pub prefix: String,
    /// Forward `/api/users` as `/users`.
    pub strip_prefix: bool,
    /// Name of the target service, for the error shown when it cannot serve.
    pub target_service: String,
    /// The target environment's route at its current deployment. `None` when
    /// the target has no matching environment or nothing deployed there: the
    /// proxy answers with an error rather than letting the source service (or
    /// another environment) answer in its place.
    pub target: Option<RouteInfo>,
    /// When the target environment is sleeping (scale-to-zero), this holds
    /// its ID so the proxy can wake it on demand before resolving the route.
    /// Mutually exclusive with `target`: if the environment is awake and has
    /// a deployment, `target` is `Some` and this is `None`.
    pub sleeping_environment_id: Option<i32>,
}

impl PathRoute {
    /// Path and query the target receives for `path_and_query`.
    pub fn upstream_path(&self, path_and_query: &str) -> String {
        temps_entities::project_group_routes::rewrite_path(
            path_and_query,
            &self.prefix,
            self.strip_prefix,
        )
    }
}

/// In-memory routing table with O(1) lookup
///
/// Routes are organized into four categories:
/// - `http_routes`: Exact hostname matches for HTTP Host header routing
/// - `tls_routes`: Exact hostname matches for TLS SNI routing
/// - `http_wildcards`: Wildcard patterns for HTTP Host header routing
/// - `tls_wildcards`: Wildcard patterns for TLS SNI routing
///
/// Callback invoked after each route table reload with sleeping environments and on-demand configs.
pub type OnSleepingCallback =
    Arc<dyn Fn(Vec<SleepingEnvironmentEntry>, Vec<OnDemandConfigEntry>) + Send + Sync>;

/// Async callback fired after every successful `load_routes()`. Used by
/// the deployment-DNS publisher to reconcile internal `*.temps.local`
/// records in lockstep with the L7 route table — same trigger, single
/// source of truth for "what is the current deployment of each env".
///
/// Returns a boxed future so the implementation can await DB work
/// (`temps-routes` doesn't depend on `temps-dns`; the binary wires the
/// concrete publisher in here).
pub type OnReloadCallback =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

/// Async callback fired after every successful `load_routes()` with the list of
/// hostnames that have `cert_eligible = true` in the new route table.
///
/// Used by the on-demand TLS manager (ADR-018) to eagerly pre-provision
/// certificates the moment a deployment goes live, so the cert is ready before
/// the user's first HTTPS request rather than provisioning on the first handshake
/// (which produces a visible `ERR_TLS_HANDSHAKE` for the first visitor).
///
/// The callback receives only cert-eligible hostnames (stable per-environment
/// aliases, not ephemeral per-deployment slugs). The on-demand manager's own gate
/// checks (dedup, backoff, rate-limit, zone) still apply inside the callback, so
/// calling it on every reload is idempotent.
pub type OnCertEligibleCallback = Arc<
    dyn Fn(Vec<String>) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// A custom hostname attached to a public status page (#1412).
///
/// Every attached hostname is reserved for the status page, whatever its
/// state: no project route, sleeping wildcard or console fall-through may
/// ever answer it. `slug` is `Some` only while the page is published and the
/// hostname's ownership has been proven (its `domains` row holds a valid
/// certificate); otherwise the proxy answers 404 and no certificate is
/// served for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusPageHostRoute {
    pub slug: Option<Arc<str>>,
}

/// Whether `host` (normalized) is a hostname a tunnel can publish: a real
/// name with a dot, not a wildcard and not an internal `.temps.local` one.
fn is_public_hostname(host: &str) -> bool {
    host.contains('.') && !host.starts_with("*.") && !host.ends_with(".temps.local")
}

/// The public hostnames of `sleeping` environments (see
/// `RouteTableSnapshot::sleeping_public_hosts`): normalized, deduplicated,
/// and without bare subdomains, wildcards, internal or private addresses.
fn sleeping_public_hosts(
    sleeping: &[SleepingEnvironmentEntry],
    private_hosts: &HashSet<String>,
) -> Arc<[String]> {
    let mut hosts: Vec<String> = sleeping
        .iter()
        .map(|entry| normalize_route_hostname(&entry.domain).into_owned())
        .filter(|host| is_public_hostname(host) && !private_hosts.contains(host))
        .collect();
    hosts.sort_unstable();
    hosts.dedup();
    hosts.into()
}

/// Lowercase `host`, dropping a `:port` suffix and a trailing dot, the same
/// way the status-page hostname column is stored. Borrows when already
/// normalized, which is the common case for proxy lookups.
pub fn normalize_route_hostname(host: &str) -> std::borrow::Cow<'_, str> {
    let host = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    let host = host.trim_end_matches('.');
    if host.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Owned(host.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(host)
    }
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct StatusPageHostRow {
    hostname: String,
    slug: Option<String>,
    attached: bool,
    serving: bool,
}

/// Status-page hostname bindings, split into hostnames attached to a page and
/// tombstones (removed hostnames, or ones whose page was deleted).
#[derive(Debug, Default)]
struct StatusPageHostBindings {
    attached: HashMap<String, StatusPageHostRoute>,
    tombstones: HashSet<String>,
}

/// Load every status-page hostname binding (#1412).
async fn load_status_page_hosts(
    db: &DatabaseConnection,
) -> Result<StatusPageHostBindings, sea_orm::DbErr> {
    use sea_orm::{FromQueryResult, Statement};
    let rows = StatusPageHostRow::find_by_statement(Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        r#"
        SELECT spd.hostname,
               sp.slug,
               (sp.id IS NOT NULL) AS attached,
               -- Ownership is proven once the binding's own `domains` row
               -- holds a certificate: the row is created empty for the
               -- binding and only ACME issuance fills it. Its `status` is not
               -- consulted, because a renewal order moves it to
               -- `challenge_requested` while the current certificate is
               -- still valid and must keep being served.
               COALESCE(
                   sp.is_published
                   AND d.certificate IS NOT NULL
                   AND d.private_key IS NOT NULL
                   AND (d.expiration_time IS NULL OR d.expiration_time > now())
                   AND d.superseded_at IS NULL
                   AND lower(d.domain) = spd.hostname,
                   FALSE
               ) AS serving
        FROM status_page_domains spd
        LEFT JOIN status_pages sp ON sp.id = spd.status_page_id
        LEFT JOIN domains d ON d.id = spd.domain_id
        "#,
    ))
    .all(db)
    .await?;
    let mut bindings = StatusPageHostBindings::default();
    for row in rows {
        let host = normalize_route_hostname(&row.hostname).into_owned();
        if host.is_empty() {
            continue;
        }
        if !row.attached {
            bindings.tombstones.insert(host);
            continue;
        }
        let slug = row
            .serving
            .then_some(row.slug)
            .flatten()
            .map(Arc::<str>::from);
        bindings.attached.insert(host, StatusPageHostRoute { slug });
    }
    Ok(bindings)
}

/// What bounds an address whose audience is `private` (ADR 064 D5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivateAddress {
    /// [`temps_core::worker_ingress::private_address_id`]: what the worker's
    /// inside check is given instead of a hostname.
    pub address_id: String,
    /// The network a visitor must come from; `None` admits nobody.
    pub range: Option<String>,
    /// The worker whose private listener serves it; `None` means nobody.
    pub node_id: Option<i32>,
    /// The listener address DNS was pointed at.
    pub listener: Option<String>,
    /// How it is served (ADR 065 D1): `listener`, `tailscale_serve` or
    /// `tailscale_service`. `None` admits nobody: a private row without it
    /// is one this version cannot place.
    pub via: Option<String>,
    /// For `tailnet_users` (ADR 065 D6): who it admits. `None` is the
    /// range-only `private`, which never reads identity; `Some` of an empty
    /// list admits nobody.
    pub principals: Option<Vec<temps_core::tailnet::TailnetPrincipal>>,
}

impl PrivateAddress {
    /// Served by the worker's phase 2 private listener (ADR 064 D5).
    pub fn on_listener(&self) -> bool {
        self.via.as_deref() == Some(temps_entities::audience::via::LISTENER)
    }

    /// Served through tailscaled's Serve on the worker (ADR 065 D3).
    pub fn on_tailscale(&self) -> bool {
        matches!(
            self.via.as_deref(),
            Some(
                temps_entities::audience::via::TAILSCALE_SERVE
                    | temps_entities::audience::via::TAILSCALE_SERVICE
            )
        )
    }
}

/// How a non-public address is bounded. Only `private` and `tailnet_users`
/// are served, by the way in its `private_via` names; `tailnet_users`
/// starts with nobody listed, and the loader fills in its list. Any other
/// audience (`signed_in`
/// before phase 4, or a value a newer version wrote) admits nobody: it is
/// never served to the whole private range, so a rolled-back control plane
/// cannot widen it (ADR 065 D6). So does a `private` row with no way in, or
/// one this version does not know.
fn private_address(
    audience: &str,
    address_id: String,
    range: Option<String>,
    node_id: Option<i32>,
    listener: Option<String>,
    via: Option<&str>,
) -> PrivateAddress {
    let via = via.filter(|via| temps_entities::audience::via::ALL.contains(via));
    let tailnet_users = audience == temps_entities::audience::TAILNET_USERS;
    match (
        audience == temps_entities::audience::PRIVATE || tailnet_users,
        via,
    ) {
        (true, Some(via)) => PrivateAddress {
            address_id,
            range,
            node_id,
            listener,
            via: Some(via.to_string()),
            principals: tailnet_users.then(Vec::new),
        },
        _ => PrivateAddress {
            address_id,
            range: None,
            node_id: None,
            listener: None,
            via: None,
            principals: None,
        },
    }
}

/// What the route table reads from a signed-in address's row (ADR 065 D7).
#[derive(Clone, Debug, PartialEq, Eq)]
struct GatedMeta {
    address_id: String,
    gate: GateKind,
    not_before: i64,
    /// For Cloudflare Access (D9): the Access token whose team signs the
    /// JWTs, and the app's AUD.
    access: Option<(i32, String)>,
}

impl GatedMeta {
    fn from_row(
        address_id: String,
        gate: Option<&str>,
        not_before: Option<chrono::DateTime<chrono::Utc>>,
        access_provider_id: Option<i32>,
        access_aud: Option<&str>,
    ) -> GatedMeta {
        let gate = gate.map_or(GateKind::Unsupported, GateKind::parse);
        GatedMeta {
            address_id,
            // A signed-in row with no gate is not something Temps writes;
            // it reads as unsupported and serves nobody.
            gate,
            not_before: not_before.map_or(0, |t| t.timestamp()),
            access: match (gate, access_provider_id, access_aud) {
                (GateKind::CloudflareAccess, Some(provider), Some(aud)) if !aud.is_empty() => {
                    Some((provider, aud.to_string()))
                }
                _ => None,
            },
        }
    }
}

/// How a host is keyed in the gate map: lower-case, no trailing dot.
fn gate_host_key(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// `scheme://authority` of the console's external URL, or `None` when it
/// is not an http(s) URL or bare host. The gate's authorize URL hangs off it.
fn console_origin(external_url: &str) -> Option<String> {
    let trimmed = external_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("https".to_string(), trimmed),
    };
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') || authority.contains(char::is_whitespace) {
        return None;
    }
    Some(format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

/// The gate policy of every signed-in address (ADR 065 D8). Without a gate
/// key or a console URL the Temps gate cannot run, and the policy carries
/// no `temps` part: every listener then answers `503`, never the app. An
/// Access address whose token or AUD is missing carries no `access` part,
/// with the same effect (D9).
fn build_gate_policies(
    gated_meta: HashMap<String, GatedMeta>,
    public_key: Option<&str>,
    authorize_url: Option<&str>,
    mut revoked: HashMap<String, Vec<String>>,
    access_teams: &HashMap<i32, crate::access_keys::AccessTeam>,
) -> HashMap<String, Arc<GatePolicy>> {
    gated_meta
        .into_iter()
        .map(|(host, meta)| {
            let temps = match (meta.gate, public_key, authorize_url) {
                (GateKind::Temps, Some(public_key), Some(authorize_url)) => Some(TempsGate {
                    public_key: public_key.to_string(),
                    authorize_url: authorize_url.to_string(),
                    not_before: meta.not_before,
                    revoked: revoked.remove(&meta.address_id).unwrap_or_default(),
                }),
                _ => None,
            };
            let access = meta.access.as_ref().and_then(|(provider, aud)| {
                access_teams.get(provider).map(|team| AccessGate {
                    issuer: team.issuer.clone(),
                    audience: aud.clone(),
                    keys: team.keys.clone(),
                })
            });
            let policy = GatePolicy {
                address_id: meta.address_id,
                gate: meta.gate,
                temps,
                access,
            };
            (host, Arc::new(policy))
        })
        .collect()
}

/// A private address with the route it would take. Never part of the maps
/// this proxy serves from, and never exported as a public worker route.
#[derive(Clone, Debug)]
pub struct PrivateRoute {
    pub route: RouteInfo,
    pub address: PrivateAddress,
}

#[derive(Clone, Debug, Default)]
struct LegacyRouteTable {
    exact: HashMap<String, RouteInfo>,
    wildcards: WildcardMatcher,
    reserved_console_host: Option<String>,
    /// Hostname of an explicit `public_ingress_url` that is not the console
    /// hostname (ADR-051). Reserved exactly like the console hostname, and
    /// additionally pinned by the proxy to the public-only console surface.
    reserved_ingress_host: Option<String>,
    /// Custom hostnames of status pages (#1412), reserved like the console
    /// and ingress hosts. Never part of `exact`, so they are not exported to
    /// worker nodes, not cert-eligible for on-demand TLS, and never resolve
    /// to a project.
    status_page_hosts: HashMap<String, StatusPageHostRoute>,
    /// Addresses whose audience is `private` (ADR 064 D5), lower-cased.
    /// Only a worker's private listener serves them: this proxy and every
    /// public worker route treat them as unknown.
    private_hosts: HashSet<String>,
}

#[derive(Clone, Debug, Default)]
struct RouteTableSnapshot {
    /// Probe membership is committed atomically with the routes it checks.
    active_probes: Arc<Vec<crate::replica_policy::Probe>>,
    /// Platform hostnames that may have no route at all right now (an
    /// undeployed environment's stored address, a sleeping environment's
    /// hostname), lower-cased. Only consulted to keep a TLS wildcard off them.
    owned_hosts: HashSet<String>,
    http_routes: HashMap<String, RouteInfo>,
    tls_routes: HashMap<String, RouteInfo>,
    http_wildcards: WildcardMatcher,
    tls_wildcards: WildcardMatcher,
    legacy: LegacyRouteTable,
    ownership: RouteOwnershipSnapshot,
    /// Path routes by source environment id, longest prefix first.
    path_routes: HashMap<i32, Arc<[PathRoute]>>,
    /// Application hosts with no live upstream. Deliberately not part of
    /// `ownership`, so on-demand wake gating is unchanged.
    unavailable: UnavailableHosts,
    /// Compiled ingress endpoints of every non-legacy environment (ADR-055
    /// §11). Shared by reference: a request takes one refcount, never a copy.
    ingress: Arc<crate::ingress::IngressSnapshot>,
    /// Private addresses and their routes (ADR 064 D5), by host.
    private: HashMap<String, PrivateRoute>,
    /// The gate of each signed-in address (ADR 065 D7), by lower-cased host.
    /// Empty on an install with no signed-in address.
    gated: HashMap<String, Arc<GatePolicy>>,
    /// Public hostnames of sleeping on-demand environments (ADR-107 D4).
    /// They have no route (the proxy wakes them on a visit), so a tunnel on
    /// the control plane keeps publishing them. Part of the snapshot so a
    /// reader sees an app either routed or sleeping, never neither, while it
    /// wakes or falls asleep.
    sleeping_public_hosts: Arc<[String]>,
}

impl RouteTableSnapshot {
    /// Whether any routable map resolves `host`, in the same order as
    /// `resolve_route_for_sni`, without cloning a `RouteInfo`.
    /// Whether some exact (non-wildcard) route serves `host`, live or not.
    fn has_exact_route(&self, host: &str) -> bool {
        self.http_routes.contains_key(host)
            || self.legacy.exact.contains_key(host)
            || self.unavailable.exact.contains_key(host)
            || self.owned_hosts.contains(host)
    }

    fn has_live_route(&self, host: &str) -> bool {
        self.tls_routes.contains_key(host)
            // A TLS wildcard only serves a name no exact route claims; see
            // `get_route_by_sni`.
            || (self.tls_wildcards.match_domain(host).is_some() && !self.has_exact_route(host))
            || self.http_routes.contains_key(host)
            || self.legacy.exact.contains_key(host)
            || self.http_wildcards.match_domain(host).is_some()
            || self.legacy.wildcards.match_domain(host).is_some()
    }
}

impl LegacyRouteTable {
    /// Whether `host` belongs to the platform itself (console or public
    /// ingress) and must therefore never resolve to a project route.
    fn is_reserved(&self, host: &str) -> bool {
        self.reserved_console_host.as_deref() == Some(host)
            || self.reserved_ingress_host.as_deref() == Some(host)
            || self.status_page_hosts.contains_key(host)
            || (!self.private_hosts.is_empty()
                && self.private_hosts.contains(host.trim_end_matches('.')))
    }

    fn get(&self, host: &str) -> Option<&RouteInfo> {
        if self.is_reserved(host) {
            return None;
        }
        self.exact
            .get(host)
            .or_else(|| self.wildcards.match_domain(host))
    }
}

/// Find the gate for `host` the way the route itself is found: an exact
/// gated address, else none when another exact route takes the host (an
/// ungated `api.example.com` beats a gated `*.example.com`, as it does for
/// routing), else a gated wildcard covering it.
fn gate_lookup(
    gated: &HashMap<String, Arc<GatePolicy>>,
    host: &str,
    has_exact_route: impl Fn(&str) -> bool,
) -> Option<Arc<GatePolicy>> {
    if gated.is_empty() {
        return None;
    }
    let host = gate_host_key(host);
    if let Some(policy) = gated.get(&host) {
        return Some(Arc::clone(policy));
    }
    if has_exact_route(&host) {
        return None;
    }
    let (_, parent) = host.split_once('.')?;
    gated.get(&format!("*.{parent}")).map(Arc::clone)
}

/// Take private addresses (ADR 064 D5) out of the maps the control-plane
/// proxy serves from and out of the wake path: the routes they would take,
/// by host, and every private host, lower-cased, for lookups to refuse.
fn withdraw_private_addresses(
    private_meta: HashMap<String, PrivateAddress>,
    routes: &mut HashMap<String, RouteInfo>,
    http_routes: &mut HashMap<String, RouteInfo>,
    tls_routes: &mut HashMap<String, RouteInfo>,
    unavailable: &mut HashMap<String, UnavailableRoute>,
    sleeping: &mut Vec<SleepingEnvironmentEntry>,
) -> (HashMap<String, PrivateRoute>, HashSet<String>) {
    let mut private_routes = HashMap::new();
    let mut private_hosts = HashSet::new();
    for (host, address) in private_meta {
        http_routes.remove(&host);
        tls_routes.remove(&host);
        unavailable.remove(&host);
        private_hosts.insert(host.trim_end_matches('.').to_ascii_lowercase());
        if let Some(route) = routes.remove(&host) {
            private_routes.insert(host, PrivateRoute { route, address });
        }
    }
    if !private_hosts.is_empty() {
        sleeping.retain(|entry| {
            !private_hosts.contains(&entry.domain.trim_end_matches('.').to_ascii_lowercase())
        });
    }
    (private_routes, private_hosts)
}

/// The Shield mode `route`'s environment runs in (ADR 066, D1): its own,
/// else its project's, with a true `attack_mode` still meaning `attack`.
/// `log` (the default) for a route without both.
pub fn route_shield_mode(route: &RouteInfo) -> temps_shield::ShieldMode {
    match (route.project.as_ref(), route.environment.as_ref()) {
        (Some(project), Some(environment)) => temps_shield::ShieldMode::effective(
            environment.shield_mode.as_deref(),
            &project.shield_mode,
            environment.attack_mode,
            project.attack_mode,
        ),
        _ => temps_shield::ShieldMode::default(),
    }
}

/// Which Shield modes keep a route off a worker (ADR 066, D10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShieldPinning {
    /// The worker runs Shield itself (`shield-v1`): no mode keeps a route
    /// on the control plane.
    None,
    /// The worker does not run Shield: an environment that acts on verdicts
    /// (`selective`, `attack`) stays on the control plane, which enforces
    /// them. `log` and `off` act on nothing, so a worker may serve them.
    Enforcing,
    /// Private listeners, which do not run Shield: only `attack` mode is
    /// held back, as before Shield modes existed.
    Attack,
}

impl ShieldPinning {
    fn allows(self, mode: temps_shield::ShieldMode) -> bool {
        match self {
            Self::None => true,
            Self::Enforcing => !mode.enforces(),
            Self::Attack => mode != temps_shield::ShieldMode::Attack,
        }
    }
}

/// Whether a worker can serve `route` without bypassing what only the
/// control-plane proxy enforces: an upstream backend, no redirect, no path
/// routes (ADR 050), not asleep, a Shield mode `shield` allows, no security
/// settings.
fn worker_servable(
    snapshot: &RouteTableSnapshot,
    route: &RouteInfo,
    shield: ShieldPinning,
) -> bool {
    route.redirect_to.is_none()
        && matches!(&route.backend, BackendType::Upstream { backends, .. }
            if backends.iter().all(|b| b.tier == 0 && b.capacity.is_none() && !b.check_health))
        && !route.environment.as_ref().is_some_and(|environment| {
            snapshot
                .path_routes
                .get(&environment.id)
                .is_some_and(|rules| !rules.is_empty())
        })
        && route.environment.as_ref().is_some_and(|environment| {
            !environment.sleeping
                && environment
                    .deployment_config
                    .as_ref()
                    .and_then(|config| config.security.as_ref())
                    .is_none()
        })
        && route.project.as_ref().is_some_and(|project| {
            project
                .deployment_config
                .as_ref()
                .and_then(|config| config.security.as_ref())
                .is_none()
        })
        && shield.allows(route_shield_mode(route))
}

/// Minimal, immutable hostname ownership index for wake-on-request gating.
/// It deliberately stores no `RouteInfo`, so hot-path existence checks neither
/// take route-table locks nor clone backend/project models.
#[derive(Clone, Debug, Default)]
struct RouteOwnershipSnapshot {
    exact: HashSet<String>,
    wildcard_bases: HashSet<String>,
    reserved_hosts: HashSet<String>,
}

impl RouteOwnershipSnapshot {
    fn owns(&self, host: &str) -> bool {
        if self.reserved_hosts.contains(host) || self.exact.contains(host) {
            return true;
        }
        let Some((label, base)) = host.split_once('.') else {
            return false;
        };
        !label.is_empty() && !base.is_empty() && self.wildcard_bases.contains(base)
    }

    /// Whether an exact route or a reserved name owns `host`, not a wildcard.
    fn owns_exactly(&self, host: &str) -> bool {
        self.reserved_hosts.contains(host) || self.exact.contains(host)
    }

    fn include(&mut self, other: &Self) {
        self.exact.extend(other.exact.iter().cloned());
        self.wildcard_bases
            .extend(other.wildcard_bases.iter().cloned());
        self.reserved_hosts
            .extend(other.reserved_hosts.iter().cloned());
    }
}

fn build_route_ownership_snapshot<'a>(
    legacy_hosts: impl IntoIterator<Item = &'a String>,
    http_hosts: impl IntoIterator<Item = &'a String>,
    tls_hosts: impl IntoIterator<Item = &'a String>,
    reserved_hosts: impl IntoIterator<Item = String>,
) -> RouteOwnershipSnapshot {
    let mut snapshot = RouteOwnershipSnapshot::default();
    snapshot.reserved_hosts.extend(reserved_hosts);
    for host in legacy_hosts.into_iter().chain(http_hosts).chain(tls_hosts) {
        if let Some(base) = host.strip_prefix("*.") {
            if !base.is_empty() {
                snapshot.wildcard_bases.insert(base.to_string());
            }
        } else {
            snapshot.exact.insert(host.clone());
        }
    }
    snapshot
}

/// Why `CachedPeerTable::load_routes` did not complete.
#[derive(Debug, thiserror::Error)]
pub enum RouteLoadError {
    /// Reading the routes failed; the previous route table stays in place.
    #[error("Failed to load routes from the database: {0}")]
    Database(#[from] sea_orm::DbErr),

    /// The routes were read and are live in this process, but their
    /// generation could not be claimed, so worker nodes have not been given
    /// them yet. A background retry publishes the generation; callers must
    /// not report this reload as complete.
    #[error(
        "Route table reloaded and live in this process ({route_count} routes), but not yet \
         published to worker nodes: {source}"
    )]
    GenerationUnpublished {
        route_count: usize,
        #[source]
        source: RouteGenerationError,
    },
}

/// Whether a process numbers route generations from the durable
/// `route_generation` row or only for itself.
///
/// The row is what `mark_deployment_complete` waits for every worker to ACK,
/// and workers ACK the generation the route-sync snapshot endpoint gave them.
/// So the row must have exactly one writer: the process serving that endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RouteGenerationRole {
    /// Serves `/internal/nodes/{id}/routes/snapshot` (`temps serve`): every
    /// reload claims its generation from `route_generation`.
    #[default]
    Authoritative,
    /// Loads routes without answering workers (split-mode `temps proxy`):
    /// generations are local to the process and the row is never written.
    Local,
}

/// Why a reload could not claim its generation from `route_generation`.
#[derive(Debug, thiserror::Error)]
pub enum RouteGenerationError {
    #[error(
        "Failed to claim the next route generation after in-memory generation {previous} \
         from route_generation (id = 1): {source}"
    )]
    Claim {
        previous: u64,
        #[source]
        source: sea_orm::DbErr,
    },

    #[error(
        "route_generation singleton row (id = 1) is missing, so the route generation after \
         {previous} cannot be persisted and the worker completion gate cannot advance"
    )]
    MissingRow { previous: u64 },

    #[error("route_generation (id = 1) returned negative generation {value}")]
    Negative { value: i64 },

    #[error(
        "Claiming the route generation after in-memory generation {previous} from \
         route_generation (id = 1) did not finish within {timeout_ms} ms"
    )]
    Timeout { previous: u64, timeout_ms: u128 },
}

/// How long a reload may wait to claim its generation. Every reload waits
/// for the claim before waking route waiters (readiness checks, worker
/// long-polls), so a stalled database must not hold them asleep for longer
/// than this; a claim that gives up is retried in the background.
pub(crate) const ROUTE_GENERATION_CLAIM_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(2);

/// Extra time the client allows past the server-side statement timeout, for
/// a connection that stalls outside a statement (acquire, `BEGIN`, `COMMIT`).
const ROUTE_GENERATION_CLAIM_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// First delay before retrying a failed claim, doubled per attempt.
const ROUTE_GENERATION_RETRY_INITIAL_DELAY: std::time::Duration =
    std::time::Duration::from_millis(250);

/// Longest delay between claim retries while the database stays unavailable.
const ROUTE_GENERATION_RETRY_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(10);

/// Atomically claim the generation after `previous` from the durable counter,
/// bounded by [`ROUTE_GENERATION_CLAIM_TIMEOUT`].
pub(crate) async fn claim_route_generation(
    db: &DatabaseConnection,
    previous: u64,
) -> Result<u64, RouteGenerationError> {
    claim_route_generation_within(db, previous, ROUTE_GENERATION_CLAIM_TIMEOUT).await
}

/// Atomically claim the generation after `previous`, giving up after
/// `timeout` (plus a short grace for a connection that stalls outside a
/// statement).
///
/// `GREATEST(current, previous, <highest stored node ACK>) + 1` in a single
/// `UPDATE ... RETURNING`: the row lock serializes concurrent claims, so each
/// caller gets a distinct value, and the result is above the stored value,
/// the in-memory value, and every generation a node has acknowledged (one
/// aggregate over one row per node).
///
/// `Ok` only once the claim has committed. The statement runs under
/// `SET LOCAL statement_timeout`; any failure or timeout, including a
/// `COMMIT` whose outcome is unknown, is an error, and the caller publishes
/// nothing. A commit that did land despite a lost reply is harmless: the
/// retried claim starts above it, so the value is skipped, never reissued.
pub(crate) async fn claim_route_generation_within(
    db: &DatabaseConnection,
    previous: u64,
    timeout: std::time::Duration,
) -> Result<u64, RouteGenerationError> {
    let timeout_ms = timeout.as_millis();
    match tokio::time::timeout(
        timeout + ROUTE_GENERATION_CLAIM_GRACE,
        claim_and_commit(db, previous, timeout_ms),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(RouteGenerationError::Timeout {
            previous,
            timeout_ms,
        }),
    }
}

/// The body of [`claim_route_generation_within`], without its bound.
async fn claim_and_commit(
    db: &DatabaseConnection,
    previous: u64,
    timeout_ms: u128,
) -> Result<u64, RouteGenerationError> {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let claim_error = |source| RouteGenerationError::Claim { previous, source };
    // Leave room for the `+ 1` below; 9.2e18 reloads is unreachable anyway.
    let previous_i64 = i64::try_from(previous)
        .unwrap_or(i64::MAX - 1)
        .min(i64::MAX - 1);
    let txn = db.begin().await.map_err(claim_error)?;
    // An integer literal, not user input; `SET` cannot take a bind parameter.
    txn.execute(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        format!("SET LOCAL statement_timeout = {}", timeout_ms.max(1)),
    ))
    .await
    .map_err(claim_error)?;
    let row = txn
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "UPDATE route_generation SET current = GREATEST(current, $1, \
             (SELECT COALESCE(MAX(applied_generation), 0) FROM node_route_state)) + 1, \
             updated_at = now() WHERE id = 1 RETURNING current",
            [previous_i64.into()],
        ))
        .await
        .map_err(claim_error)?
        .ok_or(RouteGenerationError::MissingRow { previous })?;
    let value = row.try_get::<i64>("", "current").map_err(claim_error)?;
    let claimed = u64::try_from(value).map_err(|_| RouteGenerationError::Negative { value })?;
    txn.commit().await.map_err(claim_error)?;
    Ok(claimed)
}

/// Raise `counter` to a committed claim and return the generation now
/// published.
///
/// Only ever stores `claimed` itself, never a value derived from it, so every
/// published generation is one the database committed. A claim is always
/// above the in-memory value it was made from; it can only be at or below the
/// counter when a concurrent claim (the background retry racing a reload)
/// committed and was adopted first, and that later number already covers the
/// routes this claim was for, so the counter is left as it is.
pub(crate) fn adopt_claimed_generation(
    counter: &std::sync::atomic::AtomicU64,
    claimed: u64,
) -> u64 {
    let previous = counter.fetch_max(claimed, std::sync::atomic::Ordering::AcqRel);
    previous.max(claimed)
}

pub struct CachedPeerTable {
    /// All route indexes and wake-gate ownership published as one immutable,
    /// lock-free snapshot. A reload can never expose mismatched generations.
    route_snapshot: ArcSwap<RouteTableSnapshot>,
    probe_started: std::sync::atomic::AtomicBool,

    /// The silent worker nodes the last reload marked (sorted), which the
    /// liveness watch compares against the database to decide whether a
    /// reload is due. Written under `route_reload_lock`; never read on the
    /// request path.
    silent_nodes: parking_lot::Mutex<Vec<i32>>,
    /// When this table started watching node heartbeats: silence is counted
    /// from here, so a restart does not take every worker out of rotation
    /// until its next heartbeat.
    watching_since: chrono::DateTime<chrono::Utc>,
    liveness_watch_started: std::sync::atomic::AtomicBool,

    /// Serializes reloads so their three-phase snapshot publication cannot
    /// interleave, even when manual refresh and database notification race.
    route_reload_lock: tokio::sync::Mutex<()>,
    /// The pins the last reload published for custom route upstream names,
    /// by host and port. A reload that cannot resolve a name keeps the
    /// addresses its previous pin was checked with. Weak: the route snapshot
    /// owns the pins.
    custom_route_pins: parking_lot::Mutex<HashMap<(String, u16), std::sync::Weak<PinnedUpstream>>>,

    /// Database connection for loading routes
    db: Arc<DatabaseConnection>,

    /// Immutable execution environment and endpoint resolver selected at startup.
    runtime_context: Arc<RuntimeContext>,

    /// Optional callback invoked after each route reload with sleeping environment entries.
    on_sleeping_callback: parking_lot::Mutex<Option<OnSleepingCallback>>,

    /// Optional async callback invoked after each successful reload.
    /// Used to publish per-deployment internal DNS records (ADR-012-lite)
    /// in lockstep with the route table.
    on_reload_callback: parking_lot::Mutex<Option<OnReloadCallback>>,

    /// Optional async callback invoked after each successful reload with
    /// the list of cert-eligible hostnames. Used for eager TLS pre-provisioning
    /// (ADR-018): the proxy wires the on-demand cert manager here so new
    /// deployment routes get a cert issued before the first HTTPS request.
    on_cert_eligible_callback: parking_lot::Mutex<Option<OnCertEligibleCallback>>,

    /// Monotonically increasing version of the in-memory `routes` map.
    /// Bumped at the end of every successful `load_routes()`. Workers
    /// long-poll `GET /internal/.../routes/snapshot?since=N` and the
    /// handler waits until this counter exceeds `N` (or a timeout)
    /// before returning the current snapshot.
    ///
    /// In the [`RouteGenerationRole::Authoritative`] process each value is
    /// claimed from the durable `route_generation` row (see
    /// [`Self::advance_generation`]), so the numbering agents ACK and the
    /// completion gate compares is one sequence, monotonic across restarts.
    /// Shared with the claim-retry task (see [`Self::schedule_claim_retry`]).
    generation: Arc<std::sync::atomic::AtomicU64>,

    /// Whether at least one `load_routes()` has published a route snapshot.
    /// Separate from `generation`, which an authoritative process only
    /// advances once a generation is durably claimed.
    loaded: std::sync::atomic::AtomicBool,

    /// A claim-retry task is running (at most one per table).
    claim_retry_pending: Arc<std::sync::atomic::AtomicBool>,

    /// Whether this process owns the durable `route_generation` row
    /// ([`RouteGenerationRole::Authoritative`], the default) or only numbers
    /// its own reloads ([`RouteGenerationRole::Local`]). Read once per reload,
    /// never on the request path.
    generation_authoritative: std::sync::atomic::AtomicBool,

    /// Notify hookup so long-poll handlers can sleep until the next
    /// generation bump rather than spinning. Awoken on every
    /// `load_routes()` success.
    generation_changed: Arc<tokio::sync::Notify>,

    /// Docker network this process adopts Traefik-labelled containers from, or
    /// `None` when label discovery is not enabled here.
    ///
    /// Section 6 of [`Self::load_routes`] loads **nothing** while this is
    /// `None`, and only rows for this exact network otherwise. That is what
    /// makes turning discovery off (or repointing it at another network)
    /// actually take effect: `traefik_discovered_routes` rows outlive the
    /// configuration that created them, and a disabled reconciler will never
    /// come back to delete them.
    ///
    /// Deliberately injected by the process bootstrap (`temps serve` /
    /// `temps proxy`) rather than read from the environment here — this crate
    /// does not parse configuration.
    traefik_discovery_network: RwLock<Option<String>>,

    /// The control plane's private view (ADR-115 D3): a table holding only
    /// the private addresses node `0` serves on its listener, republished
    /// from every snapshot this table stores. Created on first use, so an
    /// install that never serves a private address pays nothing.
    private_view: std::sync::OnceLock<Arc<CachedPeerTable>>,
    /// Where local containers' Docker network addresses are kept; unset
    /// until the bootstrap starts the watcher that fills it.
    direct_dial: std::sync::OnceLock<Arc<DirectDialRegistry>>,

    /// Whether each reload reads `route_change_seq` first and records it in
    /// `applied_route_change` once its routes are live. Off by default; the
    /// split-mode `temps proxy` turns it on (see
    /// [`crate::proxy_route_ack::ProxyRouteAck`]). One small query per
    /// reload, never on the request path.
    route_change_tracking: std::sync::atomic::AtomicBool,
    /// Highest `route_change_seq` value read before a reload whose routes
    /// then went live: every route change numbered at or below it is in this
    /// table. 0 until the first tracked reload.
    applied_route_change: std::sync::atomic::AtomicI64,
}

impl CachedPeerTable {
    pub async fn run_active_probes(self: Arc<Self>) {
        use futures::{stream::FuturesUnordered, StreamExt};
        if self.probe_started.swap(true, Ordering::AcqRel) {
            return;
        }
        struct StartedGuard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for StartedGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _started = StartedGuard(&self.probe_started);
        let client = crate::replica_policy::probe_client_with_retry(
            || {
                temps_core::http_client::client_builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
            },
            temps_core::retry::RetryConfig::default(),
        )
        .await;
        use std::{cmp::Reverse, collections::BinaryHeap, time::Instant};
        let mut snapshot = Arc::new(Vec::new());
        let mut entries: HashMap<usize, (crate::replica_policy::Probe, Instant)> = HashMap::new();
        let mut due = BinaryHeap::new();
        let mut running = HashSet::new();
        let mut tasks = FuturesUnordered::new();
        loop {
            let now = Instant::now();
            let current = self.route_snapshot.load().active_probes.clone();
            // Reconcile membership only when routes publish a new snapshot.
            // Completions only update one deadline, never scan every replica.
            if !Arc::ptr_eq(&snapshot, &current) {
                snapshot = current;
                let mut previous = std::mem::take(&mut entries);
                due.clear();
                for probe in snapshot.iter() {
                    let key = Arc::as_ptr(&probe.state) as usize;
                    let when = previous
                        .remove(&key)
                        .filter(|(old, _)| {
                            old.url == probe.url
                                && old.config.health_check.interval_seconds
                                    == probe.config.health_check.interval_seconds
                        })
                        .map(|(_, when)| when)
                        .unwrap_or(now);
                    entries.insert(key, (probe.clone(), when));
                    if !running.contains(&key) {
                        due.push(Reverse((when, key)));
                    }
                }
            }
            // Earliest deadlines get the next free slot. At most one request
            // per replica and 16 overall; overdue work stays in the bounded heap.
            while running.len() < 16 {
                let Some(&Reverse((when, key))) = due.peek() else {
                    break;
                };
                if when > now {
                    break;
                }
                due.pop();
                let Some((probe, next)) = entries.get_mut(&key) else {
                    continue;
                };
                *next = now
                    + std::time::Duration::from_secs(u64::from(
                        probe.config.health_check.interval_seconds,
                    ));
                running.insert(key);
                let probe = probe.clone();
                let client = client.clone();
                tasks.push(async move {
                    probe.check(&client).await;
                    key
                });
            }
            // Poll only the snapshot pointer when idle. With available slots,
            // also wake at the earliest deadline; a full pool waits for a result.
            let mut wake_at = now + std::time::Duration::from_millis(250);
            if running.len() < 16 {
                if let Some(Reverse((when, _))) = due.peek() {
                    wake_at = wake_at.min(*when);
                }
            }
            tokio::select! {
                Some(key) = tasks.next(), if !tasks.is_empty() => {
                    running.remove(&key);
                    if let Some((_, when)) = entries.get(&key) {
                        due.push(Reverse((*when, key)));
                    }
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wake_at)) => {}
            }
        }
    }

    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self::new_with_runtime_context(db, Arc::new(RuntimeContext::host()))
    }

    pub fn new_with_runtime_context(
        db: Arc<DatabaseConnection>,
        runtime_context: Arc<RuntimeContext>,
    ) -> Self {
        Self {
            route_snapshot: ArcSwap::from_pointee(RouteTableSnapshot::default()),
            probe_started: std::sync::atomic::AtomicBool::new(false),
            silent_nodes: parking_lot::Mutex::new(Vec::new()),
            watching_since: temps_core::node_liveness::process_watching_since(),
            liveness_watch_started: std::sync::atomic::AtomicBool::new(false),
            route_reload_lock: tokio::sync::Mutex::new(()),
            custom_route_pins: parking_lot::Mutex::new(HashMap::new()),
            db,
            runtime_context,
            on_sleeping_callback: parking_lot::Mutex::new(None),
            on_reload_callback: parking_lot::Mutex::new(None),
            on_cert_eligible_callback: parking_lot::Mutex::new(None),
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            loaded: std::sync::atomic::AtomicBool::new(false),
            claim_retry_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation_authoritative: std::sync::atomic::AtomicBool::new(true),
            generation_changed: Arc::new(tokio::sync::Notify::new()),
            // Off until the bootstrap says otherwise: label discovery is
            // opt-in, so the safe default is "adopt nothing".
            traefik_discovery_network: RwLock::new(None),
            private_view: std::sync::OnceLock::new(),
            direct_dial: std::sync::OnceLock::new(),
            route_change_tracking: std::sync::atomic::AtomicBool::new(false),
            applied_route_change: std::sync::atomic::AtomicI64::new(0),
        }
    }

    /// Record, for every reload from now on, which route changes it applied
    /// (see [`crate::proxy_route_ack`]). Call it before the first
    /// `load_routes()` so the first reload is counted.
    pub fn enable_route_change_tracking(&self) {
        self.route_change_tracking
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Hold the reload lock, so a reload started meanwhile waits as a slow
    /// one would (tests of what must not depend on a reload finishing).
    #[cfg(test)]
    pub(crate) async fn hold_reload_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.route_reload_lock.lock().await
    }

    /// The highest route change a reload of this table has applied; 0 until
    /// a tracked reload succeeds.
    pub fn applied_route_change(&self) -> i64 {
        self.applied_route_change
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The route change a reload starting now is guaranteed to include, when
    /// tracking is on and the sequence can be read. Read before the routes
    /// are: a change numbered at or below it committed before this read, so
    /// the reload sees it. A failed read only means this reload is not
    /// counted; the next one is.
    pub(crate) async fn route_change_before_reload(&self) -> Option<i64> {
        if !self
            .route_change_tracking
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        match crate::proxy_route_ack::read_route_change(self.db.as_ref()).await {
            Ok(change) => Some(change),
            Err(error) => {
                debug!(
                    %error,
                    "Could not read route_change_seq before reloading routes; this reload is \
                     not counted as applying any route change"
                );
                None
            }
        }
    }

    /// Record that the reload which read `change` before it started has
    /// made its routes live.
    pub(crate) fn record_applied_route_change(&self, change: Option<i64>) {
        if let Some(change) = change {
            self.applied_route_change
                .fetch_max(change, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Dial local containers on their Docker network once `registry` holds a
    /// verified address for them, instead of through their published port.
    /// Call it before the initial route load; routes loaded before it keep
    /// the published port. Only the first call takes effect.
    pub fn set_direct_dial(&self, registry: Arc<DirectDialRegistry>) {
        if self.direct_dial.set(registry).is_err() {
            warn!("Direct container dialing was already set up for this route table; ignoring the second registry");
        }
    }

    /// Point Section 6 of `load_routes()` at the Docker network this process
    /// adopts Traefik-labelled containers from.
    ///
    /// `Some(network)` when label discovery is enabled here, `None` (the
    /// default) to load no discovered routes at all. Call it before the initial
    /// route load; the next `load_routes()` picks it up.
    ///
    /// The split-mode `temps proxy` process must set this too even though it
    /// never runs the reconciler: it is a *reader* of `traefik_discovered_routes`
    /// and would otherwise serve none of them.
    pub fn set_traefik_discovery_network(&self, network: Option<String>) {
        let network = network
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
        match &network {
            Some(n) => info!(
                "Traefik label discovery is enabled for this process: routes discovered on Docker \
                 network '{}' will be served",
                n
            ),
            None => debug!(
                "Traefik label discovery is not enabled for this process: no discovered routes \
                 will be served"
            ),
        }
        *self.traefik_discovery_network.write() = network;
    }

    /// Choose whether this process owns the durable `route_generation` row.
    ///
    /// Exactly one process per control plane numbers the generations workers
    /// ACK: the one serving `GET /internal/nodes/{id}/routes/snapshot`
    /// (`temps serve`). The split-mode `temps proxy` loads the same routes
    /// from the same database but never answers workers, so it uses
    /// [`RouteGenerationRole::Local`]. When both wrote the row, whichever
    /// process had reloaded more often could set the completion gate's target
    /// to a generation the snapshot endpoint had never issued, and a worker
    /// deployment then timed out waiting for ACKs that could not arrive.
    ///
    /// Call it before the first `load_routes()`.
    pub fn set_route_generation_role(&self, role: RouteGenerationRole) {
        let authoritative = role == RouteGenerationRole::Authoritative;
        self.generation_authoritative
            .store(authoritative, std::sync::atomic::Ordering::Release);
        if authoritative {
            debug!("Route generations are claimed from the durable route_generation row");
        } else {
            info!(
                "Route generations are numbered locally in this process; route_generation is \
                 owned by the process serving the worker route-sync endpoint"
            );
        }
    }

    /// The role set by [`Self::set_route_generation_role`].
    pub fn route_generation_role(&self) -> RouteGenerationRole {
        if self
            .generation_authoritative
            .load(std::sync::atomic::Ordering::Acquire)
        {
            RouteGenerationRole::Authoritative
        } else {
            RouteGenerationRole::Local
        }
    }

    /// Number the reload that just finished, returning the generation it
    /// published, or why it could not be claimed yet.
    ///
    /// Authoritative: one atomic statement claims the next value of the
    /// durable counter (see [`claim_route_generation_within`]). A single-row
    /// update cannot interleave with another writer's, so two claims never
    /// return the same value, and taking the greatest of the stored value,
    /// the in-memory value and every stored node ACK means no sequence goes
    /// backwards: a restored database below this process's numbering, or a
    /// process that restarted below the database's, both continue from the
    /// higher one.
    ///
    /// A generation is published only once its claim has committed, so a
    /// number workers were given always exists in the row and can never be
    /// issued again, even across a restart. When the claim fails (the
    /// database is unreachable, stalls past `ROUTE_GENERATION_CLAIM_TIMEOUT`,
    /// or the commit cannot be confirmed) the reload's routes are already
    /// live in this process, and a single background task retries the claim
    /// with backoff and publishes the generation for whatever routes are
    /// current when it succeeds. Workers keep their previous routes until
    /// then.
    ///
    /// Local: the in-memory counter only; the row is never touched.
    ///
    /// Runs once per reload (control plane, serialized by
    /// `route_reload_lock`), never per request.
    async fn advance_generation(&self) -> Result<u64, RouteGenerationError> {
        use std::sync::atomic::Ordering;
        if !self.generation_authoritative.load(Ordering::Acquire) {
            return Ok(self.generation.fetch_add(1, Ordering::AcqRel) + 1);
        }
        let previous = self.generation.load(Ordering::Acquire);
        match claim_route_generation(self.db.as_ref(), previous).await {
            Ok(claimed) => Ok(adopt_claimed_generation(&self.generation, claimed)),
            Err(error) => {
                warn!(
                    previous_generation = previous,
                    "{error}; the new routes are live in this process, and their generation \
                     will be published to workers once a retried claim commits"
                );
                self.schedule_claim_retry();
                Err(error)
            }
        }
    }

    /// Retry a failed generation claim in the background until one commits,
    /// then publish it and wake waiters. At most one task per table; a
    /// reload whose own claim succeeds in the meantime is harmless (the
    /// retry then claims and publishes one more, higher, generation).
    fn schedule_claim_retry(&self) {
        use std::sync::atomic::Ordering;
        if self.claim_retry_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let db = self.db.clone();
        let generation = self.generation.clone();
        let notify = self.generation_changed.clone();
        let pending = self.claim_retry_pending.clone();
        tokio::spawn(async move {
            let mut delay = ROUTE_GENERATION_RETRY_INITIAL_DELAY;
            let mut attempt: u32 = 0;
            loop {
                tokio::time::sleep(delay).await;
                attempt = attempt.saturating_add(1);
                let previous = generation.load(Ordering::Acquire);
                match claim_route_generation(db.as_ref(), previous).await {
                    Ok(claimed) => {
                        let published = adopt_claimed_generation(&generation, claimed);
                        pending.store(false, Ordering::Release);
                        notify.notify_waiters();
                        info!(
                            generation = published,
                            attempt,
                            "Published route generation {published} after retrying its claim"
                        );
                        return;
                    }
                    Err(error) => {
                        warn!(
                            previous_generation = previous,
                            attempt,
                            retry_in_ms = delay.as_millis() as u64,
                            "{error}; retrying the route generation claim"
                        );
                        delay = (delay * 2).min(ROUTE_GENERATION_RETRY_MAX_DELAY);
                    }
                }
            }
        });
    }

    /// Current in-memory route table generation. Bumped on every
    /// successful `load_routes()`. Workers poll this via the sync
    /// endpoint to know when to refetch.
    pub fn current_generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Subscribe to generation-bump notifications. Each waiter is
    /// woken on the next successful reload.
    pub fn generation_notifier(&self) -> Arc<tokio::sync::Notify> {
        self.generation_changed.clone()
    }

    /// Whether the route table has completed at least one successful load.
    ///
    /// Set by every successful `load_routes()` before waiters are woken,
    /// whether or not the reload's generation has been claimed yet.
    /// Used by the proxy to decide whether to wait for the first load before
    /// falling back to the console for an unmatched host (the proxy now binds
    /// its listeners before the initial route load completes).
    pub fn has_loaded(&self) -> bool {
        self.loaded.load(std::sync::atomic::Ordering::Acquire) || self.current_generation() > 0
    }

    /// Wait until the route table has loaded at least once, up to `timeout`.
    ///
    /// Returns `true` if the table is (or became) loaded, `false` on timeout.
    /// Mirrors `OnDemandManager::wait_for_route_reload`: build the `Notified`
    /// future *before* re-checking `has_loaded()` so a generation bump that
    /// races this call can't be missed (lost-wakeup safe).
    pub async fn wait_until_loaded(&self, timeout: std::time::Duration) -> bool {
        if self.has_loaded() {
            return true;
        }
        let notified = self.generation_changed.notified();
        // Re-check after arming the notification to close the race window.
        if self.has_loaded() {
            return true;
        }
        match tokio::time::timeout(timeout, notified).await {
            Ok(()) => self.has_loaded(),
            Err(_) => self.has_loaded(),
        }
    }

    /// Set a callback that fires after each `load_routes()` with the sleeping environment entries.
    pub fn set_on_sleeping_callback(&self, callback: OnSleepingCallback) {
        *self.on_sleeping_callback.lock() = Some(callback);
    }

    /// Set an async callback fired after every successful `load_routes()`.
    /// Used by `temps-dns::DeploymentDnsPublisher` to reconcile internal
    /// FQDN records in lockstep with the route table.
    pub fn set_on_reload_callback(&self, callback: OnReloadCallback) {
        *self.on_reload_callback.lock() = Some(callback);
    }

    /// Set an async callback fired after every successful `load_routes()` with
    /// the list of cert-eligible hostnames in the new route table. Used by the
    /// proxy to eagerly pre-provision TLS certificates (ADR-018) so new
    /// deployments get a cert before the first HTTPS request arrives.
    pub fn set_on_cert_eligible_callback(&self, callback: OnCertEligibleCallback) {
        *self.on_cert_eligible_callback.lock() = Some(callback);
    }

    /// Return all currently-loaded hostnames with `cert_eligible = true`.
    ///
    /// Used for an immediate one-time provisioning pass after the cert manager
    /// is wired up (covers domains already in the table from the initial load).
    pub fn cert_eligible_hosts(&self) -> Vec<String> {
        self.route_snapshot
            .load()
            .legacy
            .exact
            .iter()
            .filter(|(host, r)| r.cert_eligible && !host.starts_with("*."))
            .map(|(host, _)| host.clone())
            .collect()
    }

    /// Get route by HTTP Host header
    ///
    /// Used for route_type = 'http' routes.
    /// Checks exact matches first, then wildcard patterns.
    pub fn get_route_by_host(&self, host: &str) -> Option<RouteInfo> {
        let snapshot = self.route_snapshot.load();
        if snapshot.legacy.is_reserved(host) {
            return None;
        }

        // 1. Try exact match in HTTP routes
        if let Some(route) = snapshot.http_routes.get(host) {
            return Some(route.clone());
        }

        // 2. Exact project/environment domains take precedence over every
        // wildcard route, including operator-configured custom wildcards.
        if let Some(route) = snapshot.legacy.exact.get(host) {
            return Some(route.clone());
        }

        // 3. Try wildcard match in HTTP wildcards
        if let Some(route) = snapshot.http_wildcards.match_domain(host) {
            return Some(route.clone());
        }

        // 4. Fall back to project/environment wildcard routes.
        snapshot.legacy.wildcards.match_domain(host).cloned()
    }

    /// Get route by TLS SNI hostname
    ///
    /// Used for route_type = 'tls' routes.
    /// Checks exact matches first, then wildcard patterns.
    pub fn get_route_by_sni(&self, sni: &str) -> Option<RouteInfo> {
        let snapshot = self.route_snapshot.load();
        if snapshot.legacy.is_reserved(sni) {
            return None;
        }

        // 1. Try exact match in TLS routes
        if let Some(route) = snapshot.tls_routes.get(sni) {
            return Some(route.clone());
        }

        // 2. A TLS wildcard never takes a name an exact route serves -- a
        //    project or environment hostname, or an exact HTTP route --
        //    including one with no live deployment right now. Passing that
        //    name through would hand its traffic to the wildcard's upstream.
        if snapshot.has_exact_route(sni) {
            return None;
        }

        // 3. Try wildcard match in TLS wildcards
        if let Some(route) = snapshot.tls_wildcards.match_domain(sni) {
            return Some(route.clone());
        }

        None
    }

    /// Resolve a hostname across every lookup strategy in proxy order: TLS
    /// routes first, then HTTP and legacy routes. Stable per-environment
    /// hostnames (env_domains, the env subdomain, the env preview alias) live in
    /// the legacy map, so the on-demand TLS gate (ADR-018 §2 second/third check)
    /// MUST consult all three — checking only `get_route_by_sni` would miss them
    /// and reject every certable host. O(1) per map, no I/O.
    pub fn resolve_route_for_sni(&self, sni: &str) -> Option<RouteInfo> {
        let snapshot = self.route_snapshot.load();
        if snapshot.legacy.is_reserved(sni) {
            return None;
        }
        // Exact names first, whatever their kind, then wildcards: the order
        // `get_route_by_sni` and the HTTP lookup resolve a name in.
        snapshot
            .tls_routes
            .get(sni)
            .or_else(|| snapshot.http_routes.get(sni))
            .or_else(|| snapshot.legacy.exact.get(sni))
            .or_else(|| snapshot.tls_wildcards.match_domain(sni))
            .or_else(|| snapshot.http_wildcards.match_domain(sni))
            .or_else(|| snapshot.legacy.wildcards.match_domain(sni))
            .cloned()
    }

    /// Insert a route directly into the legacy routes map. Test/seed support for
    /// callers in other crates (e.g. the proxy's on-demand cert gate tests) that
    /// need a populated route table without standing up a database. Not used on
    /// the production load path — `load_routes` owns that.
    #[doc(hidden)]
    pub fn insert_route_for_test(&self, host: &str, route: RouteInfo) {
        let mut snapshot = (*self.route_snapshot.load_full()).clone();
        if host.starts_with("*.") {
            let mut wildcard_route = route.clone();
            wildcard_route.cert_eligible = false;
            snapshot.legacy.wildcards.insert(host, wildcard_route);
        }
        snapshot.legacy.exact.insert(host.to_string(), route);
        snapshot.ownership = build_route_ownership_snapshot(
            snapshot.legacy.exact.keys(),
            snapshot.http_routes.keys(),
            snapshot.tls_routes.keys(),
            snapshot
                .legacy
                .reserved_console_host
                .iter()
                .chain(snapshot.legacy.reserved_ingress_host.iter())
                .cloned(),
        );
        self.route_snapshot.store(Arc::new(snapshot));
    }

    /// Make `host` a signed-in address for cross-crate tests without
    /// database setup.
    #[doc(hidden)]
    pub fn insert_gate_policy_for_test(&self, host: &str, policy: GatePolicy) {
        let mut snapshot = (*self.route_snapshot.load_full()).clone();
        snapshot.gated.insert(gate_host_key(host), Arc::new(policy));
        self.route_snapshot.store(Arc::new(snapshot));
    }

    /// Treat the table as loaded for cross-crate tests without database
    /// setup, so an unknown host does not wait for a first load.
    #[doc(hidden)]
    pub fn mark_loaded_for_test(&self) {
        self.loaded
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Publish compiled ingress endpoints for cross-crate tests without
    /// database setup.
    #[doc(hidden)]
    pub fn set_ingress_snapshot_for_test(&self, ingress: crate::ingress::IngressSnapshot) {
        let mut snapshot = (*self.route_snapshot.load_full()).clone();
        snapshot.ingress = Arc::new(ingress);
        self.route_snapshot.store(Arc::new(snapshot));
    }

    /// Attach path routes to a source environment for cross-crate tests
    /// without database setup.
    #[doc(hidden)]
    pub fn insert_path_routes_for_test(&self, environment_id: i32, mut routes: Vec<PathRoute>) {
        let mut snapshot = (*self.route_snapshot.load_full()).clone();
        routes.sort_by_key(|route| std::cmp::Reverse(route.prefix.len()));
        snapshot
            .path_routes
            .insert(environment_id, Arc::from(routes));
        self.route_snapshot.store(Arc::new(snapshot));
    }

    /// Insert a TLS route for cross-crate tests without database setup.
    #[doc(hidden)]
    pub fn insert_tls_route_for_test(&self, host: &str, route: RouteInfo) {
        let mut snapshot = (*self.route_snapshot.load_full()).clone();
        snapshot.tls_routes.insert(host.to_string(), route);
        snapshot.ownership.exact.insert(host.to_string());
        self.route_snapshot.store(Arc::new(snapshot));
    }

    /// Reserve the console hostname for cross-crate tests without database setup.
    #[doc(hidden)]
    pub fn reserve_hostname_for_test(&self, host: &str) {
        let mut snapshot = (*self.route_snapshot.load_full()).clone();
        snapshot.legacy.reserved_console_host = Some(host.to_string());
        snapshot.ownership.reserved_hosts.insert(host.to_string());
        self.route_snapshot.store(Arc::new(snapshot));
    }

    /// Reserve the public ingress hostname for cross-crate tests without
    /// database setup.
    #[doc(hidden)]
    pub fn reserve_public_ingress_hostname_for_test(&self, host: &str) {
        let mut snapshot = (*self.route_snapshot.load_full()).clone();
        snapshot.legacy.reserved_ingress_host = Some(host.to_string());
        snapshot.ownership.reserved_hosts.insert(host.to_string());
        self.route_snapshot.store(Arc::new(snapshot));
    }

    /// Retain paused containers' port metadata to distinguish workers from
    /// unavailable web applications. Backend construction separately excludes
    /// paused deployments, even when a container status is stale.
    async fn load_deployment_containers(
        &self,
        deployment: &deployments::Model,
    ) -> Result<Vec<temps_entities::deployment_containers::Model>, RouteLoadError> {
        use sea_orm::{ColumnTrait, Condition, QueryFilter};
        use temps_entities::deployment_containers;

        let mut query = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.eq(deployment.id))
            .filter(deployment_containers::Column::DeletedAt.is_null());
        if deployment.state != "paused" {
            query = query.filter(
                Condition::any()
                    .add(deployment_containers::Column::ContainerPort.is_null())
                    .add(deployment_containers::Column::Status.is_null())
                    .add(deployment_containers::Column::Status.eq("running")),
            );
        }
        Ok(query.all(self.db.as_ref()).await?)
    }

    /// The path route (ADR 050) serving `path` on `host`, if any. One
    /// snapshot load, one hash lookup and a scan of that environment's few
    /// prefixes; no I/O. Platform paths (`/api/_temps`, ACME, …) never match.
    pub fn match_path_route(&self, host: &str, path: &str) -> Option<PathRoute> {
        let snapshot = self.route_snapshot.load();
        if snapshot.path_routes.is_empty()
            || temps_entities::project_group_routes::is_reserved_path(path)
        {
            return None;
        }
        // Service hostnames live in the legacy map. Operator `custom_routes`
        // point at arbitrary addresses, not at a service, so they have no
        // environment to carry rules and are deliberately not consulted.
        // A redirecting hostname (e.g. `www` → apex) redirects every path.
        let host_route = snapshot.legacy.get(host)?;
        if host_route.redirect_for(host).is_some() {
            return None;
        }
        let environment_id = host_route.environment.as_ref()?.id;
        snapshot
            .path_routes
            .get(&environment_id)?
            .iter()
            .find(|route| {
                temps_entities::project_group_routes::path_matches_prefix(path, &route.prefix)
            })
            .cloned()
    }

    /// Resolve every path route against the routes just built: each source
    /// environment gets its rules, each pointing at the target environment's
    /// route (same slug, or same branch for previews) at its current
    /// deployment. Runs once per reload, never per request.
    async fn load_path_routes(
        &self,
        routes: &HashMap<String, RouteInfo>,
        primary_hosts: &HashSet<String>,
    ) -> Result<HashMap<i32, Arc<[PathRoute]>>, sea_orm::DbErr> {
        use sea_orm::{ColumnTrait, QueryFilter, QuerySelect};
        use temps_entities::project_group_routes;

        let rules = project_group_routes::Entity::find()
            .all(self.db.as_ref())
            .await?;
        if rules.is_empty() {
            return Ok(HashMap::new());
        }
        let project_ids: HashSet<i32> = rules
            .iter()
            .flat_map(|r| [r.source_project_id, r.target_project_id])
            .collect();
        // Select only id + name: we don't need the full project row, and the
        // full fetch can be expensive when there are many projects.
        #[derive(sea_orm::FromQueryResult)]
        struct ProjectIdName {
            id: i32,
            name: String,
        }
        let project_names: HashMap<i32, String> = projects::Entity::find()
            .filter(projects::Column::Id.is_in(project_ids.iter().copied()))
            .select_only()
            .column(projects::Column::Id)
            .column(projects::Column::Name)
            .into_model::<ProjectIdName>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|p| (p.id, p.name))
            .collect();
        let mut environments_by_project: HashMap<i32, Vec<environments::Model>> = HashMap::new();
        for env in environments::Entity::find()
            .filter(environments::Column::ProjectId.is_in(project_ids))
            .filter(environments::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await?
        {
            environments_by_project
                .entry(env.project_id)
                .or_default()
                .push(env);
        }
        Ok(resolve_path_routes(
            &rules,
            &environments_by_project,
            &project_names,
            routes,
            primary_hosts,
        ))
    }

    /// Get route information for a host (O(1) lookup)
    pub fn get_route(&self, host: &str) -> Option<RouteInfo> {
        self.route_snapshot.load().legacy.get(host).cloned()
    }

    /// Look up an application hostname whose deployment currently has no live
    /// upstream (stopped or crashed containers, or a paused deployment).
    ///
    /// Returns `None` whenever a live route resolves the host, so a routable
    /// host is never reported as unavailable, and for the reserved console
    /// hostname. Sleeping on-demand environments are never recorded here:
    /// they keep going through the wake path. One snapshot load; meant for
    /// the proxy's route-miss path, not for every request.
    pub fn get_unavailable_route(&self, host: &str) -> Option<UnavailableRoute> {
        let snapshot = self.route_snapshot.load();
        // The unavailable map is usually empty, so check it first: console
        // and unknown-host requests pay one hash lookup, not the full chain.
        let route = snapshot.unavailable.get(host)?;
        if snapshot.legacy.is_reserved(host) || snapshot.has_live_route(host) {
            return None;
        }
        Some(route.clone())
    }

    /// Record a status-page hostname for cross-crate tests without database
    /// setup. Not used on the production load path.
    #[doc(hidden)]
    pub fn insert_status_page_host_for_test(&self, host: &str, slug: Option<&str>) {
        let mut snapshot = (*self.route_snapshot.load_full()).clone();
        snapshot.legacy.status_page_hosts.insert(
            normalize_route_hostname(host).into_owned(),
            StatusPageHostRoute {
                slug: slug.map(Arc::from),
            },
        );
        self.route_snapshot.store(Arc::new(snapshot));
    }

    /// Record an unavailable hostname for cross-crate tests without database
    /// setup. Not used on the production load path.
    #[doc(hidden)]
    pub fn insert_unavailable_route_for_test(&self, host: &str, route: UnavailableRoute) {
        let mut snapshot = (*self.route_snapshot.load_full()).clone();
        snapshot.unavailable.record(host, &route);
        self.route_snapshot.store(Arc::new(snapshot));
    }

    /// Whether this hostname is reserved for the control plane: the console
    /// hostname or the public ingress hostname. Wake-on-request checks this
    /// before consulting sleeping wildcards.
    pub fn is_reserved_hostname(&self, host: &str) -> bool {
        self.route_snapshot.load().legacy.is_reserved(host)
    }

    /// Whether `host` is the dedicated public ingress hostname (ADR-051): an
    /// explicit `public_ingress_url` whose host is not the console host.
    ///
    /// The proxy sends such a request to the public-only console surface, and
    /// nowhere else. One lock-free snapshot load and one string comparison
    /// with no allocation, so it is safe on the per-request path. `host` may
    /// be a raw `Host` header: a `:port` suffix, a trailing dot and letter
    /// case are ignored.
    pub fn is_public_ingress_hostname(&self, host: &str) -> bool {
        let snapshot = self.route_snapshot.load();
        let Some(reserved) = snapshot.legacy.reserved_ingress_host.as_deref() else {
            return false;
        };
        let host = match host.rsplit_once(':') {
            Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                name
            }
            _ => host,
        };
        reserved.eq_ignore_ascii_case(host.trim_end_matches('.'))
    }

    /// The compiled ingress endpoints published with the current routes
    /// (ADR-055 §11). One lock-free snapshot load and one refcount; the
    /// caller decides a request against it without further shared state.
    pub fn ingress_snapshot(&self) -> Arc<crate::ingress::IngressSnapshot> {
        Arc::clone(&self.route_snapshot.load().ingress)
    }

    /// The status-page binding for `host`, if it is a status page's custom
    /// hostname (#1412). One lock-free snapshot load and one hash lookup; no
    /// allocation unless `host` carries uppercase letters. `host` may be a raw
    /// `Host` header: a `:port` suffix, a trailing dot and letter case are
    /// ignored.
    pub fn status_page_host(&self, host: &str) -> Option<StatusPageHostRoute> {
        let snapshot = self.route_snapshot.load();
        if snapshot.legacy.status_page_hosts.is_empty() {
            return None;
        }
        snapshot
            .legacy
            .status_page_hosts
            .get(normalize_route_hostname(host).as_ref())
            .cloned()
    }

    /// Return whether an active route or reserved control-plane hostname owns
    /// `host`. This is a single lock-free snapshot load and does not clone a
    /// `RouteInfo`; it is intended for the per-request wake gate.
    pub fn owns_hostname(&self, host: &str) -> bool {
        let snapshot = self.route_snapshot.load();
        if !snapshot.ownership.owns(host) {
            return false;
        }
        if !snapshot.owned_hosts.contains(host) || snapshot.ownership.owns_exactly(host) {
            return true;
        }
        // A platform hostname with no exact route (a sleeping or undeployed
        // environment's) is claimed here only by a wildcard. A TLS wildcard
        // never serves it (see `get_route_by_sni`), so it must not keep the
        // environment from waking; an HTTP-side wildcard still does.
        snapshot.http_wildcards.match_domain(host).is_some()
            || snapshot.legacy.wildcards.match_domain(host).is_some()
    }

    /// Get current number of routes in the table
    pub fn len(&self) -> usize {
        self.route_snapshot.load().legacy.exact.len()
    }

    /// Check if the route table is empty
    pub fn is_empty(&self) -> bool {
        self.route_snapshot.load().legacy.exact.is_empty()
    }

    /// Check if any route in the table points to a specific deployment.
    ///
    /// Used by `mark_deployment_complete` to verify the proxy's in-memory route
    /// table has actually loaded the new deployment — not just that the DB row
    /// was written (which would always be true since we just wrote it).
    pub fn has_route_for_deployment(&self, deployment_id: i32) -> bool {
        let snapshot = self.route_snapshot.load();
        snapshot.legacy.exact.values().any(|route| {
            route
                .deployment
                .as_ref()
                .is_some_and(|d| d.id == deployment_id)
        })
    }

    /// Snapshot of every `*.temps.local` route currently in the table.
    /// Returned as a flat `(host, RouteInfo)` vector cloned out of the
    /// current immutable route snapshot. Used by the internal
    /// route-sync endpoint to fan out the worker-side proxy table.
    ///
    /// Filters to the internal zone only. Custom-domain and preview
    /// routes are not part of this contract — workers don't need them
    /// (only the public edge proxy does).
    pub fn snapshot_internal_routes(&self) -> Vec<(String, RouteInfo)> {
        let snapshot = self.route_snapshot.load();
        snapshot
            .legacy
            .exact
            .iter()
            .filter(|(host, _)| host.ends_with(".temps.local"))
            .map(|(h, r)| (h.clone(), r.clone()))
            .collect()
    }

    /// Snapshot public container routes which can be served without bypassing
    /// control-plane request policy. Routes requiring redirect, wake-up,
    /// or per-project security processing stay on the control plane until
    /// those policies have a worker-side representation. Routes whose Shield
    /// mode acts on verdicts stay there too, unless `shield` says the worker
    /// runs Shield itself (ADR 066, D10).
    ///
    /// Hosts of a source environment that has path routes (ADR 050) are not
    /// exported either: the worker snapshot carries no path rules, so a
    /// worker-side ingress would send `/api` to the frontend instead of the
    /// target service. They stay on control-plane ingress, where the rules
    /// are applied.
    pub fn snapshot_worker_public_routes(&self, shield: ShieldPinning) -> Vec<(String, RouteInfo)> {
        let snapshot = self.route_snapshot.load();
        snapshot
            .legacy
            .exact
            .iter()
            .filter(|(host, route)| {
                !host.ends_with(".temps.local") && worker_servable(&snapshot, route, shield)
            })
            .map(|(host, route)| (host.clone(), route.clone()))
            .collect()
    }

    /// Private addresses a worker serves on its private listener (ADR 064
    /// D5), for `node_id` only, with whether each passes the same rules as a
    /// public worker route. A private address another worker serves, or no
    /// worker, is never in it.
    pub fn snapshot_worker_private_routes(
        &self,
        node_id: i32,
    ) -> Vec<(String, PrivateRoute, bool)> {
        let snapshot = self.route_snapshot.load();
        snapshot
            .private
            .iter()
            .filter(|(_, private)| {
                private.address.node_id == Some(node_id) && private.address.on_listener()
            })
            .map(|(host, private)| {
                (
                    host.clone(),
                    private.clone(),
                    worker_servable(&snapshot, &private.route, ShieldPinning::Attack),
                )
            })
            .collect()
    }

    /// The private address at `host` that `node_id` serves through
    /// tailscaled (ADR 065 D3), with whether it passes the same rules as a
    /// public worker route. `None` for any other address: one served by the
    /// listener, by another worker, or by nobody.
    pub fn worker_tailnet_route(&self, node_id: i32, host: &str) -> Option<(PrivateRoute, bool)> {
        let snapshot = self.route_snapshot.load();
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        snapshot
            .private
            .iter()
            .find(|(candidate, private)| {
                candidate.trim_end_matches('.').eq_ignore_ascii_case(&host)
                    && private.address.node_id == Some(node_id)
                    && private.address.on_tailscale()
            })
            .map(|(_, private)| {
                (
                    private.clone(),
                    worker_servable(&snapshot, &private.route, ShieldPinning::Attack),
                )
            })
    }

    /// Whether `host` is a private address (ADR 064 D5).
    pub fn is_private_hostname(&self, host: &str) -> bool {
        let snapshot = self.route_snapshot.load();
        !snapshot.legacy.private_hosts.is_empty()
            && snapshot
                .legacy
                .private_hosts
                .contains(&host.trim_end_matches('.').to_ascii_lowercase())
    }

    /// The gate in front of `host` (ADR 065 D7), if it is a signed-in
    /// address. Lock-free, and a no-op lookup on an install with none.
    pub fn gate_for_host(&self, host: &str) -> Option<Arc<GatePolicy>> {
        let snapshot = self.route_snapshot.load();
        gate_lookup(&snapshot.gated, host, |host| {
            snapshot.legacy.exact.contains_key(host)
        })
    }

    pub fn worker_public_route_count(&self) -> usize {
        self.route_snapshot
            .load()
            .legacy
            .exact
            .keys()
            .filter(|host| !host.ends_with(".temps.local"))
            .count()
    }

    /// Public hostnames of sleeping on-demand environments: routed nowhere
    /// until a visit wakes them, but the control-plane proxy answers them.
    pub fn public_sleeping_hostnames(&self) -> Vec<String> {
        self.route_snapshot.load().sleeping_public_hosts.to_vec()
    }

    /// Every public hostname the control-plane proxy answers (ADR-107 D4),
    /// read from one snapshot: its routes, the custom hostnames of published
    /// status pages, and sleeping on-demand environments. The console's and
    /// the public ingress's own hostnames are never among them.
    pub fn control_plane_public_hostnames(&self) -> Vec<String> {
        let snapshot = self.route_snapshot.load();
        let routed = snapshot
            .legacy
            .exact
            .keys()
            .filter(|host| !host.ends_with(".temps.local"));
        let status_pages = snapshot
            .legacy
            .status_page_hosts
            .iter()
            .filter(|(host, route)| route.slug.is_some() && is_public_hostname(host))
            .map(|(host, _)| host);
        routed
            .chain(status_pages)
            .chain(snapshot.sleeping_public_hosts.iter())
            .cloned()
            .collect()
    }

    /// Marks `host` as a sleeping environment's, for callers in other
    /// crates that need one without a database. `load_routes` owns this on
    /// the production path.
    #[doc(hidden)]
    pub fn insert_sleeping_host_for_test(&self, host: &str) {
        let mut snapshot = self.route_snapshot.load().as_ref().clone();
        let mut hosts = snapshot.sleeping_public_hosts.to_vec();
        hosts.push(normalize_route_hostname(host).into_owned());
        snapshot.sleeping_public_hosts = hosts.into();
        self.route_snapshot.store(Arc::new(snapshot));
    }

    /// Every public hostname in the route table, whoever serves it.
    pub fn public_hostnames(&self) -> Vec<String> {
        self.route_snapshot
            .load()
            .legacy
            .exact
            .keys()
            .filter(|host| !host.ends_with(".temps.local"))
            .cloned()
            .collect()
    }
}

#[temps_core::async_trait::async_trait]
impl temps_core::route_table::RouteTableRefresher for CachedPeerTable {
    async fn refresh_routes(&self) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        self.load_routes().await?;
        let snapshot = self.route_snapshot.load();
        let count =
            snapshot.legacy.exact.len() + snapshot.http_routes.len() + snapshot.tls_routes.len();
        Ok(count)
    }

    async fn application_serving_host(
        &self,
        host: &str,
    ) -> Result<Option<String>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self
            .application_use_of(host)
            .await?
            .map(|usage| usage.describe().to_string()))
    }
}

/// How an application currently uses a hostname. See
/// [`CachedPeerTable::application_use_of`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplicationHostUse {
    /// A live route resolves it: an exact route, or a wildcard that covers it.
    LiveRoute,
    /// It belongs to a deployment with no live upstream (stopped, crashed or
    /// paused). The proxy answers 503 on it today.
    StoppedDeployment,
    /// It wakes an on-demand environment that is currently asleep.
    SleepingEnvironment,
    /// It is the generated hostname of an environment that has not been
    /// deployed yet, and becomes a live route on its first deployment.
    EnvironmentHostname,
}

impl ApplicationHostUse {
    /// A phrase that completes "… is already used by …".
    pub fn describe(self) -> &'static str {
        match self {
            Self::LiveRoute => "a deployed application",
            Self::StoppedDeployment => "an application whose deployment is stopped or paused",
            Self::SleepingEnvironment => "a sleeping on-demand environment",
            Self::EnvironmentHostname => "an environment's generated hostname",
        }
    }
}

/// Whether a stored route hostname, exact or a single-label wildcard
/// (`*.example.com`), covers `host`. Mirrors `WildcardMatcher`: a wildcard
/// stands for exactly one label.
fn stored_hostname_covers(stored: &str, host: &str) -> bool {
    let stored = stored.trim_end_matches('.');
    match stored.strip_prefix("*.") {
        Some(base) if !base.is_empty() => host
            .split_once('.')
            .is_some_and(|(label, rest)| !label.is_empty() && rest.eq_ignore_ascii_case(base)),
        Some(_) => false,
        None => stored.eq_ignore_ascii_case(host),
    }
}

impl CachedPeerTable {
    /// What serves `host` as an application right now, judged against a fresh
    /// load of the route table.
    ///
    /// This is the complete answer to "would reserving this hostname for the
    /// platform take something offline": the route table is where exact
    /// routes, wildcard routes and generated environment names all come
    /// together, and it is what drops a project route once a host is
    /// reserved. Checked, in order:
    ///
    /// 1. live routes, including wildcard matches;
    /// 2. hosts whose deployment is stopped or paused;
    /// 3. hosts that wake a sleeping on-demand environment;
    /// 4. the generated hostname of an environment not deployed yet.
    ///
    /// A host that is already reserved (the console, the current public
    /// ingress host) is not reported: no project route exists on it.
    ///
    /// Reloads the table, so it belongs on a rare control-plane write, never
    /// on a request path.
    pub async fn application_use_of(
        &self,
        host: &str,
    ) -> Result<Option<ApplicationHostUse>, RouteLoadError> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        use temps_entities::{environments, settings};

        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return Ok(None);
        }

        let sleeping = self.load_routes().await?;
        {
            let snapshot = self.route_snapshot.load();
            if snapshot.legacy.is_reserved(&host) {
                return Ok(None);
            }
            if snapshot.has_live_route(&host) {
                return Ok(Some(ApplicationHostUse::LiveRoute));
            }
            if snapshot.unavailable.get(&host).is_some() {
                return Ok(Some(ApplicationHostUse::StoppedDeployment));
            }
        }
        if sleeping
            .iter()
            .any(|entry| stored_hostname_covers(&entry.domain, &host))
        {
            return Ok(Some(ApplicationHostUse::SleepingEnvironment));
        }

        // An environment that has never been deployed has no route yet, but
        // its generated hostname is already promised to it. One indexed
        // lookup by subdomain rather than a scan of every environment.
        let preview_domain = settings::Entity::find()
            .one(self.db.as_ref())
            .await?
            .map(|s| AppSettings::from_json(s.data))
            .unwrap_or_default()
            .preview_domain;
        let preview_base = preview_domain
            .trim()
            .trim_start_matches("*.")
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let subdomain = host
            .strip_suffix(preview_base.as_str())
            .and_then(|label| label.strip_suffix('.'))
            .filter(|label| !preview_base.is_empty() && !label.is_empty() && !label.contains('.'));
        if let Some(subdomain) = subdomain {
            let claimed = environments::Entity::find()
                .filter(environments::Column::Subdomain.eq(subdomain))
                .filter(environments::Column::DeletedAt.is_null())
                .one(self.db.as_ref())
                .await?
                .is_some();
            if claimed {
                return Ok(Some(ApplicationHostUse::EnvironmentHostname));
            }
        }

        Ok(None)
    }
}

/// Listens for PostgreSQL notifications and automatically reloads the route table
pub struct RouteTableListener {
    peer_table: Arc<CachedPeerTable>,
    database_url: String,
    queue: Arc<dyn temps_core::JobQueue>,
    task_handle: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RouteTableListener {
    pub fn new(
        peer_table: Arc<CachedPeerTable>,
        database_url: String,
        queue: Arc<dyn temps_core::JobQueue>,
    ) -> Self {
        Self {
            peer_table,
            database_url,
            queue,
            task_handle: std::sync::Mutex::new(None),
        }
    }

    /// Start listening for route table changes.
    ///
    /// Subscribes to PostgreSQL NOTIFYs first, then kicks off the initial route
    /// load on a detached task. Returning as soon as the LISTEN socket is up
    /// (rather than after the initial load) lets the proxy bind its listeners
    /// without waiting for the full, DB-heavy route load — the table fills in
    /// asynchronously and the proxy's first-load readiness wait covers the gap.
    ///
    /// Subscribing *before* the load (instead of after) closes a race: a NOTIFY
    /// fired during the initial load is buffered by the already-subscribed
    /// `PgListener` and drained by the recv loop, so no change is missed.
    pub async fn start_listening(self: Arc<Self>) -> anyhow::Result<()> {
        // Create PostgreSQL listener using sqlx and subscribe BEFORE the load.
        let pool =
            PgPool::connect_with(temps_database::postgres_options(&self.database_url)?).await?;
        let mut listener = PgListener::connect_with(&pool).await?;

        listener.listen("route_table_changes").await?;
        debug!(
            "Started listening for route table changes on PostgreSQL channel 'route_table_changes'"
        );

        // Kick off the initial load in the background — do NOT await it here.
        let initial_peer_table = self.peer_table.clone();
        tokio::spawn(async move {
            debug!("Loading initial route table (background)...");
            match initial_peer_table.load_routes().await {
                Ok(_) => debug!(
                    "Initial route table loaded with {} entries",
                    initial_peer_table.len()
                ),
                Err(e) => error!("Initial route table load failed: {}", e),
            }
        });

        // Spawn background task driven purely by PG NOTIFY events. Reloads
        // happen on demand: a NOTIFY arrives (insert/update/delete via DB
        // trigger) or the listener reconnects after an error. There is no
        // periodic timer — a quiet system stays quiet.
        let peer_table = self.peer_table.clone();
        let queue = self.queue.clone();
        let handle = tokio::spawn(async move {
            loop {
                match listener.recv().await {
                    Ok(n) => {
                        debug!("Received route table change notification: {}", n.payload());
                    }
                    Err(e) => {
                        error!("Listener error: {}", e);

                        // Attempt to reconnect after error
                        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

                        match PgListener::connect_with(&pool).await {
                            Ok(mut new_listener) => {
                                if let Err(e) = new_listener.listen("route_table_changes").await {
                                    error!("Failed to re-subscribe to notifications: {}", e);
                                } else {
                                    listener = new_listener;
                                    info!("Reconnected to route table notification listener");
                                }
                            }
                            Err(e) => {
                                error!("Failed to reconnect listener: {}", e);
                                warn!("Route table updates will not be received until reconnection succeeds");
                            }
                        }
                        // Fall through to reload once after reconnect to
                        // catch any changes missed during the gap.
                    }
                }

                // Reload routes after a NOTIFY or a reconnect
                if let Err(e) = peer_table.load_routes().await {
                    error!("Failed to reload routes: {}", e);
                } else {
                    let route_count = peer_table.len();
                    debug!("Route table synchronized ({} entries)", route_count);

                    let event =
                        temps_core::Job::RouteTableUpdated(temps_core::RouteTableUpdatedJob {
                            environment_id: None,
                            deployment_id: None,
                            route_count,
                            request_id: None,
                        });
                    if let Err(e) = queue.send(event).await {
                        error!("Failed to send RouteTableUpdated event: {}", e);
                    }
                }
            }
        });

        // Store the handle so it can be aborted on drop
        if let Ok(mut guard) = self.task_handle.lock() {
            *guard = Some(handle);
        }

        Ok(())
    }

    /// Stop the background listener task
    pub fn shutdown(&self) {
        if let Ok(mut guard) = self.task_handle.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
                info!("Route table listener stopped");
            }
        }
    }
}

impl Drop for RouteTableListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Attach path routes to source environments. The target of each rule is
/// the route of the target environment's *current* deployment: hostnames of
/// older deployments stay routable on their own, but a path route always
/// follows what the environment serves now. A target with no backend at all
/// is left unresolved so the proxy reports it instead of falling back.
///
/// `primary_hosts` lists the hostnames whose backend is the environment's
/// primary service (see `load_routes`). Only those are candidates: a Docker
/// Compose environment publishes one hostname per public service, all of
/// which carry the same environment and deployment, so choosing by hostname
/// order alone could hand `/api` to an admin or metrics service.
fn resolve_path_routes(
    rules: &[temps_entities::project_group_routes::Model],
    environments_by_project: &HashMap<i32, Vec<environments::Model>>,
    project_names: &HashMap<i32, String>,
    routes: &HashMap<String, RouteInfo>,
    primary_hosts: &HashSet<String>,
) -> HashMap<i32, Arc<[PathRoute]>> {
    use temps_entities::project_group_routes::target_environment;

    // Build a deterministic map from environment_id to the "best" currently
    // serving PRIMARY route for that environment. Preference (highest wins):
    //   1. Non-redirect + project set  (the typical service hostname)
    //   2. Non-redirect + no project
    //   3. Redirect route (a `www` → apex alias, used as last resort)
    // Within the same tier the smallest route host string is chosen so the
    // result is independent of HashMap iteration order. Hosts outside
    // `primary_hosts` (per-service Compose hostnames, custom domains) are
    // never considered, so the choice cannot flip to a secondary service.
    fn route_tier(r: &RouteInfo) -> u8 {
        match (r.redirect_to.is_none(), r.project.is_some()) {
            (true, true) => 0,  // non-redirect with project — best
            (true, false) => 1, // non-redirect without project
            _ => 2,             // redirect route
        }
    }
    let mut current_by_environment: HashMap<i32, (&RouteInfo, &str, u8)> = HashMap::new();
    for (host, route) in routes {
        if !primary_hosts.contains(host) {
            continue;
        }
        let (Some(env), Some(deployment)) = (&route.environment, &route.deployment) else {
            continue;
        };
        let serves = match &route.backend {
            BackendType::Upstream { backends, .. } => !backends.is_empty(),
            BackendType::StaticDir { .. } => true,
        };
        if serves && env.current_deployment_id == Some(deployment.id) {
            let tier = route_tier(route);
            let entry =
                current_by_environment
                    .entry(env.id)
                    .or_insert((route, host.as_str(), tier));
            // Replace if this candidate is better (lower tier) or, at the
            // same tier, lexicographically smaller host (deterministic).
            if tier < entry.2 || (tier == entry.2 && host.as_str() < entry.1) {
                *entry = (route, host.as_str(), tier);
            }
        }
    }
    let current_by_environment: HashMap<i32, &RouteInfo> = current_by_environment
        .into_iter()
        .map(|(env_id, (route, _, _))| (env_id, route))
        .collect();

    let none = Vec::new();
    let mut by_source: HashMap<i32, Vec<PathRoute>> = HashMap::new();
    for rule in rules {
        let targets = environments_by_project
            .get(&rule.target_project_id)
            .unwrap_or(&none);
        let target_service = project_names
            .get(&rule.target_project_id)
            .cloned()
            .unwrap_or_else(|| format!("project {}", rule.target_project_id));
        for source in environments_by_project
            .get(&rule.source_project_id)
            .unwrap_or(&none)
        {
            let target_env = target_environment(source, targets);
            let target = target_env
                .and_then(|env| current_by_environment.get(&env.id))
                .map(|route| (*route).clone());
            // When target is None, check whether it is specifically because the
            // matched environment is sleeping (scale-to-zero). The proxy can
            // then wake it on demand rather than returning 502 immediately.
            let sleeping_environment_id = if target.is_none() {
                target_env.filter(|env| env.sleeping).map(|env| env.id)
            } else {
                None
            };
            by_source.entry(source.id).or_default().push(PathRoute {
                prefix: rule.path_prefix.clone(),
                strip_prefix: rule.strip_prefix,
                target_service: target_service.clone(),
                target,
                sleeping_environment_id,
            });
        }
    }
    by_source
        .into_iter()
        .map(|(environment_id, mut rules)| {
            rules.sort_by_key(|rule| std::cmp::Reverse(rule.prefix.len()));
            (environment_id, Arc::from(rules))
        })
        .collect()
}

/// Every `tailnet_users` list, by address id (ADR 065 D6). Rows that do not
/// parse are dropped, so a bad row narrows a list and never widens it.
async fn load_tailnet_principals(
    db: &DatabaseConnection,
) -> Result<HashMap<String, Vec<temps_core::tailnet::TailnetPrincipal>>, sea_orm::DbErr> {
    let mut by_address: HashMap<String, Vec<temps_entities::address_tailnet_principals::Model>> =
        HashMap::new();
    for row in temps_entities::address_tailnet_principals::Entity::find()
        .all(db)
        .await?
    {
        by_address
            .entry(row.address_id.clone())
            .or_default()
            .push(row);
    }
    Ok(by_address
        .into_iter()
        .map(|(address_id, rows)| {
            let list = temps_entities::address_tailnet_principals::principals(&rows);
            (address_id, list)
        })
        .collect())
}
#[cfg(test)]
mod pinned_backend_tests {
    use super::*;

    fn backend(pinned: UpstreamAddresses) -> BackendType {
        BackendType::Upstream {
            backends: vec![BackendEntry {
                compose_service: None,
                node_id: None,
                state: Default::default(),
                tier: 0,
                capacity: None,
                check_health: false,
                address: "upstream.example.net:443".to_string(),
                container_id: None,
                container_name: None,
                direct: None,
                pinned: Some(Arc::new(PinnedUpstream::new(
                    "upstream.example.net",
                    443,
                    pinned,
                ))),
            }],
            round_robin_counter: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[test]
    fn a_pinned_backend_is_selected_at_its_checked_address_not_its_name() {
        let selection = backend(UpstreamAddresses::Allowed(vec!["8.8.8.8:443"
            .parse()
            .expect("address")]))
        .get_backend()
        .expect("upstream");
        assert_eq!(selection.address, "8.8.8.8:443");
        assert!(selection.refused.is_none());
    }

    /// A retry after a failed connect goes to another checked address when
    /// there is one, whatever the shared round-robin counter says.
    #[test]
    fn a_retry_skips_the_checked_address_that_just_failed() {
        let backend = backend(UpstreamAddresses::Allowed(vec![
            "8.8.8.8:443".parse().expect("address"),
            "8.8.4.4:443".parse().expect("address"),
        ]));
        let failed = vec!["8.8.8.8:443".to_string()];
        for _ in 0..4 {
            let selection = backend.get_backend_avoiding(&failed).expect("upstream");
            assert_eq!(selection.address, "8.8.4.4:443");
        }
        // With every address failed, the normal choice is still made.
        let all = vec!["8.8.8.8:443".to_string(), "8.8.4.4:443".to_string()];
        let selection = backend.get_backend_avoiding(&all).expect("upstream");
        assert!(all.contains(&selection.address));
    }

    #[test]
    fn a_pinned_backend_without_an_allowed_address_is_refused() {
        for state in [
            UpstreamAddresses::Pending,
            UpstreamAddresses::Refused("resolves to 127.0.0.1".to_string()),
        ] {
            let selection = backend(state).get_backend().expect("upstream");
            assert!(selection.refused.is_some(), "{selection:?}");
        }
    }
}

#[cfg(test)]
mod backend_avoiding_tests {
    use super::*;

    fn two_replicas() -> BackendType {
        let entry = |address: &str| BackendEntry {
            compose_service: None,
            node_id: None,
            state: Default::default(),
            tier: 0,
            capacity: None,
            check_health: false,
            direct: None,
            pinned: None,
            address: address.to_string(),
            container_id: None,
            container_name: None,
        };
        BackendType::Upstream {
            backends: vec![entry("10.0.0.1:80"), entry("10.0.0.2:80")],
            round_robin_counter: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn address(selection: Option<BackendSelection>) -> String {
        selection.unwrap().address
    }

    /// Why a retry can't just ask for the next backend: other requests advance
    /// the shared counter between a request's first attempt and its retry.
    #[test]
    fn plain_round_robin_can_hand_a_retry_the_same_dead_replica() {
        let backend = two_replicas();
        let dead = address(backend.get_backend());
        // One other request in between.
        backend.get_backend();
        assert_eq!(address(backend.get_backend()), dead);
    }

    #[test]
    fn a_retry_gets_the_healthy_replica_whatever_other_traffic_does() {
        let backend = two_replicas();
        let dead = "10.0.0.2:80".to_string();
        for _ in 0..20 {
            let selected = address(backend.get_backend_avoiding(std::slice::from_ref(&dead)));
            assert_eq!(selected, "10.0.0.1:80");
            // Other requests advance the counter between retries.
            backend.get_backend();
        }
    }

    #[test]
    fn with_every_replica_failed_it_still_answers_with_one() {
        let backend = two_replicas();
        let failed = ["10.0.0.1:80".to_string(), "10.0.0.2:80".to_string()];
        assert!(failed.contains(&address(backend.get_backend_avoiding(&failed))));
    }

    #[test]
    fn without_failures_it_stays_round_robin() {
        let backend = two_replicas();
        let first = address(backend.get_backend());
        let second = address(backend.get_backend());
        assert_ne!(first, second);
    }

    fn one_replica_with_direct_dial(slot: Arc<crate::direct_dial::DirectDial>) -> BackendType {
        BackendType::Upstream {
            backends: vec![BackendEntry {
                compose_service: None,
                node_id: None,
                state: Default::default(),
                tier: 0,
                capacity: None,
                check_health: false,
                direct: Some(DirectBackend {
                    slot,
                    published: "127.0.0.1:32768".parse().unwrap(),
                }),
                pinned: None,
                address: "127.0.0.1:32768".to_string(),
                container_id: Some("aaaaaaaaaaaa".to_string()),
                container_name: Some("web-1".to_string()),
            }],
            round_robin_counter: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[test]
    fn a_verified_direct_address_is_dialled_instead_of_the_published_port() {
        let slot = Arc::new(crate::direct_dial::DirectDial::default());
        let backend = one_replica_with_direct_dial(slot.clone());

        let selection = backend.get_backend().unwrap();
        assert_eq!(selection.address, "127.0.0.1:32768", "nothing verified yet");
        assert!(selection.direct.is_none());

        slot.set("172.17.0.2:3000".parse().unwrap());
        let selection = backend.get_backend().unwrap();
        assert_eq!(selection.address, "172.17.0.2:3000");
        assert_eq!(selection.container_id.as_deref(), Some("aaaaaaaaaaaa"));
        let direct = selection.direct.expect("marked as a direct dial");
        assert_eq!(direct.address().to_string(), "172.17.0.2:3000");
    }

    #[test]
    fn a_failed_direct_address_falls_back_to_the_same_replicas_published_port() {
        let slot = Arc::new(crate::direct_dial::DirectDial::default());
        slot.set("172.17.0.2:3000".parse().unwrap());
        let backend = one_replica_with_direct_dial(slot.clone());

        // The retry after a failed connect avoids the direct address...
        let failed = ["172.17.0.2:3000".to_string()];
        let retry = backend.get_backend_avoiding(&failed).unwrap();
        assert_eq!(retry.address, "127.0.0.1:32768");
        assert!(retry.direct.is_none());

        // ...and the failure clears the slot, so later requests do too.
        backend
            .get_backend()
            .unwrap()
            .direct
            .expect("still verified")
            .connect_failed();
        assert_eq!(backend.get_backend().unwrap().address, "127.0.0.1:32768");
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn active_probe_reload_applies_new_path_and_shorter_interval() {
        use crate::replica_policy::{Probe, ReplicaState};
        use temps_entities::deployment_config::{ActiveHealthCheck, LoadBalancingConfig};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(3);
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 1024];
                let n = socket.read(&mut request).await.unwrap();
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                tx.send(String::from_utf8_lossy(&request[..n]).into_owned())
                    .await
                    .unwrap();
            }
        });
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let table = Arc::new(CachedPeerTable::new(Arc::new(db)));
        let state = Arc::new(ReplicaState::default());
        let make_probe = |path: &str, interval| Probe {
            state: state.clone(),
            url: format!("http://{address}{path}"),
            config: LoadBalancingConfig {
                health_check: ActiveHealthCheck {
                    enabled: true,
                    interval_seconds: interval,
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        table.route_snapshot.store(Arc::new(RouteTableSnapshot {
            active_probes: Arc::new(vec![make_probe("/first", 3600)]),
            ..Default::default()
        }));
        let checker = tokio::spawn(table.clone().run_active_probes());
        let first = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(first.starts_with("GET /first "));
        table.route_snapshot.store(Arc::new(RouteTableSnapshot {
            active_probes: Arc::new(vec![make_probe("/second", 3600)]),
            ..Default::default()
        }));
        let second = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(second.starts_with("GET /second "));
        table.route_snapshot.store(Arc::new(RouteTableSnapshot {
            active_probes: Arc::new(vec![make_probe("/second", 1)]),
            ..Default::default()
        }));
        let third = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(third.starts_with("GET /second "));
        checker.abort();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn active_probes_do_not_wait_for_an_unrelated_slow_replica() {
        use crate::replica_policy::{Probe, ReplicaState};
        use temps_entities::deployment_config::{ActiveHealthCheck, LoadBalancingConfig};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fast = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let make_probe = |address| Probe {
            state: Arc::new(ReplicaState::default()),
            url: format!("http://{address}/health"),
            config: LoadBalancingConfig {
                health_check: ActiveHealthCheck {
                    enabled: true,
                    interval_seconds: 1,
                    timeout_seconds: 60,
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        let probes = vec![
            make_probe(slow.local_addr().unwrap()),
            make_probe(fast.local_addr().unwrap()),
        ];
        let slow_server = tokio::spawn(async move {
            let (_socket, _) = slow.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let fast_server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = fast.accept().await.unwrap();
                let mut request = [0; 1024];
                assert!(socket.read(&mut request).await.unwrap() > 0);
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                tx.send(()).await.unwrap();
            }
        });
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let table = Arc::new(CachedPeerTable::new(Arc::new(db)));
        table.route_snapshot.store(Arc::new(RouteTableSnapshot {
            active_probes: Arc::new(probes),
            ..Default::default()
        }));
        let checker = tokio::spawn(table.run_active_probes());
        let completed = tokio::time::timeout(std::time::Duration::from_secs(4), async {
            assert!(rx.recv().await.is_some());
            assert!(rx.recv().await.is_some());
        })
        .await;
        checker.abort();
        slow_server.abort();
        fast_server.abort();
        assert!(
            completed.is_ok(),
            "a slow replica blocked another replica's next probe"
        );
    }

    use super::*;

    fn snapshot_test_route() -> RouteInfo {
        RouteInfo {
            backend: BackendType::StaticDir {
                path: "/tmp/test-route".to_string(),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        }
    }

    #[test]
    fn route_and_ownership_indexes_publish_as_one_generation() {
        let table = Arc::new(CachedPeerTable::new(Arc::new(
            sea_orm::DatabaseConnection::Disconnected,
        )));
        let writer = Arc::clone(&table);
        let handle = std::thread::spawn(move || {
            for generation in 0..2_000 {
                let host = if generation % 2 == 0 {
                    "blue.example.com"
                } else {
                    "green.example.com"
                };
                let mut snapshot = RouteTableSnapshot::default();
                snapshot
                    .legacy
                    .exact
                    .insert(host.to_string(), snapshot_test_route());
                snapshot.ownership.exact.insert(host.to_string());
                writer.route_snapshot.store(Arc::new(snapshot));
            }
        });

        for _ in 0..10_000 {
            let snapshot = table.route_snapshot.load();
            for host in ["blue.example.com", "green.example.com"] {
                assert_eq!(
                    snapshot.legacy.exact.contains_key(host),
                    snapshot.ownership.owns(host),
                    "one atomic snapshot must never mix route and ownership generations"
                );
            }
        }
        handle.join().expect("snapshot writer thread panicked");
    }

    mod path_routes {
        use super::*;
        use temps_entities::project_group_routes;

        fn env(id: i32, project_id: i32, slug: &str, current: Option<i32>) -> environments::Model {
            let mut env: environments::Model = serde_json::from_value(serde_json::json!({
                "id": id, "name": slug, "slug": slug, "subdomain": slug,
                "last_deployment": null, "host": "", "upstreams": [],
                "created_at": "2026-09-28T00:00:00Z", "updated_at": "2026-09-28T00:00:00Z",
                "project_id": project_id, "current_deployment_id": null, "branch": null,
                "deleted_at": null, "deployment_config": null, "is_preview": false,
                "protected": false, "sleeping": false, "attack_mode": null,
                "force_https": null, "last_activity_at": null,
                "shield_mode": null, "shield_exempt_paths": []
            }))
            .expect("environment fixture");
            env.current_deployment_id = current;
            env
        }

        fn deployment(id: i32, project_id: i32, environment_id: i32) -> deployments::Model {
            deployments::Model {
                id,
                project_id,
                environment_id,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                slug: format!("d{id}"),
                state: "deployed".to_string(),
                metadata: None,
                deploying_at: None,
                ready_at: None,
                started_at: None,
                finished_at: None,
                context_vars: None,
                branch_ref: None,
                tag_ref: None,
                commit_sha: None,
                commit_message: None,
                commit_author: None,
                commit_json: None,
                cancelled_reason: None,
                static_dir_location: None,
                screenshot_location: None,
                image_name: None,
                deployment_config: None,
                promoted_from_deployment_id: None,
                upload_request_id: None,
                docker_socket_mounted: false,
                runs_as_root: false,
                image_user: None,
                resolved_image: None,
            }
        }

        fn route(env: &environments::Model, deployment_id: i32, address: &str) -> RouteInfo {
            RouteInfo {
                backend: BackendType::Upstream {
                    backends: vec![BackendEntry {
                        compose_service: None,
                        node_id: None,
                        state: Default::default(),
                        tier: 0,
                        capacity: None,
                        check_health: false,
                        direct: None,
                        pinned: None,
                        address: address.to_string(),
                        container_id: None,
                        container_name: None,
                    }],
                    round_robin_counter: Arc::new(AtomicUsize::new(0)),
                },
                redirect_to: None,
                status_code: None,
                project: None,
                environment: Some(Arc::new(env.clone())),
                deployment: Some(Arc::new(deployment(deployment_id, env.project_id, env.id))),
                cert_eligible: true,
            }
        }

        /// Treat every fixture host as a primary route, as plain
        /// (non-Compose) environments are in `load_routes`.
        fn hosts_of(routes: &HashMap<String, RouteInfo>) -> HashSet<String> {
            routes.keys().cloned().collect()
        }

        fn rule(id: i32, source: i32, target: i32, prefix: &str) -> project_group_routes::Model {
            project_group_routes::Model {
                id,
                group_id: 1,
                source_project_id: source,
                target_project_id: target,
                path_prefix: prefix.to_string(),
                strip_prefix: false,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }
        }

        /// frontend (project 1, env 10) and backend (project 2, env 20 at
        /// deployment 200, which also has an old deployment 199 still up).
        fn fixture() -> (
            HashMap<i32, Vec<environments::Model>>,
            HashMap<String, RouteInfo>,
        ) {
            let frontend = env(10, 1, "production", Some(100));
            let backend = env(20, 2, "production", Some(200));
            let mut routes = HashMap::new();
            routes.insert(
                "web.example.com".to_string(),
                route(&frontend, 100, "10.0.0.1:3000"),
            );
            routes.insert(
                "api-old.example.com".to_string(),
                route(&backend, 199, "10.0.0.9:8080"),
            );
            routes.insert(
                "api.example.com".to_string(),
                route(&backend, 200, "10.0.0.2:8080"),
            );
            let mut envs = HashMap::new();
            envs.insert(1, vec![frontend]);
            envs.insert(2, vec![backend]);
            (envs, routes)
        }

        fn table_with(
            routes: HashMap<String, RouteInfo>,
            path_routes: HashMap<i32, Arc<[PathRoute]>>,
        ) -> CachedPeerTable {
            let table = CachedPeerTable::new(Arc::new(sea_orm::DatabaseConnection::Disconnected));
            let mut snapshot = RouteTableSnapshot::default();
            snapshot.legacy.exact = routes;
            snapshot.path_routes = path_routes;
            table.route_snapshot.store(Arc::new(snapshot));
            table
        }

        #[test]
        fn targets_follow_the_current_deployment() {
            let (envs, routes) = fixture();
            let names = HashMap::from([(2, "backend".to_string())]);
            let resolved = resolve_path_routes(
                &[rule(1, 1, 2, "/api")],
                &envs,
                &names,
                &routes,
                &hosts_of(&routes),
            );
            let path_route = &resolved[&10][0];
            assert_eq!(path_route.target_service, "backend");
            let target = path_route.target.as_ref().expect("backend is deployed");
            assert_eq!(target.get_backend_addr(), "10.0.0.2:8080");
        }

        #[test]
        fn undeployed_target_stays_unresolved() {
            // Nothing deployed: the backend environment has no routes at all.
            let (mut envs, mut routes) = fixture();
            envs.insert(2, vec![env(20, 2, "production", None)]);
            routes.retain(|host, _| host == "web.example.com");
            let resolved = resolve_path_routes(
                &[rule(1, 1, 2, "/api")],
                &envs,
                &HashMap::new(),
                &routes,
                &hosts_of(&routes),
            );
            assert!(resolved[&10][0].target.is_none());
            assert_eq!(resolved[&10][0].target_service, "project 2");
            // Not deployed is not asleep: nothing for the proxy to wake.
            assert_eq!(resolved[&10][0].sleeping_environment_id, None);
        }

        #[test]
        fn sleeping_target_is_marked_for_wake_up() {
            // Scale-to-zero: the backend environment is asleep, so it has no
            // routes, and the proxy must be told which environment to wake.
            let (mut envs, mut routes) = fixture();
            let mut backend = env(20, 2, "production", Some(200));
            backend.sleeping = true;
            envs.insert(2, vec![backend]);
            routes.retain(|host, _| host == "web.example.com");
            let resolved = resolve_path_routes(
                &[rule(1, 1, 2, "/api")],
                &envs,
                &HashMap::new(),
                &routes,
                &hosts_of(&routes),
            );
            assert!(resolved[&10][0].target.is_none());
            assert_eq!(resolved[&10][0].sleeping_environment_id, Some(20));
        }

        #[test]
        fn longest_prefix_wins_and_segments_match_whole() {
            let (envs, routes) = fixture();
            let rules = [rule(1, 1, 2, "/api"), rule(2, 1, 2, "/api/v2/admin")];
            let resolved =
                resolve_path_routes(&rules, &envs, &HashMap::new(), &routes, &hosts_of(&routes));
            let table = table_with(routes, resolved);

            let matched = table.match_path_route("web.example.com", "/api/v2/admin/users");
            assert_eq!(matched.map(|r| r.prefix), Some("/api/v2/admin".to_string()));
            let matched = table.match_path_route("web.example.com", "/api/users");
            assert_eq!(matched.map(|r| r.prefix), Some("/api".to_string()));
            assert!(table
                .match_path_route("web.example.com", "/apiary")
                .is_none());
            assert!(table.match_path_route("web.example.com", "/").is_none());
            // Rules belong to the source's hostnames only.
            assert!(table
                .match_path_route("api.example.com", "/api/users")
                .is_none());
            // Platform paths are never handed to a service.
            assert!(table
                .match_path_route("web.example.com", "/api/_temps/event")
                .is_none());
        }

        #[test]
        fn stripping_rewrites_only_the_prefix() {
            let path_route = PathRoute {
                prefix: "/api".to_string(),
                strip_prefix: true,
                target_service: "backend".to_string(),
                target: None,
                sleeping_environment_id: None,
            };
            assert_eq!(
                path_route.upstream_path("/api/users?page=2"),
                "/users?page=2"
            );
            assert_eq!(path_route.upstream_path("/api"), "/");
        }

        /// Build a RouteInfo with the given redirect/address knobs but
        /// identical deployment/environment for tier comparison testing.
        fn route_with_redirect(
            env_model: &environments::Model,
            deployment_id: i32,
            address: &str,
            redirect_to: Option<&str>,
        ) -> RouteInfo {
            RouteInfo {
                backend: BackendType::Upstream {
                    backends: vec![BackendEntry {
                        compose_service: None,
                        node_id: None,
                        state: Default::default(),
                        tier: 0,
                        capacity: None,
                        check_health: false,
                        direct: None,
                        pinned: None,
                        address: address.to_string(),
                        container_id: None,
                        container_name: None,
                    }],
                    round_robin_counter: Arc::new(AtomicUsize::new(0)),
                },
                redirect_to: redirect_to.map(str::to_string),
                status_code: None,
                project: None,
                environment: Some(Arc::new(env_model.clone())),
                deployment: Some(Arc::new(deployment(
                    deployment_id,
                    env_model.project_id,
                    env_model.id,
                ))),
                cert_eligible: true,
            }
        }

        /// When two routes serve the same environment — one a redirect alias
        /// (tier 2) and one a non-redirect route (tier 1) — `resolve_path_routes`
        /// must prefer the non-redirect regardless of HashMap iteration order.
        #[test]
        fn prefers_non_redirect_over_redirect_route() {
            let backend = env(20, 2, "production", Some(200));
            let frontend = env(10, 1, "production", Some(100));

            let mut routes = HashMap::new();
            routes.insert(
                "web.example.com".to_string(),
                route_with_redirect(&frontend, 100, "10.0.0.1:3000", None),
            );
            // Two routes for the backend env: one redirect, one direct.
            routes.insert(
                "www.example.com".to_string(),
                route_with_redirect(
                    &backend,
                    200,
                    "10.0.0.2:8080",
                    Some("https://api.example.com"),
                ),
            );
            routes.insert(
                "api.example.com".to_string(),
                route_with_redirect(&backend, 200, "10.0.0.2:8080", None),
            );

            let mut envs = HashMap::new();
            envs.insert(1, vec![frontend]);
            envs.insert(2, vec![backend]);

            let names = HashMap::from([(2, "backend".to_string())]);
            let resolved = resolve_path_routes(
                &[rule(1, 1, 2, "/api")],
                &envs,
                &names,
                &routes,
                &hosts_of(&routes),
            );
            let path_route = &resolved[&10][0];
            // Must resolve — the non-redirect route wins.
            let target = path_route.target.as_ref().expect("backend is deployed");
            assert_eq!(target.get_backend_addr(), "10.0.0.2:8080");
            assert_eq!(path_route.sleeping_environment_id, None);
        }

        /// When two non-redirect routes for the same environment are present,
        /// the lexicographically smaller hostname wins, making the result
        /// stable across HashMap iteration orders.
        #[test]
        fn lex_tie_breaking_produces_stable_result() {
            let backend = env(20, 2, "production", Some(200));
            let frontend = env(10, 1, "production", Some(100));

            let mut routes = HashMap::new();
            routes.insert(
                "web.example.com".to_string(),
                route_with_redirect(&frontend, 100, "10.0.0.1:3000", None),
            );
            // Two equally-ranked (tier 1) routes; "a-api" < "z-api".
            routes.insert(
                "z-api.example.com".to_string(),
                route_with_redirect(&backend, 200, "10.0.0.2:8080", None),
            );
            routes.insert(
                "a-api.example.com".to_string(),
                route_with_redirect(&backend, 200, "10.0.0.9:9090", None),
            );

            let mut envs = HashMap::new();
            envs.insert(1, vec![frontend]);
            envs.insert(2, vec![backend]);

            let names = HashMap::from([(2, "backend".to_string())]);
            // Run twice; HashMap iteration order is random across runs.
            let r1 = resolve_path_routes(
                &[rule(1, 1, 2, "/api")],
                &envs,
                &names,
                &routes,
                &hosts_of(&routes),
            );
            let r2 = resolve_path_routes(
                &[rule(1, 1, 2, "/api")],
                &envs,
                &names,
                &routes,
                &hosts_of(&routes),
            );
            let addr1 = r1[&10][0]
                .target
                .as_ref()
                .map(|t| t.get_backend_addr())
                .unwrap_or_default();
            let addr2 = r2[&10][0]
                .target
                .as_ref()
                .map(|t| t.get_backend_addr())
                .unwrap_or_default();
            assert_eq!(addr1, addr2, "lex tie-breaking must be stable across runs");
            // "a-api" < "z-api", so "a-api"'s address wins.
            assert_eq!(addr1, "10.0.0.9:9090");
        }

        /// A Compose target publishes one hostname per public service, all
        /// with the same environment and deployment. A secondary service
        /// whose hostname sorts BEFORE the primary's (and a custom domain
        /// pinned to another service) must never receive the path route.
        #[test]
        fn secondary_service_hostname_never_wins_over_primary() {
            let backend = env(20, 2, "production", Some(200));
            let frontend = env(10, 1, "production", Some(100));

            let mut routes = HashMap::new();
            routes.insert(
                "web.example.com".to_string(),
                route_with_redirect(&frontend, 100, "10.0.0.1:3000", None),
            );
            // Primary service: the environment hostname.
            routes.insert(
                "prod.example.com".to_string(),
                route_with_redirect(&backend, 200, "10.0.0.2:8080", None),
            );
            // Secondary services whose hostnames sort before the primary's.
            routes.insert(
                "admin--prod.example.com".to_string(),
                route_with_redirect(&backend, 200, "10.0.0.3:9000", None),
            );
            routes.insert(
                "a-custom.example.com".to_string(),
                route_with_redirect(&backend, 200, "10.0.0.4:9100", None),
            );
            let primary_hosts = HashSet::from([
                "web.example.com".to_string(),
                "prod.example.com".to_string(),
            ]);

            let mut envs = HashMap::new();
            envs.insert(1, vec![frontend]);
            envs.insert(2, vec![backend]);
            let names = HashMap::from([(2, "backend".to_string())]);

            // HashMap iteration order is not fixed; resolve repeatedly.
            for _ in 0..16 {
                let resolved = resolve_path_routes(
                    &[rule(1, 1, 2, "/api")],
                    &envs,
                    &names,
                    &routes,
                    &primary_hosts,
                );
                let target = resolved[&10][0]
                    .target
                    .as_ref()
                    .expect("primary service is deployed");
                assert_eq!(target.get_backend_addr(), "10.0.0.2:8080");
            }
        }

        /// When the primary service has no live route (its containers are
        /// down) but a secondary service does, the path route must stay
        /// unresolved rather than fall through to the secondary service.
        #[test]
        fn missing_primary_does_not_fall_back_to_a_secondary_service() {
            let backend = env(20, 2, "production", Some(200));
            let frontend = env(10, 1, "production", Some(100));

            let mut routes = HashMap::new();
            routes.insert(
                "web.example.com".to_string(),
                route_with_redirect(&frontend, 100, "10.0.0.1:3000", None),
            );
            routes.insert(
                "admin--prod.example.com".to_string(),
                route_with_redirect(&backend, 200, "10.0.0.3:9000", None),
            );
            let primary_hosts = HashSet::from(["web.example.com".to_string()]);

            let mut envs = HashMap::new();
            envs.insert(1, vec![frontend]);
            envs.insert(2, vec![backend]);

            let resolved = resolve_path_routes(
                &[rule(1, 1, 2, "/api")],
                &envs,
                &HashMap::new(),
                &routes,
                &primary_hosts,
            );
            assert!(resolved[&10][0].target.is_none());
        }

        fn project(id: i32) -> Arc<projects::Model> {
            let now = chrono::Utc::now();
            Arc::new(projects::Model {
                id,
                name: format!("project-{id}"),
                repo_name: format!("project-{id}"),
                repo_owner: "test".to_string(),
                directory: String::new(),
                pull_only_root_directory: false,
                main_branch: "main".to_string(),
                preset: temps_entities::preset::Preset::NextJs,
                preset_config: None,
                deployment_config: None,
                created_at: now,
                updated_at: now,
                slug: format!("project-{id}"),
                is_deleted: false,
                deleted_at: None,
                last_deployment: None,
                is_public_repo: false,
                git_url: None,
                git_provider_connection_id: None,
                attack_mode: false,
                shield_mode: "log".to_string(),
                ai_alert_summaries_enabled: None,
                ai_debug_chat_enabled: None,
                ai_write_actions_enabled: false,
                error_source_context_enabled: false,
                vulnerability_scanning_enabled: false,
                error_source_root: None,
                enable_preview_environments: false,
                preview_envs_on_demand: false,
                preview_envs_idle_timeout_seconds: 300,
                preview_envs_wake_timeout_seconds: 30,
                source_type: Default::default(),
                project_type: temps_entities::types::ProjectType::Server,
                allow_alternate_sources: None,
                hosting: Default::default(),
                template_slug: None,
                service_template: None,
                gitlab_webhook_id: None,
                gitlab_webhook_signing_token: None,
                gitea_webhook_signing_token: None,
                github_webhook_id: None,
                github_webhook_signing_token: None,
                bitbucket_webhook_token: None,
                bitbucket_webhook_hook_id: None,
                generic_webhook_token: None,
                cross_project_trace_sharing: false,
                serves_own_temps_api: false,
                ai_api_traffic_summary_enabled: None,
                image_retention_hours: None,
                cloud_telemetry_fidelity: Default::default(),
                cloud_telemetry_attribute_allowlist: Vec::new(),
                cloud_telemetry_write_mode: Default::default(),
                cloud_analytics_write_mode: Default::default(),
                analytics_identity_mode: Default::default(),
                instantiation_token: None,
                log_ingest_lines_per_sec: None,
                log_ingest_kib_per_sec: None,
                allowed_capabilities: Vec::new(),
                read_only_root_paths: None,
                refuse_root_images: false,
                identical_build_mode: Default::default(),
                identical_build_scope: Default::default(),
            })
        }

        /// ADR 066, D10: an environment that acts on verdicts stays on the
        /// control plane unless the worker runs Shield; `log` goes anywhere.
        #[test]
        fn shield_modes_pin_routes_only_for_workers_without_shield() {
            let with_mode = |id: i32, project_mode: &str, env_attack: Option<bool>| {
                let mut environment = env(id, id, "production", Some(id * 10));
                environment.attack_mode = env_attack;
                let mut route = route(&environment, id * 10, "10.0.0.1:3000");
                let mut owner = (*project(id)).clone();
                owner.shield_mode = project_mode.to_string();
                route.project = Some(Arc::new(owner));
                route
            };
            let routes = HashMap::from([
                ("log.example.com".to_string(), with_mode(1, "log", None)),
                (
                    "selective.example.com".to_string(),
                    with_mode(2, "selective", None),
                ),
                // `attack_mode` still means attack, whatever the mode says.
                (
                    "attack.example.com".to_string(),
                    with_mode(3, "log", Some(true)),
                ),
            ]);
            let table = table_with(routes, HashMap::new());
            let hosts = |pinning| {
                let mut hosts: Vec<String> = table
                    .snapshot_worker_public_routes(pinning)
                    .into_iter()
                    .map(|(host, _)| host)
                    .collect();
                hosts.sort();
                hosts
            };
            assert_eq!(hosts(ShieldPinning::Enforcing), ["log.example.com"]);
            assert_eq!(
                hosts(ShieldPinning::None),
                [
                    "attack.example.com",
                    "log.example.com",
                    "selective.example.com"
                ]
            );
            assert_eq!(
                route_shield_mode(&table.get_route("attack.example.com").unwrap()),
                temps_shield::ShieldMode::Attack
            );
            assert!(ShieldPinning::Attack.allows(temps_shield::ShieldMode::Selective));
            assert!(!ShieldPinning::Attack.allows(temps_shield::ShieldMode::Attack));
        }

        /// Worker public ingress carries no path rules, so a source
        /// environment's hosts must stay on control-plane ingress while
        /// unrelated hosts (including the rule's target) are still exported.
        #[test]
        fn worker_public_routes_exclude_hosts_with_path_routes() {
            let frontend = env(10, 1, "production", Some(100));
            let backend = env(20, 2, "production", Some(200));
            let mut web = route(&frontend, 100, "10.0.0.1:3000");
            web.project = Some(project(1));
            let mut api = route(&backend, 200, "10.0.0.2:8080");
            api.project = Some(project(2));

            let routes = HashMap::from([
                ("web.example.com".to_string(), web),
                ("api.example.com".to_string(), api),
            ]);

            // Without path rules both hosts are exported.
            let table = table_with(routes.clone(), HashMap::new());
            let mut hosts: Vec<String> = table
                .snapshot_worker_public_routes(ShieldPinning::Enforcing)
                .into_iter()
                .map(|(host, _)| host)
                .collect();
            hosts.sort();
            assert_eq!(hosts, vec!["api.example.com", "web.example.com"]);

            // With a path route on the frontend its host stays on the
            // control plane; the backend host is unaffected.
            let (envs, fixture_routes) = fixture();
            let resolved = resolve_path_routes(
                &[rule(1, 1, 2, "/api")],
                &envs,
                &HashMap::new(),
                &fixture_routes,
                &hosts_of(&fixture_routes),
            );
            let table = table_with(routes, resolved);
            let hosts: Vec<String> = table
                .snapshot_worker_public_routes(ShieldPinning::Enforcing)
                .into_iter()
                .map(|(host, _)| host)
                .collect();
            assert_eq!(hosts, vec!["api.example.com"]);
        }

        /// ADR 065 D6: only `private` is served to a range. `signed_in` before
        /// phase 4, or a value a newer version wrote, admits nobody, so a
        /// rolled-back control plane never serves it to a whole network.
        #[test]
        fn only_a_private_audience_is_served_to_its_range() {
            let bounded = |audience: &str| {
                private_address(
                    audience,
                    "custom:7".into(),
                    Some("100.64.0.0/10".into()),
                    Some(3),
                    Some("100.101.102.103".into()),
                    Some("listener"),
                )
            };
            let private = bounded(temps_entities::audience::PRIVATE);
            assert_eq!(private.range.as_deref(), Some("100.64.0.0/10"));
            assert_eq!(private.node_id, Some(3));
            assert!(private.on_listener());
            assert_eq!(private.principals, None, "`private` never reads identity");
            // ADR 065 D6: `tailnet_users` is bounded the same way, and
            // admits nobody until its list is filled in.
            let users = bounded(temps_entities::audience::TAILNET_USERS);
            assert_eq!(users.range.as_deref(), Some("100.64.0.0/10"));
            assert_eq!(users.principals, Some(Vec::new()));
            for audience in [temps_entities::audience::SIGNED_IN, "tailnet-users", ""] {
                let nobody = bounded(audience);
                assert_eq!(nobody.address_id, "custom:7", "{audience}");
                assert_eq!(nobody.range, None, "{audience}");
                assert_eq!(nobody.node_id, None, "{audience}");
                assert_eq!(nobody.listener, None, "{audience}");
            }
        }

        /// ADR 065 D1: a private row says how it is served. Without a way in,
        /// or with one this version does not know, it is served by nobody,
        /// and only a `listener` address reaches the phase 2 listener.
        #[test]
        fn a_private_address_is_served_only_by_its_way_in() {
            let with_via = |via: Option<&str>| {
                private_address(
                    temps_entities::audience::PRIVATE,
                    "custom:7".into(),
                    Some("100.64.0.0/10".into()),
                    Some(3),
                    Some("100.101.102.103".into()),
                    via,
                )
            };
            for via in [None, Some(""), Some("tailscale_funnel")] {
                let nobody = with_via(via);
                assert_eq!(nobody.node_id, None, "{via:?}");
                assert!(!nobody.on_listener() && !nobody.on_tailscale(), "{via:?}");
            }
            let serve = with_via(Some("tailscale_serve"));
            assert_eq!(serve.node_id, Some(3));
            assert!(serve.on_tailscale() && !serve.on_listener());
            assert!(with_via(Some("tailscale_service")).on_tailscale());
        }

        /// ADR 064 D5: a private address is served by nobody but the private
        /// listener of the worker recorded for it. This proxy, wildcard
        /// routes, public worker routes (and so tunnels) never answer it.
        #[test]
        fn a_private_address_is_never_a_public_route() {
            let production = env(10, 1, "production", Some(100));
            let mut web = route(&production, 100, "10.0.0.1:3000");
            web.project = Some(project(1));
            let mut routes = HashMap::from([
                ("app.internal.example.com".to_string(), web.clone()),
                ("www.example.com".to_string(), web.clone()),
                ("*.internal.example.com".to_string(), web.clone()),
            ]);
            let mut sleeping = vec![SleepingEnvironmentEntry {
                domain: "app.internal.example.com".into(),
                environment_id: 10,
                project_id: 1,
                deployment_id: 100,
                wake_timeout_seconds: 30,
            }];
            let address = PrivateAddress {
                address_id: "custom:7".into(),
                range: Some("100.64.0.0/10".into()),
                node_id: Some(3),
                listener: Some("100.101.102.103".into()),
                via: Some("listener".into()),
                principals: None,
            };
            let (private, private_hosts) = withdraw_private_addresses(
                HashMap::from([("app.internal.example.com".to_string(), address.clone())]),
                &mut routes,
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut sleeping,
            );
            assert!(
                sleeping.is_empty(),
                "a private address is never woken by this proxy"
            );
            let table = table_with(routes, HashMap::new());
            let mut snapshot = (*table.route_snapshot.load_full()).clone();
            let mut wildcards = WildcardMatcher::new();
            wildcards.insert("*.internal.example.com", web.clone());
            snapshot.legacy.wildcards = wildcards;
            snapshot.legacy.private_hosts = private_hosts;
            snapshot.private = private;
            table.route_snapshot.store(Arc::new(snapshot));

            // Not served here, not even through the wildcard that covers it.
            assert!(table.get_route("app.internal.example.com").is_none());
            assert!(table
                .get_route_by_host("app.internal.example.com")
                .is_none());
            assert!(table
                .resolve_route_for_sni("app.internal.example.com")
                .is_none());
            assert!(table.get_route("www.example.com").is_some());
            assert!(table.is_private_hostname("App.Internal.Example.com."));
            // Never a public worker route, so never published by a tunnel.
            let public: Vec<String> = table
                .snapshot_worker_public_routes(ShieldPinning::Enforcing)
                .into_iter()
                .map(|(host, _)| host)
                .collect();
            assert!(!public.contains(&"app.internal.example.com".to_string()));
            assert!(public.contains(&"www.example.com".to_string()));
            assert!(!table
                .public_hostnames()
                .contains(&"app.internal.example.com".to_string()));
            // Only the worker recorded for it gets it, with its range.
            let mine = table.snapshot_worker_private_routes(3);
            assert_eq!(mine.len(), 1);
            assert_eq!(mine[0].0, "app.internal.example.com");
            assert_eq!(mine[0].1.address, address);
            assert!(mine[0].2);
            assert!(table.snapshot_worker_private_routes(4).is_empty());

            // What the worker's snapshot carries: the range and listener, and
            // nothing when a policy only the control plane enforces is on,
            // the range is not one private block, or the backend is not on
            // a registered worker.
            let worker: std::net::IpAddr = "10.0.0.1".parse().unwrap();
            let policy = |blocking: &[&str]| crate::route_sync::WorkerRoutePolicy {
                blocking_policies: blocking.iter().map(|b| b.to_string()).collect(),
                project_policies: HashMap::new(),
                registered_worker_addresses: HashSet::from([worker]),
            };
            let (entries, held) = crate::route_sync::worker_private_routes(&table, &policy(&[]), 3);
            assert!(held.is_empty(), "{held:?}");
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].address_id, "custom:7");
            assert_eq!(entries[0].range, "100.64.0.0/10");
            assert_eq!(entries[0].listener, "100.101.102.103");
            let (entries, held) = crate::route_sync::worker_private_routes(
                &table,
                &policy(&["project IP access rules are configured"]),
                3,
            );
            assert!(entries.is_empty());
            assert!(
                held[0].contains("only the control plane enforces"),
                "{held:?}"
            );
            // A worker on Tailscale admits both of its default ranges, stored
            // as one list: the route is served with the list, not held back.
            let mut snapshot = (*table.route_snapshot.load_full()).clone();
            if let Some(entry) = snapshot.private.get_mut("app.internal.example.com") {
                entry.address.range = Some("100.64.0.0/10,fd7a:115c:a1e0::/48".into());
            }
            table.route_snapshot.store(Arc::new(snapshot));
            let (entries, held) = crate::route_sync::worker_private_routes(&table, &policy(&[]), 3);
            assert!(held.is_empty(), "{held:?}");
            assert_eq!(entries[0].range, "100.64.0.0/10,fd7a:115c:a1e0::/48");
            // One public range in the list holds the route back.
            let mut snapshot = (*table.route_snapshot.load_full()).clone();
            if let Some(entry) = snapshot.private.get_mut("app.internal.example.com") {
                entry.address.range = Some("100.64.0.0/10,8.8.8.0/24".into());
            }
            table.route_snapshot.store(Arc::new(snapshot));
            let (entries, held) = crate::route_sync::worker_private_routes(&table, &policy(&[]), 3);
            assert!(entries.is_empty());
            assert!(held[0].contains("no private network range"), "{held:?}");
            let mut snapshot = (*table.route_snapshot.load_full()).clone();
            if let Some(entry) = snapshot.private.get_mut("app.internal.example.com") {
                entry.address.range = Some("0.0.0.0/0".into());
            }
            table.route_snapshot.store(Arc::new(snapshot));
            let (entries, held) = crate::route_sync::worker_private_routes(&table, &policy(&[]), 3);
            assert!(entries.is_empty());
            assert!(held[0].contains("no private network range"), "{held:?}");
            let unregistered = crate::route_sync::WorkerRoutePolicy {
                blocking_policies: Vec::new(),
                project_policies: HashMap::new(),
                registered_worker_addresses: HashSet::new(),
            };
            assert!(
                crate::route_sync::worker_private_routes(&table, &unregistered, 3)
                    .0
                    .is_empty()
            );
        }
    }

    /// Create a no-op queue for tests that don't need queue functionality
    fn test_queue() -> Arc<dyn temps_core::JobQueue> {
        struct NoOpQueue;
        #[temps_core::async_trait::async_trait]
        impl temps_core::JobQueue for NoOpQueue {
            async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
                Ok(())
            }
            fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
                unimplemented!("not needed in tests")
            }
        }
        Arc::new(NoOpQueue)
    }

    #[test]
    fn test_route_info_creation() {
        let route = RouteInfo {
            backend: BackendType::Upstream {
                backends: vec![BackendEntry {
                    compose_service: None,
                    node_id: None,
                    state: Default::default(),
                    tier: 0,
                    capacity: None,
                    check_health: false,
                    direct: None,
                    pinned: None,
                    address: "127.0.0.1:8080".to_string(),
                    container_id: None,
                    container_name: None,
                }],
                round_robin_counter: Arc::new(AtomicUsize::new(0)),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        };

        assert_eq!(route.get_backend_addr(), "127.0.0.1:8080");
        assert!(!route.is_static());
        assert!(route.project.is_none());
        assert!(route.environment.is_none());
        assert!(route.deployment.is_none());
        assert!(route.redirect_to.is_none());
    }

    #[test]
    fn test_route_info_with_redirect() {
        let route = RouteInfo {
            backend: BackendType::Upstream {
                backends: vec![BackendEntry {
                    compose_service: None,
                    node_id: None,
                    state: Default::default(),
                    tier: 0,
                    capacity: None,
                    check_health: false,
                    direct: None,
                    pinned: None,
                    address: "127.0.0.1:8080".to_string(),
                    container_id: None,
                    container_name: None,
                }],
                round_robin_counter: Arc::new(AtomicUsize::new(0)),
            },
            redirect_to: Some("https://example.com".to_string()),
            status_code: Some(301),
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        };

        assert_eq!(route.redirect_to, Some("https://example.com".to_string()));
        assert_eq!(route.status_code, Some(301));

        // The target's host is compared as a browser reads it: escaped,
        // in capitals, with a trailing dot or the scheme's own port, it is
        // still the request's own name, which is served, not redirected.
        for target in [
            "https://example.com",
            "https://%65xample.com/path",
            "https://EXAMPLE.com.",
            "https://example.com:443/",
            "http://example.com:80",
        ] {
            let route = RouteInfo {
                redirect_to: Some(target.to_string()),
                ..route.clone()
            };
            assert_eq!(route.redirect_for("example.com"), None, "{target}");
            assert_eq!(
                route.redirect_for("www.example.com"),
                Some((target, 301)),
                "{target}"
            );
        }
        // On another port it is another address.
        let route = RouteInfo {
            redirect_to: Some("https://example.com:8443".to_string()),
            ..route
        };
        assert_eq!(
            route.redirect_for("example.com"),
            Some(("https://example.com:8443", 301))
        );
    }

    #[test]
    fn test_route_info_custom_route() {
        let route = RouteInfo {
            backend: BackendType::Upstream {
                backends: vec![BackendEntry {
                    compose_service: None,
                    node_id: None,
                    state: Default::default(),
                    tier: 0,
                    capacity: None,
                    check_health: false,
                    direct: None,
                    pinned: None,
                    address: "192.168.1.100:3000".to_string(),
                    container_id: None,
                    container_name: None,
                }],
                round_robin_counter: Arc::new(AtomicUsize::new(0)),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        };

        assert_eq!(route.get_backend_addr(), "192.168.1.100:3000");
        assert!(!route.is_static());
        assert!(route.project.is_none());
        assert!(route.environment.is_none());
        assert!(route.deployment.is_none());
    }

    #[test]
    fn test_route_info_load_balancing() {
        let route = RouteInfo {
            backend: BackendType::Upstream {
                backends: vec![
                    BackendEntry {
                        compose_service: None,
                        node_id: None,
                        state: Default::default(),
                        tier: 0,
                        capacity: None,
                        check_health: false,
                        direct: None,
                        pinned: None,
                        address: "127.0.0.1:8080".to_string(),
                        container_id: None,
                        container_name: None,
                    },
                    BackendEntry {
                        compose_service: None,
                        node_id: None,
                        state: Default::default(),
                        tier: 0,
                        capacity: None,
                        check_health: false,
                        direct: None,
                        pinned: None,
                        address: "127.0.0.1:8081".to_string(),
                        container_id: None,
                        container_name: None,
                    },
                    BackendEntry {
                        compose_service: None,
                        node_id: None,
                        state: Default::default(),
                        tier: 0,
                        capacity: None,
                        check_health: false,
                        direct: None,
                        pinned: None,
                        address: "127.0.0.1:8082".to_string(),
                        container_id: None,
                        container_name: None,
                    },
                ],
                round_robin_counter: Arc::new(AtomicUsize::new(0)),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        };

        // Test round-robin load balancing
        assert_eq!(route.get_backend_addr(), "127.0.0.1:8080");
        assert_eq!(route.get_backend_addr(), "127.0.0.1:8081");
        assert_eq!(route.get_backend_addr(), "127.0.0.1:8082");
        assert_eq!(route.get_backend_addr(), "127.0.0.1:8080"); // Wraps around
    }

    #[test]
    fn test_route_info_static_backend() {
        let route = RouteInfo {
            backend: BackendType::StaticDir {
                path: "/var/www/static".to_string(),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        };

        assert!(route.is_static());
        assert_eq!(route.static_dir(), Some("/var/www/static"));
        assert_eq!(route.get_backend_addr(), "127.0.0.1:8080"); // Fallback for static
    }

    #[test]
    fn test_backend_type_upstream() {
        let backend = BackendType::Upstream {
            backends: vec![
                BackendEntry {
                    compose_service: None,
                    node_id: None,
                    state: Default::default(),
                    tier: 0,
                    capacity: None,
                    check_health: false,
                    direct: None,
                    pinned: None,
                    address: "127.0.0.1:8080".to_string(),
                    container_id: None,
                    container_name: None,
                },
                BackendEntry {
                    compose_service: None,
                    node_id: None,
                    state: Default::default(),
                    tier: 0,
                    capacity: None,
                    check_health: false,
                    direct: None,
                    pinned: None,
                    address: "127.0.0.1:8081".to_string(),
                    container_id: None,
                    container_name: None,
                },
            ],
            round_robin_counter: Arc::new(AtomicUsize::new(0)),
        };

        assert!(!backend.is_static());
        assert_eq!(backend.static_dir(), None);
        assert_eq!(
            backend.get_backend_addr(),
            Some("127.0.0.1:8080".to_string())
        );
        assert_eq!(
            backend.get_backend_addr(),
            Some("127.0.0.1:8081".to_string())
        );
        assert_eq!(
            backend.get_backend_addr(),
            Some("127.0.0.1:8080".to_string())
        ); // Wraps
    }

    #[test]
    fn test_backend_type_static_dir() {
        let backend = BackendType::StaticDir {
            path: "/opt/static-files".to_string(),
        };

        assert!(backend.is_static());
        assert_eq!(backend.static_dir(), Some("/opt/static-files"));
        assert_eq!(backend.get_backend_addr(), None); // No backend addr for static
    }

    #[test]
    fn test_backend_type_upstream_empty_addresses() {
        let backend = BackendType::Upstream {
            backends: vec![],
            round_robin_counter: Arc::new(AtomicUsize::new(0)),
        };

        assert!(!backend.is_static());
        // Should return fallback address for empty upstream list
        assert_eq!(
            backend.get_backend_addr(),
            Some("127.0.0.1:8080".to_string())
        );
    }

    #[test]
    fn test_backend_type_upstream_single_address() {
        let backend = BackendType::Upstream {
            backends: vec![BackendEntry {
                compose_service: None,
                node_id: None,
                state: Default::default(),
                tier: 0,
                capacity: None,
                check_health: false,
                direct: None,
                pinned: None,
                address: "192.168.1.100:3000".to_string(),
                container_id: None,
                container_name: None,
            }],
            round_robin_counter: Arc::new(AtomicUsize::new(0)),
        };

        // Should always return the same address for single upstream
        assert_eq!(
            backend.get_backend_addr(),
            Some("192.168.1.100:3000".to_string())
        );
        assert_eq!(
            backend.get_backend_addr(),
            Some("192.168.1.100:3000".to_string())
        );
        assert_eq!(
            backend.get_backend_addr(),
            Some("192.168.1.100:3000".to_string())
        );
    }

    #[test]
    fn test_route_info_methods_with_static_backend() {
        let route = RouteInfo {
            backend: BackendType::StaticDir {
                path: "/srv/static".to_string(),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        };

        // Test all convenience methods
        assert!(route.is_static());
        assert_eq!(route.static_dir(), Some("/srv/static"));
        assert_eq!(route.get_backend_addr(), "127.0.0.1:8080"); // Fallback
    }

    #[test]
    fn test_route_info_methods_with_upstream_backend() {
        let route = RouteInfo {
            backend: BackendType::Upstream {
                backends: vec![BackendEntry {
                    compose_service: None,
                    node_id: None,
                    state: Default::default(),
                    tier: 0,
                    capacity: None,
                    check_health: false,
                    direct: None,
                    pinned: None,
                    address: "10.0.0.1:9000".to_string(),
                    container_id: None,
                    container_name: None,
                }],
                round_robin_counter: Arc::new(AtomicUsize::new(0)),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        };

        // Test all convenience methods
        assert!(!route.is_static());
        assert_eq!(route.static_dir(), None);
        assert_eq!(route.get_backend_addr(), "10.0.0.1:9000");
    }

    // ========================================================================
    // RouteTableListener lifecycle tests
    // ========================================================================

    #[test]
    fn test_route_table_listener_new_has_no_task() {
        let db = Arc::new(sea_orm::DatabaseConnection::Disconnected);
        let peer_table = Arc::new(CachedPeerTable::new(db));
        let listener = RouteTableListener::new(
            peer_table,
            "postgresql://fake:fake@localhost/fake".to_string(),
            test_queue(),
        );

        let guard = listener.task_handle.lock().unwrap();
        assert!(guard.is_none(), "New listener should have no task handle");
    }

    #[test]
    fn test_route_table_listener_shutdown_without_start_is_safe() {
        let db = Arc::new(sea_orm::DatabaseConnection::Disconnected);
        let peer_table = Arc::new(CachedPeerTable::new(db));
        let listener = RouteTableListener::new(
            peer_table,
            "postgresql://fake:fake@localhost/fake".to_string(),
            test_queue(),
        );

        // Calling shutdown before start should not panic
        listener.shutdown();

        let guard = listener.task_handle.lock().unwrap();
        assert!(guard.is_none());
    }

    #[test]
    fn test_route_table_listener_drop_without_start_is_safe() {
        let db = Arc::new(sea_orm::DatabaseConnection::Disconnected);
        let peer_table = Arc::new(CachedPeerTable::new(db));
        let listener = RouteTableListener::new(
            peer_table,
            "postgresql://fake:fake@localhost/fake".to_string(),
            test_queue(),
        );

        // Dropping without starting should not panic
        drop(listener);
    }

    #[test]
    fn test_build_container_backend_addr_local_docker() {
        // In Docker mode, local containers use container_name:container_port
        let addr = build_container_backend_addr(
            "my-app",
            3000,
            Some(8080),
            None,
            &RuntimeContext::docker(),
        );
        assert_eq!(addr, "my-app:3000");
    }

    #[test]
    fn test_build_container_backend_addr_local_baremetal() {
        // In baremetal mode (default), local containers use 127.0.0.1:host_port
        let addr =
            build_container_backend_addr("my-app", 3000, Some(8080), None, &RuntimeContext::host());
        assert_eq!(addr, "127.0.0.1:8080");
    }

    // ── Traefik-discovered backend addresses ─────────────────────────────

    #[test]
    fn discovered_backend_addr_uses_the_published_host_port_on_baremetal() {
        let addr =
            build_discovered_backend_addr("whoami", 8000, Some(18000), &RuntimeContext::host());
        assert_eq!(addr.as_deref(), Some("127.0.0.1:18000"));
    }

    /// The SSRF case: without a published host port, `127.0.0.1:<container
    /// port>` is a *different service on the Temps host* — Postgres on 5432,
    /// the Docker API on 2375, the console. Refuse to build an address at all.
    #[test]
    fn discovered_backend_addr_refuses_an_unpublished_port_on_baremetal() {
        let addr = build_discovered_backend_addr("whoami", 5432, None, &RuntimeContext::host());
        assert_eq!(
            addr, None,
            "a container port must never be reinterpreted as a loopback port on the host"
        );
    }

    /// In Docker mode the container really is reachable at
    /// `container_name:container_port` over the network's internal DNS, so an
    /// unpublished port is fine — the restriction is mode-specific, exactly as
    /// `build_public_compose_backend_addr` already encodes it.
    #[test]
    fn discovered_backend_addr_allows_an_unpublished_port_in_docker_mode() {
        let addr = build_discovered_backend_addr("whoami", 8000, None, &RuntimeContext::docker());
        assert_eq!(addr.as_deref(), Some("whoami:8000"));
    }

    fn route_test_container(
        id: i32,
        service_name: Option<&str>,
        container_port: i32,
    ) -> temps_entities::deployment_containers::Model {
        let now = chrono::Utc::now();
        temps_entities::deployment_containers::Model {
            id,
            deployment_id: 1,
            container_id: format!("container-{id}"),
            container_name: format!("container-{id}"),
            container_port: Some(container_port),
            health_state: "unknown".to_string(),
            health_checked_at: None,
            health_detail: None,
            host_port: Some(10_000 + id),
            image_name: None,
            status: Some("running".to_string()),
            service_name: service_name.map(str::to_string),
            created_at: now,
            deployed_at: now,
            ready_at: Some(now),
            deleted_at: None,
            node_id: None,
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: Some(now),
            cpu_limit_cores: None,
            port_bindings: None,
        }
    }

    #[tokio::test]
    async fn health_probe_portless_reload_withdraws_existing_routes_and_paused_web_routes() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        use temps_entities::{
            custom_routes, dns_managed_domains, environment_domains, environments,
            project_custom_domains, settings,
        };
        let now = chrono::Utc::now();
        let environment: environments::Model = serde_json::from_value(serde_json::json!({
            "id": 1, "project_id": 1, "name": "production", "slug": "production",
            "subdomain": "worker-production", "host": "worker.example.com", "upstreams": [],
            "current_deployment_id": 1, "created_at": now, "updated_at": now,
            "is_preview": false, "protected": false, "sleeping": false,
            "shield_exempt_paths": []
        }))
        .unwrap();
        let project: projects::Model = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "worker", "slug": "worker", "repo_name": "worker",
            "repo_owner": "example", "directory": ".", "main_branch": "main", "preset": "dockerfile",
            "created_at": now, "updated_at": now, "pull_only_root_directory": false,
            "is_deleted": false, "is_public_repo": false, "attack_mode": false, "shield_mode": "log",
            "ai_write_actions_enabled": false, "error_source_context_enabled": false,
            "vulnerability_scanning_enabled": false, "enable_preview_environments": false,
            "preview_envs_on_demand": false, "preview_envs_idle_timeout_seconds": 300,
            "preview_envs_wake_timeout_seconds": 30, "source_type": "docker_image", "project_type": temps_entities::types::ProjectType::Server, "hosting": temps_entities::types::Hosting::Hosted,
            "cross_project_trace_sharing": true, "cloud_telemetry_fidelity": "metered",
            "cloud_telemetry_attribute_allowlist": [], "cloud_telemetry_write_mode": "local", "cloud_analytics_write_mode": "local"
        })).unwrap();
        let deployment: deployments::Model = serde_json::from_value(serde_json::json!({
            "id": 1, "project_id": 1, "environment_id": 1, "slug": "worker-deploy",
            "state": "paused", "created_at": now, "updated_at": now, "docker_socket_mounted": false
        }))
        .unwrap();
        // Exercise every hostname-producing branch in a full reload, including
        // stale Running metadata left behind by a failed pause-status write.
        for state in ["completed", "paused"] {
            for port in [None, Some(8080)] {
                if state == "completed" && port.is_some() {
                    continue;
                }
                let mut deployment = deployment.clone();
                deployment.state = state.into();
                for status in ["stopped", "running"] {
                    let mut container = route_test_container(1, None, 8080);
                    container.container_port = port;
                    container.status = Some(status.into());
                    let containers = vec![container];
                    let custom_domain: project_custom_domains::Model = serde_json::from_value(serde_json::json!({
                    "id": 1, "project_id": 1, "environment_id": 1, "domain": "custom-worker.example.com",
                    "status": "active", "created_at": now, "updated_at": now
                })).unwrap();
                    let db = MockDatabase::new(DatabaseBackend::Postgres)
                        .append_query_results([vec![settings::Model {
                            id: 1,
                            data: serde_json::json!({"preview_domain":"preview.example.com"}),
                            created_at: now,
                            updated_at: now,
                        }]])
                        .append_query_results([Vec::<dns_managed_domains::Model>::new()])
                        // One-label names other owners hold (ADR-105 D7): none.
                        .append_query_results([Vec::<
                            std::collections::BTreeMap<String, sea_orm::Value>,
                        >::new()])
                        .append_query_results([vec![environment_domains::Model {
                            id: 1,
                            environment_id: 1,
                            domain: "worker.example.com".into(),
                            created_at: now,
                            audience: "public".to_string(),
                            private_range: None,
                            private_node_id: None,
                            private_listener: None,
                            gate: None,
                            gate_allow: None,
                            gate_not_before: None,
                            gate_access_provider_id: None,
                            gate_access_app_id: None,
                            gate_access_aud: None,
                            private_via: None,
                            private_service: None,
                            generated_by_connector_id: None,
                        }]])
                        .append_query_results([vec![environment.clone()]])
                        .append_query_results([vec![deployment.clone()]])
                        .append_query_results([containers.clone()])
                        .append_query_results([vec![project.clone()]])
                        .append_query_results([Vec::<custom_routes::Model>::new()])
                        .append_query_results([vec![environment.clone()]])
                        .append_query_results([containers.clone()])
                        .append_query_results([vec![environment.clone()]])
                        .append_query_results([containers.clone()])
                        .append_query_results([vec![custom_domain]])
                        .append_query_results([Vec::<
                            std::collections::BTreeMap<String, sea_orm::Value>,
                        >::new()])
                        .append_query_results([containers])
                        .append_query_results([Vec::<
                            std::collections::BTreeMap<String, sea_orm::Value>,
                        >::new()])
                        .into_connection();
                    let table = CachedPeerTable::new(Arc::new(db));
                    table
                        .generation_authoritative
                        .store(false, Ordering::Release);
                    // Seed the previous web deployment's public and internal routes.
                    // A successful empty reload must actively withdraw cached entries.
                    let mut previous = snapshot_test_route();
                    previous.environment = Some(Arc::new(environment.clone()));
                    let mut old_deployment = deployment.clone();
                    old_deployment.id = 99;
                    previous.deployment = Some(Arc::new(old_deployment));
                    for host in [
                        "worker.example.com",
                        "custom-worker.example.com",
                        "worker-production",
                        "worker-production.preview.example.com",
                        "worker-deploy.preview.example.com",
                    ] {
                        table.insert_route_for_test(host, previous.clone());
                        assert!(table.get_route(host).is_some());
                    }
                    assert!(table.has_route_for_deployment(99));
                    table.load_routes().await.unwrap();
                    assert!(
                        !table.has_route_for_deployment(99),
                        "old deployment routes must be withdrawn"
                    );
                    assert!(!table.has_route_for_deployment(1));
                    for host in [
                        "worker.example.com",
                        "custom-worker.example.com",
                        "worker-production",
                        "worker-production.preview.example.com",
                        "worker-deploy.preview.example.com",
                    ] {
                        assert!(
                            table.get_route(host).is_none(),
                            "portless or paused deployment must not serve {host} ({state})"
                        );
                        assert_eq!(
                        table.get_unavailable_route(host).is_some(),
                        port.is_some(),
                        "portless worker must not reserve unavailable hostname {host} ({status})"
                    );
                    }
                }
            }
        }
    }

    #[test]
    fn health_probe_portless_container_has_no_backend_in_any_execution_mode() {
        let mut container = route_test_container(1, None, 8080);
        container.container_port = None;
        container.host_port = Some(31000); // Even stale metadata cannot make a worker routable.
        for runtime in [RuntimeContext::host(), RuntimeContext::docker()] {
            assert!(build_backend_entry(&container, None, &runtime, None).is_none());
            assert!(build_backend_entry(&container, Some("192.0.2.10"), &runtime, None).is_none());
        }
    }

    #[test]
    fn only_a_local_published_container_in_host_mode_gets_a_direct_dial_slot() {
        let registry = DirectDialRegistry::new();
        let container = route_test_container(1, None, 3000);
        let host = RuntimeContext::host();

        let entry = build_backend_entry(&container, None, &host, Some(&registry)).unwrap();
        assert_eq!(
            entry.address, "127.0.0.1:10001",
            "the published port stays the fallback"
        );
        let direct = entry.direct.expect("local container in host mode");
        assert!(Arc::ptr_eq(
            &direct.slot,
            &registry.slot("container-1", 3000)
        ));
        assert_eq!(direct.published.to_string(), "127.0.0.1:10001");

        // Without a registry (direct dialing not set up) nothing changes.
        assert!(build_backend_entry(&container, None, &host, None)
            .unwrap()
            .direct
            .is_none());
        // Docker mode already dials the container on its network by name.
        let docker =
            build_backend_entry(&container, None, &RuntimeContext::docker(), Some(&registry));
        assert!(docker.unwrap().direct.is_none());
        // A container on another node is reached over that node's address.
        let mut remote = container.clone();
        remote.node_id = Some(7);
        let entry = build_backend_entry(&remote, Some("10.100.0.5"), &host, Some(&registry));
        assert!(entry.unwrap().direct.is_none());

        let compose = route_test_container(2, Some("web"), 8080);
        let public_port = ComposePublicPort {
            service: "web".to_string(),
            port: 8080,
            published: None,
            health_check_path: None,
        };
        let entry = build_public_compose_backend_entry(
            &compose,
            None,
            &public_port,
            &host,
            Some(&registry),
        )
        .unwrap();
        let direct = entry.direct.expect("public Compose service on this host");
        assert!(Arc::ptr_eq(
            &direct.slot,
            &registry.slot("container-2", 8080)
        ));
    }

    #[test]
    fn ordinary_remote_route_omits_container_without_live_host_mapping() {
        let mut container = route_test_container(1, None, 5432);
        container.host_port = None;

        let entry = build_backend_entry(
            &container,
            Some("10.100.0.5"),
            &RuntimeContext::docker(),
            None,
        );

        assert!(entry.is_none());
    }

    #[test]
    fn ordinary_remote_route_omits_container_when_node_lookup_fails() {
        let mut container = route_test_container(1, None, 3000);
        container.node_id = Some(42);

        assert!(build_backend_entry(&container, None, &RuntimeContext::docker(), None).is_none());
    }

    #[test]
    fn compose_remote_route_omits_container_when_node_lookup_fails() {
        let mut container = route_test_container(1, Some("web"), 3000);
        container.node_id = Some(42);
        let public_port = ComposePublicPort {
            service: "web".to_string(),
            port: 3000,
            published: Some(10_001),
            health_check_path: None,
        };

        assert!(build_public_compose_backend_entry(
            &container,
            None,
            &public_port,
            &RuntimeContext::docker(),
            None,
        )
        .is_none());
    }

    #[test]
    fn ordinary_host_route_omits_container_without_live_host_mapping() {
        let mut container = route_test_container(1, None, 5432);
        container.host_port = None;

        assert!(build_backend_entry(&container, None, &RuntimeContext::host(), None).is_none());
    }

    #[test]
    fn ordinary_docker_network_route_keeps_unpublished_container() {
        let mut container = route_test_container(1, None, 3000);
        container.host_port = None;

        let entry = build_backend_entry(&container, None, &RuntimeContext::docker(), None)
            .expect("Docker-network-local containers use their internal address");

        assert_eq!(entry.address, "container-1:3000");
    }

    #[test]
    fn compose_route_selects_only_the_configured_public_service_and_port() {
        let containers = vec![
            route_test_container(1, Some("database"), 5432),
            route_test_container(2, Some("web"), 8080),
            route_test_container(3, Some("web"), 9090),
        ];
        let public_port = ComposePublicPort {
            service: "web".to_string(),
            port: 8080,
            published: Some(18080),
            health_check_path: None,
        };

        let selected = select_public_route_containers(&containers, Some(&public_port)).unwrap();

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].service_name.as_deref(), Some("web"));
        assert_eq!(selected[0].container_port, Some(8080));
    }

    #[test]
    fn compose_route_without_public_port_stays_private() {
        let containers = vec![
            route_test_container(1, Some("database"), 5432),
            route_test_container(2, Some("web"), 8080),
        ];

        assert!(select_public_route_containers(&containers, None).is_none());
    }

    #[test]
    fn tunnel_environment_hosts_get_flat_service_hostnames() {
        let hosts = vec![
            "shop-staging.tunnel.example.com".to_string(),
            "shop-production-a1b2c3.tunnel.example.com".to_string(),
        ];
        assert_eq!(
            tunnel_service_hostnames(Some(&hosts), "api"),
            vec![
                "shop-staging--api.tunnel.example.com".to_string(),
                "shop-production-a1b2c3--api.tunnel.example.com".to_string(),
            ]
        );
        assert!(tunnel_service_hostnames(None, "api").is_empty());
    }

    /// ADR-107 D4: a control-plane tunnel publishes what this proxy answers,
    /// including a published status page's custom hostname, never a
    /// status-page tombstone, which only answers 404.
    #[test]
    fn control_plane_hostnames_include_published_status_pages() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let table = CachedPeerTable::new(Arc::new(db));
        table.insert_status_page_host_for_test("Status.Example.com", Some("my-page"));
        table.insert_status_page_host_for_test("old-status.example.com", None);
        table.insert_sleeping_host_for_test("sleeping-app.example.com");

        let hosts = table.control_plane_public_hostnames();
        assert!(
            hosts.contains(&"status.example.com".to_string()),
            "{hosts:?}"
        );
        assert!(
            hosts.contains(&"sleeping-app.example.com".to_string()),
            "{hosts:?}"
        );
        assert!(
            !hosts.contains(&"old-status.example.com".to_string()),
            "{hosts:?}"
        );
    }

    /// Sleeping hostnames ride in the route snapshot, so a reader sees an
    /// app that wakes or falls asleep either routed or sleeping, never
    /// neither; and only real public names are kept.
    #[test]
    fn sleeping_public_hosts_keep_only_public_names() {
        let entry = |domain: &str| SleepingEnvironmentEntry {
            domain: domain.to_string(),
            environment_id: 1,
            project_id: 1,
            deployment_id: 1,
            wake_timeout_seconds: 30,
        };
        let private: HashSet<String> = ["app.internal.example.com".to_string()].into();
        let hosts = sleeping_public_hosts(
            &[
                entry("App.Example.com."),
                entry("app.example.com"),
                entry("bare-subdomain"),
                entry("*.example.com"),
                entry("shop.temps.local"),
                entry("app.internal.example.com"),
            ],
            &private,
        );
        assert_eq!(hosts.as_ref(), ["app.example.com".to_string()]);
    }

    /// A sleeping Compose environment wakes on (and a control-plane tunnel
    /// keeps publishing) every tunnel-form service host, as when awake.
    #[test]
    fn a_sleeping_compose_environment_keeps_its_tunnel_service_hostnames() {
        use temps_entities::preset::{DockerComposeConfig, PresetConfig};
        let route = |service: &str, port: u16| ComposePublicPort {
            service: service.to_string(),
            port,
            ..Default::default()
        };
        let config = PresetConfig::DockerCompose(DockerComposeConfig {
            public_ports: vec![route("web", 3000), route("web", 9222), route("api", 8080)],
            ..Default::default()
        });
        let tunnel_hosts = vec!["shop-staging.tunnel.example.com".to_string()];
        assert_eq!(
            compose_tunnel_service_hostnames(Some(&config), Some(&tunnel_hosts)),
            vec![
                "shop-staging--web.tunnel.example.com".to_string(),
                "shop-staging--web-9222.tunnel.example.com".to_string(),
                "shop-staging--api.tunnel.example.com".to_string(),
            ]
        );
        assert!(compose_tunnel_service_hostnames(Some(&config), None).is_empty());
        assert!(compose_tunnel_service_hostnames(None, Some(&tunnel_hosts)).is_empty());
    }

    #[test]
    fn sleeping_environment_wakes_on_every_public_compose_service_hostname() {
        use temps_entities::preset::{DockerComposeConfig, PresetConfig};
        let route = |service: &str, port: u16| ComposePublicPort {
            service: service.to_string(),
            port,
            ..Default::default()
        };
        let config = PresetConfig::DockerCompose(DockerComposeConfig {
            public_ports: vec![
                route("trawl", 3000),
                route("trawl", 9222),
                route("api", 8080),
            ],
            ..Default::default()
        });

        let hosts = compose_public_service_hostnames(
            Some(&config),
            "localho.st",
            PublicHostnameStrategy::Standard,
            "app-production",
        );
        assert_eq!(
            hosts,
            vec![
                "trawl--app-production.localho.st",
                "trawl-9222--app-production.localho.st",
                "api--app-production.localho.st",
            ]
        );
        assert!(compose_public_service_hostnames(
            None,
            "localho.st",
            PublicHostnameStrategy::Standard,
            "app-production",
        )
        .is_empty());
    }

    #[test]
    fn public_compose_entry_routes_each_port_through_its_own_host_mapping() {
        use temps_entities::deployment_containers::{ContainerPortBinding, ContainerPortBindings};
        let mut container = route_test_container(1, Some("trawl"), 3000);
        container.host_port = Some(13_000);
        container.port_bindings = Some(ContainerPortBindings(vec![
            ContainerPortBinding {
                container_port: 3000,
                host_port: 13_000,
            },
            ContainerPortBinding {
                container_port: 9222,
                host_port: 19_222,
            },
        ]));
        let route = |port: u16| ComposePublicPort {
            service: "trawl".to_string(),
            port,
            ..Default::default()
        };
        let address = |port: u16, runtime: &RuntimeContext| {
            build_public_compose_backend_entry(&container, None, &route(port), runtime, None)
                .map(|entry| entry.address)
        };

        let host = RuntimeContext::host();
        assert_eq!(address(3000, &host).as_deref(), Some("127.0.0.1:13000"));
        assert_eq!(address(9222, &host).as_deref(), Some("127.0.0.1:19222"));
        // An unpublished port must never fall back to another mapping.
        assert_eq!(address(4000, &host), None);

        let docker = RuntimeContext::docker();
        assert_eq!(address(9222, &docker).as_deref(), Some("container-1:9222"));

        let containers = [container.clone()];
        let selected = select_public_route_containers(&containers, Some(&route(9222))).unwrap();
        assert_eq!(selected.len(), 1);
    }

    #[test]
    fn public_compose_mapping_uses_docker_recorded_port_on_baremetal() {
        let mapping = ComposePublicPort {
            service: "web".to_string(),
            port: 80,
            published: Some(65535),
            health_check_path: None,
        };

        let addr = build_public_compose_backend_addr(
            "web",
            80,
            Some(15455),
            None,
            &mapping,
            &RuntimeContext::host(),
        );

        assert_eq!(addr.as_deref(), Some("127.0.0.1:15455"));
    }

    #[test]
    fn public_compose_mapping_uses_container_port_in_docker() {
        let mapping = ComposePublicPort {
            service: "web".to_string(),
            port: 80,
            published: Some(15455),
            health_check_path: None,
        };

        let addr = build_public_compose_backend_addr(
            "web",
            80,
            Some(15455),
            None,
            &mapping,
            &RuntimeContext::docker(),
        );

        assert_eq!(addr.as_deref(), Some("web:80"));
    }

    #[test]
    fn test_public_compose_mapping_docker_without_host_port_uses_container_port() {
        let mapping = ComposePublicPort {
            service: "web".to_string(),
            port: 80,
            published: None,
            health_check_path: None,
        };

        let addr = build_public_compose_backend_addr(
            "web",
            80,
            None,
            None,
            &mapping,
            &RuntimeContext::docker(),
        );

        assert_eq!(addr.as_deref(), Some("web:80"));
    }

    #[test]
    fn public_compose_mapping_uses_published_port_for_remote_node() {
        let mapping = ComposePublicPort {
            service: "web".to_string(),
            port: 80,
            published: Some(65535),
            health_check_path: None,
        };

        let addr = build_public_compose_backend_addr(
            "web",
            80,
            Some(15455),
            Some("10.100.0.5"),
            &mapping,
            &RuntimeContext::host(),
        );

        assert_eq!(addr.as_deref(), Some("10.100.0.5:15455"));
    }

    #[test]
    fn legacy_public_compose_mapping_uses_recorded_host_port() {
        let mapping = ComposePublicPort {
            service: "web".to_string(),
            port: 80,
            published: None,
            health_check_path: None,
        };

        let addr = build_public_compose_backend_addr(
            "web",
            80,
            Some(15455),
            None,
            &mapping,
            &RuntimeContext::host(),
        );

        assert_eq!(addr.as_deref(), Some("127.0.0.1:15455"));
    }

    #[test]
    fn public_compose_mapping_rejects_unmatched_target_port() {
        let mapping = ComposePublicPort {
            service: "web".to_string(),
            port: 8211,
            published: Some(8211),
            health_check_path: None,
        };

        assert_eq!(
            build_public_compose_backend_addr(
                "web",
                80,
                Some(15455),
                None,
                &mapping,
                &RuntimeContext::host(),
            ),
            None
        );
    }

    #[test]
    fn public_compose_mapping_requires_discovered_host_port_off_docker_network() {
        let mapping = ComposePublicPort {
            service: "web".to_string(),
            port: 80,
            published: Some(8211),
            health_check_path: None,
        };

        let addr = build_public_compose_backend_addr(
            "web",
            80,
            None,
            None,
            &mapping,
            &RuntimeContext::host(),
        );

        assert_eq!(addr, None);
    }

    #[test]
    fn test_build_container_backend_addr_remote_with_host_port() {
        // Remote containers always use private_address:host_port
        let addr = build_container_backend_addr(
            "my-app",
            3000,
            Some(8080),
            Some("10.100.0.5"),
            &RuntimeContext::host(),
        );
        assert_eq!(addr, "10.100.0.5:8080");
    }

    #[test]
    fn test_build_container_backend_addr_remote_without_host_port() {
        // When host_port is None, remote falls back to container_port
        let addr = build_container_backend_addr(
            "my-app",
            3000,
            None,
            Some("10.100.0.5"),
            &RuntimeContext::host(),
        );
        assert_eq!(addr, "10.100.0.5:3000");
    }

    #[test]
    fn test_build_container_backend_addr_remote_brackets_ipv6() {
        // Regression guard: a bare "{ip}:{port}" is unparsable for an IPv6
        // node's private address -- nothing marks where the address ends
        // and the port begins. The proxy must dial "[fc00::1]:8080", not
        // "fc00::1:8080" (which parses as a different, wrong IPv6 address).
        let addr = build_container_backend_addr(
            "my-app",
            3000,
            Some(8080),
            Some("fc00::1"),
            &RuntimeContext::host(),
        );
        assert_eq!(addr, "[fc00::1]:8080");
    }

    #[test]
    fn test_build_container_backend_addr_remote_ignores_deployment_mode() {
        // Remote address should be the same regardless of deployment mode
        let addr_docker = build_container_backend_addr(
            "my-app",
            3000,
            Some(8080),
            Some("10.100.0.5"),
            &RuntimeContext::docker(),
        );
        let addr_baremetal = build_container_backend_addr(
            "my-app",
            3000,
            Some(8080),
            Some("10.100.0.5"),
            &RuntimeContext::host(),
        );

        assert_eq!(addr_docker, addr_baremetal);
        assert_eq!(addr_docker, "10.100.0.5:8080");
    }

    // ========================================================================
    // First-load readiness (has_loaded / wait_until_loaded)
    // ========================================================================

    #[test]
    fn test_has_loaded_is_false_before_first_load() {
        let db = Arc::new(sea_orm::DatabaseConnection::Disconnected);
        let table = CachedPeerTable::new(db);
        assert!(
            !table.has_loaded(),
            "a freshly constructed table must report not-loaded (generation 0)"
        );
    }

    #[tokio::test]
    async fn test_wait_until_loaded_times_out_when_never_loaded() {
        let db = Arc::new(sea_orm::DatabaseConnection::Disconnected);
        let table = CachedPeerTable::new(db);
        // Never loaded → must return false within the (short) timeout.
        let loaded = table
            .wait_until_loaded(std::time::Duration::from_millis(50))
            .await;
        assert!(!loaded, "wait_until_loaded must report false on timeout");
    }

    #[tokio::test]
    async fn test_wait_until_loaded_returns_immediately_when_already_loaded() {
        let db = Arc::new(sea_orm::DatabaseConnection::Disconnected);
        let table = CachedPeerTable::new(db);
        // Simulate a completed load by bumping the generation directly.
        table
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        assert!(table.has_loaded());
        let loaded = table
            .wait_until_loaded(std::time::Duration::from_secs(5))
            .await;
        assert!(loaded, "already-loaded table must report true immediately");
    }

    #[tokio::test]
    async fn test_wait_until_loaded_wakes_on_generation_bump() {
        let db = Arc::new(sea_orm::DatabaseConnection::Disconnected);
        let table = Arc::new(CachedPeerTable::new(db));
        let waiter = table.clone();
        let handle = tokio::spawn(async move {
            waiter
                .wait_until_loaded(std::time::Duration::from_secs(5))
                .await
        });
        // Give the waiter a moment to arm its Notified future, then simulate a
        // load completing (bump generation + notify), mirroring load_routes().
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        table
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        table.generation_changed.notify_waiters();

        let loaded = handle.await.expect("waiter task panicked");
        assert!(loaded, "waiter must wake and report loaded after a bump");
    }
}

#[cfg(test)]
mod unavailable_route_tests {
    use super::CachedPeerTable;
    use crate::test_utils::TestDBMockOperations;
    use sea_orm::{ActiveModelTrait, Set};
    use temps_entities::{custom_routes, environment_domains};
    use temps_test_utils::TestDatabase;

    // ── Hosts without a live backend (issue #1334) ────────────────────
    //
    // A deployment whose containers are all down used to vanish from the
    // route table, so the proxy fell back to the console and answered the
    // app's hostname with the console SPA and HTTP 200. These hosts must stay
    // unroutable but be reported through `get_unavailable_route`.

    /// Isolated database, or `None` when Docker is unavailable.
    async fn database_or_skip() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping unavailable-route test: Docker runtime unavailable: {error}");
                None
            }
            Err(error) => panic!("Could not create isolated test database: {error}"),
        }
    }

    /// One container row for `deployment_id` in `status`.
    async fn insert_container(
        test_db: &TestDBMockOperations,
        deployment_id: i32,
        status: &str,
        host_port: Option<i32>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_entities::deployment_containers;
        deployment_containers::ActiveModel {
            deployment_id: Set(deployment_id),
            container_id: Set(format!("container-{status}-{deployment_id}")),
            container_name: Set(format!("container-{status}-{deployment_id}")),
            container_port: Set(Some(3000)),
            host_port: Set(host_port),
            image_name: Set(Some("test-image:latest".to_string())),
            status: Set(Some(status.to_string())),
            deployed_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await?;
        Ok(())
    }

    async fn insert_environment_domain(
        test_db: &TestDBMockOperations,
        environment_id: i32,
        domain: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        environment_domains::ActiveModel {
            domain: Set(domain.to_string()),
            environment_id: Set(environment_id),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await?;
        Ok(())
    }

    /// Assert `host` is not routable and is reported unavailable for exactly
    /// this project/environment/deployment.
    fn assert_unavailable(
        route_table: &CachedPeerTable,
        host: &str,
        ids: (i32, i32, i32),
        reason: crate::route_table::UnavailableReason,
    ) {
        assert!(
            route_table.get_route_by_host(host).is_none()
                && route_table.get_route(host).is_none()
                && route_table.resolve_route_for_sni(host).is_none(),
            "{host} has no live backend and must not be routable"
        );
        let unavailable = route_table
            .get_unavailable_route(host)
            .unwrap_or_else(|| panic!("{host} must be reported as unavailable"));
        assert_eq!(
            (
                unavailable.project.id,
                unavailable.environment.id,
                unavailable.deployment.id
            ),
            ids,
            "{host} must be attributed to its own project/environment/deployment"
        );
        assert_eq!(unavailable.reason, reason, "{host}");
    }

    #[tokio::test]
    async fn exited_only_container_reports_app_hosts_unavailable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::route_table::UnavailableReason;
        use temps_entities::environments;

        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let (project, environment, deployment) = test_db
            .create_test_project_with_domain("exited-app.example.com")
            .await?;
        environments::ActiveModel {
            id: Set(environment.id),
            subdomain: Set("exited-app-production".to_string()),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;
        // Docker reported the container as exited (`docker stop` or a crash).
        insert_container(&test_db, deployment.id, "exited", Some(9700)).await?;
        insert_environment_domain(&test_db, environment.id, "exited-app.preview.example.com")
            .await?;

        let route_table = CachedPeerTable::new(test_db.db.clone());
        route_table.load_routes().await?;

        let ids = (project.id, environment.id, deployment.id);
        // Section 1 (environment domain), section 4 (the environment's own
        // hostname and its internal name).
        for host in [
            "exited-app.preview.example.com".to_string(),
            "exited-app-production".to_string(),
            format!("production.{}.temps.local", project.slug),
        ] {
            assert_unavailable(&route_table, &host, ids, UnavailableReason::NoLiveBackend);
        }
        assert!(
            route_table
                .get_unavailable_route("unknown.example.com")
                .is_none(),
            "a host no project owns is not an application outage"
        );

        Ok(())
    }

    #[tokio::test]
    async fn host_mode_container_without_published_port_is_unavailable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::route_table::UnavailableReason;

        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let (project, environment, deployment) = test_db
            .create_test_project_with_domain("no-port.example.com")
            .await?;
        // Still "running" in the database, but the health monitor cleared
        // the host port because Docker no longer publishes one.
        insert_container(&test_db, deployment.id, "running", None).await?;
        insert_environment_domain(&test_db, environment.id, "no-port.preview.example.com").await?;

        // `CachedPeerTable::new` runs in Host execution mode, where a
        // container is only reachable through its published port.
        let route_table = CachedPeerTable::new(test_db.db.clone());
        route_table.load_routes().await?;

        assert_unavailable(
            &route_table,
            "no-port.preview.example.com",
            (project.id, environment.id, deployment.id),
            UnavailableReason::NoLiveBackend,
        );

        Ok(())
    }

    #[tokio::test]
    async fn paused_deployment_hosts_are_unavailable() -> Result<(), Box<dyn std::error::Error>> {
        use crate::route_table::UnavailableReason;
        use temps_entities::deployments;

        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let (project, environment, deployment) = test_db
            .create_test_project_with_domain("paused-app.example.com")
            .await?;
        // Even a container row that still says "running" is not routed
        // while the deployment is paused.
        insert_container(&test_db, deployment.id, "running", Some(9701)).await?;
        deployments::ActiveModel {
            id: Set(deployment.id),
            state: Set("paused".to_string()),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;
        insert_environment_domain(&test_db, environment.id, "paused-app.preview.example.com")
            .await?;

        let route_table = CachedPeerTable::new(test_db.db.clone());
        route_table.load_routes().await?;

        assert_unavailable(
            &route_table,
            "paused-app.preview.example.com",
            (project.id, environment.id, deployment.id),
            UnavailableReason::Paused,
        );

        Ok(())
    }

    #[tokio::test]
    async fn sleeping_on_demand_environment_is_left_to_the_wake_path(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_entities::environments;

        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let (_project, environment, deployment) = test_db
            .create_test_project_with_domain("sleeping-app.example.com")
            .await?;
        environments::ActiveModel {
            id: Set(environment.id),
            sleeping: Set(true),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;
        insert_container(&test_db, deployment.id, "exited", Some(9702)).await?;
        insert_environment_domain(&test_db, environment.id, "sleeping-app.preview.example.com")
            .await?;

        let route_table = CachedPeerTable::new(test_db.db.clone());
        let sleeping = route_table.load_routes().await?;

        let host = "sleeping-app.preview.example.com";
        assert!(route_table.get_route_by_host(host).is_none());
        assert!(
            route_table.get_unavailable_route(host).is_none(),
            "a sleeping environment must keep waking on request, not answer 503"
        );
        assert!(
            sleeping
                .iter()
                .any(|entry| entry.domain == host && entry.environment_id == environment.id),
            "the sleeping environment must still be handed to the wake path: {sleeping:?}"
        );
        // ADR-107 D4: a control-plane tunnel keeps publishing it, so a
        // visit can reach the proxy that wakes it.
        let published = route_table.public_sleeping_hostnames();
        assert!(published.contains(&host.to_string()), "{published:?}");
        assert!(
            published.iter().all(|h| h.contains('.')),
            "a bare subdomain is no hostname: {published:?}"
        );

        Ok(())
    }

    /// A sleeping environment whose hostname sits under a TLS wildcard custom
    /// route still wakes: the wildcard never serves that hostname, so it must
    /// not count as owning it either, or the request gets neither a route nor
    /// a wake. Under an HTTP wildcard the hostname is still served by that
    /// wildcard, as before.
    #[tokio::test]
    async fn a_sleeping_environment_under_a_tls_wildcard_still_wakes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use temps_entities::environments;

        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let (_project, environment, deployment) = test_db
            .create_test_project_with_domain("sleepy-tls.example.com")
            .await?;
        environments::ActiveModel {
            id: Set(environment.id),
            sleeping: Set(true),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;
        insert_container(&test_db, deployment.id, "exited", Some(9705)).await?;
        insert_environment_domain(&test_db, environment.id, "shop.tlssleep.example.com").await?;
        insert_environment_domain(&test_db, environment.id, "shop.httpsleep.example.com").await?;
        for (domain, route_type) in [
            (
                "*.tlssleep.example.com",
                temps_entities::custom_routes::RouteType::Tls,
            ),
            (
                "*.httpsleep.example.com",
                temps_entities::custom_routes::RouteType::Http,
            ),
        ] {
            custom_routes::ActiveModel {
                domain: Set(domain.to_string()),
                host: Set("8.8.4.4".to_string()),
                port: Set(8443),
                enabled: Set(true),
                route_type: Set(route_type),
                ..Default::default()
            }
            .insert(test_db.db.as_ref())
            .await?;
        }

        let route_table = CachedPeerTable::new(test_db.db.clone());
        route_table.load_routes().await?;

        let host = "shop.tlssleep.example.com";
        assert!(route_table.get_route_by_sni(host).is_none());
        assert!(
            !route_table.owns_hostname(host),
            "the TLS wildcard must not keep the sleeping environment from waking"
        );
        // Another name under the same wildcard is still the wildcard's.
        assert!(route_table.owns_hostname("other.tlssleep.example.com"));
        // An HTTP wildcard still serves (and so owns) the name, as before.
        assert!(route_table.owns_hostname("shop.httpsleep.example.com"));

        test_db.cleanup().await?;
        Ok(())
    }

    /// A TLS wildcard custom route does not take an app hostname that is down
    /// right now: SNI lookup refuses it, and the host still reports the
    /// unavailable page rather than looking routable.
    #[tokio::test]
    async fn a_tls_wildcard_does_not_hide_an_unavailable_app_hostname(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let (_project, environment, deployment) = test_db
            .create_test_project_with_domain("down-tls.example.com")
            .await?;
        insert_container(&test_db, deployment.id, "exited", Some(9704)).await?;
        insert_environment_domain(&test_db, environment.id, "store.tlswild.example.com").await?;
        custom_routes::ActiveModel {
            domain: Set("*.tlswild.example.com".to_string()),
            host: Set("8.8.4.4".to_string()),
            port: Set(8443),
            enabled: Set(true),
            route_type: Set(temps_entities::custom_routes::RouteType::Tls),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await?;

        let route_table = CachedPeerTable::new(test_db.db.clone());
        route_table.load_routes().await?;

        assert!(route_table
            .get_route_by_sni("store.tlswild.example.com")
            .is_none());
        assert!(
            route_table
                .get_unavailable_route("store.tlswild.example.com")
                .is_some(),
            "the down app hostname must still answer with its unavailable page"
        );
        assert!(route_table
            .get_route_by_sni("other.tlswild.example.com")
            .is_some());

        test_db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_live_wildcard_route_wins_over_an_unavailable_entry_but_an_exact_custom_route_does_not(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::route_table::UnavailableReason;

        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let (project, environment, deployment) = test_db
            .create_test_project_with_domain("down-app.example.com")
            .await?;
        insert_container(&test_db, deployment.id, "exited", Some(9703)).await?;
        for domain in [
            "shared.example.com",
            "app.wild.example.com",
            "only-down.example.com",
        ] {
            insert_environment_domain(&test_db, environment.id, domain).await?;
        }
        // Operator routes aimed at two of those hosts: one exact, one through
        // a wildcard.
        for domain in ["shared.example.com", "*.wild.example.com"] {
            custom_routes::ActiveModel {
                domain: Set(domain.to_string()),
                host: Set("8.8.8.8".to_string()),
                port: Set(8080),
                enabled: Set(true),
                ..Default::default()
            }
            .insert(test_db.db.as_ref())
            .await?;
        }

        let route_table = CachedPeerTable::new(test_db.db.clone());
        route_table.load_routes().await?;

        // A wildcard route is the operator's catch-all and is what serves a host
        // the platform has no live route for.
        assert!(
            route_table
                .get_route_by_host("app.wild.example.com")
                .is_some(),
            "a live wildcard route serves the host"
        );
        assert!(
            route_table
                .get_unavailable_route("app.wild.example.com")
                .is_none(),
            "a live route must not be reported unavailable"
        );
        // An exact custom route never takes an environment's own hostname, even
        // while that environment has nothing running: the platform keeps the
        // name and answers it as unavailable.
        assert!(
            route_table
                .get_route_by_host("shared.example.com")
                .is_none(),
            "an exact custom route must not displace an environment address"
        );
        assert!(
            route_table
                .get_unavailable_route("shared.example.com")
                .is_some(),
            "the environment address stays reported as unavailable"
        );
        assert_unavailable(
            &route_table,
            "only-down.example.com",
            (project.id, environment.id, deployment.id),
            UnavailableReason::NoLiveBackend,
        );

        Ok(())
    }

    // ── What already uses a hostname (ADR-051) ────────────────────────
    //
    // Before a hostname is reserved for the platform, every way the proxy
    // can serve it has to be ruled out. Stored domain rows are not enough:
    // a wildcard route covers names that are stored nowhere, and a name
    // generated from an environment's subdomain is not a domain row at all.

    async fn set_preview_domain(
        test_db: &TestDBMockOperations,
        preview_domain: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use sea_orm::{ActiveModelBehavior, EntityTrait};
        use temps_entities::settings;

        let app_settings = temps_config::AppSettings {
            external_url: Some("https://console.example.com".to_string()),
            preview_domain: preview_domain.to_string(),
            ..Default::default()
        };
        settings::Entity::insert(settings::ActiveModel {
            id: Set(1),
            data: Set(app_settings.to_json()),
            ..settings::ActiveModel::new()
        })
        .on_conflict(
            sea_orm::sea_query::OnConflict::column(settings::Column::Id)
                .update_column(settings::Column::Data)
                .to_owned(),
        )
        .exec(test_db.db.as_ref())
        .await?;
        Ok(())
    }

    async fn set_subdomain(
        test_db: &TestDBMockOperations,
        environment_id: i32,
        subdomain: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        temps_entities::environments::ActiveModel {
            id: Set(environment_id),
            subdomain: Set(subdomain.to_string()),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;
        Ok(())
    }

    #[test]
    fn a_stored_wildcard_covers_exactly_one_label() {
        use super::stored_hostname_covers;

        assert!(stored_hostname_covers("app.example.com", "app.example.com"));
        assert!(stored_hostname_covers(
            "App.Example.com.",
            "app.example.com"
        ));
        assert!(stored_hostname_covers("*.example.com", "app.example.com"));
        assert!(!stored_hostname_covers("*.example.com", "example.com"));
        assert!(!stored_hostname_covers("*.example.com", "a.b.example.com"));
        assert!(!stored_hostname_covers("*.example.com", "app.example.org"));
        assert!(!stored_hostname_covers("*.", "app.example.com"));
        assert!(!stored_hostname_covers(
            "other.example.com",
            "app.example.com"
        ));
    }

    #[tokio::test]
    async fn a_name_served_through_a_wildcard_or_generated_for_an_environment_is_in_use(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::route_table::ApplicationHostUse;
        use temps_entities::project_custom_domains;

        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        set_preview_domain(&test_db, "preview.example.com").await?;
        let (project, environment, deployment) = test_db
            .create_test_project_with_domain("shop.example.com")
            .await?;
        set_subdomain(&test_db, environment.id, "shop-production").await?;
        insert_container(&test_db, deployment.id, "running", Some(9741)).await?;
        project_custom_domains::ActiveModel {
            domain: Set("*.example.com".to_string()),
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            status: Set("active".to_string()),
            redirect_to: Set(None),
            status_code: Set(None),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await?;

        let route_table = CachedPeerTable::new(test_db.db.clone());

        // Stored nowhere as a row: only the wildcard route covers it.
        assert_eq!(
            route_table.application_use_of("app.example.com").await?,
            Some(ApplicationHostUse::LiveRoute),
            "a name the wildcard route serves is in use"
        );
        // Generated from the environment's subdomain, not a domain row either.
        assert_eq!(
            route_table
                .application_use_of(" Shop-Production.preview.example.com. ")
                .await?,
            Some(ApplicationHostUse::LiveRoute),
            "an environment's generated hostname is in use"
        );

        // A wildcard stands for one label, and unrelated names stay free.
        assert_eq!(
            route_table.application_use_of("a.b.example.com").await?,
            None
        );
        assert_eq!(
            route_table.application_use_of("hooks.example.org").await?,
            None
        );
        assert_eq!(route_table.application_use_of("  ").await?, None);
        // The console hostname is already reserved; no application is on it.
        assert_eq!(
            route_table
                .application_use_of("console.example.com")
                .await?,
            None
        );

        Ok(())
    }

    #[tokio::test]
    async fn a_stopped_sleeping_or_not_yet_deployed_environment_still_holds_its_hostname(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::route_table::ApplicationHostUse;
        use temps_entities::environments;

        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        set_preview_domain(&test_db, "preview.example.com").await?;

        // Stopped: its only container exited.
        let (_project, stopped_env, stopped_deployment) = test_db
            .create_test_project_with_domain("stopped.example.com")
            .await?;
        set_subdomain(&test_db, stopped_env.id, "stopped-production").await?;
        insert_container(&test_db, stopped_deployment.id, "exited", Some(9742)).await?;
        insert_environment_domain(&test_db, stopped_env.id, "stopped.example.com").await?;

        // Asleep: an on-demand environment waiting to be woken.
        let (_project, sleeping_env, sleeping_deployment) = test_db
            .create_test_project_with_domain("sleeping.example.com")
            .await?;
        set_subdomain(&test_db, sleeping_env.id, "sleeping-production").await?;
        environments::ActiveModel {
            id: Set(sleeping_env.id),
            sleeping: Set(true),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;
        insert_container(&test_db, sleeping_deployment.id, "exited", Some(9743)).await?;
        insert_environment_domain(&test_db, sleeping_env.id, "sleeping.example.com").await?;

        // Never deployed: no route yet, but the name is promised to it.
        let (_project, draft_env, _draft_deployment) = test_db
            .create_test_project_with_domain("draft.example.com")
            .await?;
        environments::ActiveModel {
            id: Set(draft_env.id),
            subdomain: Set("draft-staging".to_string()),
            current_deployment_id: Set(None),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;

        let route_table = CachedPeerTable::new(test_db.db.clone());

        assert_eq!(
            route_table
                .application_use_of("stopped.example.com")
                .await?,
            Some(ApplicationHostUse::StoppedDeployment)
        );
        assert_eq!(
            route_table
                .application_use_of("sleeping.example.com")
                .await?,
            Some(ApplicationHostUse::SleepingEnvironment)
        );
        assert_eq!(
            route_table
                .application_use_of("sleeping-production.preview.example.com")
                .await?,
            Some(ApplicationHostUse::SleepingEnvironment)
        );
        assert_eq!(
            route_table
                .application_use_of("draft-staging.preview.example.com")
                .await?,
            Some(ApplicationHostUse::EnvironmentHostname)
        );

        // A name under the preview domain that no environment generates.
        assert_eq!(
            route_table
                .application_use_of("hooks.preview.example.com")
                .await?,
            None
        );
        // A deleted environment gives its name back.
        environments::ActiveModel {
            id: Set(draft_env.id),
            deleted_at: Set(Some(chrono::Utc::now())),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;
        assert_eq!(
            route_table
                .application_use_of("draft-staging.preview.example.com")
                .await?,
            None
        );

        Ok(())
    }
}

#[cfg(test)]
mod route_generation_tests {
    // ── One authoritative route generation (issue #1356) ──────────────
    //
    // `route_generation` is the target the worker completion gate waits for
    // every node to ACK, and nodes ACK what the route-sync endpoint of
    // `temps serve` gave them. The split-mode `temps proxy` used to write the
    // same row from its own reload counter, so the target could be a number
    // no worker would ever be given.

    use super::{
        adopt_claimed_generation, claim_route_generation, claim_route_generation_within,
        CachedPeerTable, RouteGenerationError, RouteGenerationRole, ROUTE_GENERATION_CLAIM_TIMEOUT,
    };
    use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
    use std::collections::HashSet;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;
    use temps_test_utils::TestDatabase;

    /// Isolated database, or `None` when Docker is unavailable.
    async fn database_or_skip() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping route generation test: Docker runtime unavailable: {error}");
                None
            }
            Err(error) => panic!("Could not create isolated test database: {error}"),
        }
    }

    async fn persisted(db: &DatabaseConnection) -> Option<i64> {
        db.query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT current FROM route_generation WHERE id = 1".to_string(),
        ))
        .await
        .expect("read route_generation")
        .map(|row| row.try_get::<i64>("", "current").expect("current column"))
    }

    async fn execute(db: &DatabaseConnection, sql: &str) {
        db.execute(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            sql.to_string(),
        ))
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }

    #[test]
    fn adoption_publishes_only_committed_claims_and_never_goes_backwards() {
        let counter = AtomicU64::new(0);
        // The normal case: the claim is ahead, and is used as-is.
        assert_eq!(adopt_claimed_generation(&counter, 41), 41);
        assert_eq!(adopt_claimed_generation(&counter, 42), 42);
        // A claim overtaken by a later one (the retry racing a reload) leaves
        // the later, also committed, number in place and invents none.
        assert_eq!(adopt_claimed_generation(&counter, 7), 42);
        assert_eq!(counter.load(std::sync::atomic::Ordering::Acquire), 42);
        // A claim far ahead (a restored database) is adopted.
        assert_eq!(adopt_claimed_generation(&counter, 1_000), 1_000);
    }

    #[test]
    fn concurrent_adoption_only_ever_publishes_a_claimed_value() {
        let counter = Arc::new(AtomicU64::new(0));
        let handles: Vec<_> = (0..8u64)
            .map(|thread| {
                let counter = counter.clone();
                std::thread::spawn(move || {
                    (0..500u64)
                        .map(|i| {
                            let claimed = i * 8 + thread + 1;
                            (claimed, adopt_claimed_generation(&counter, claimed))
                        })
                        .collect::<Vec<(u64, u64)>>()
                })
            })
            .collect();
        let claimed: HashSet<u64> = (1..=8 * 500).collect();
        for handle in handles {
            let results = handle.join().expect("adopting thread");
            for (mine, published) in &results {
                assert!(
                    published >= mine,
                    "published {published} below claim {mine}"
                );
                assert!(
                    claimed.contains(published),
                    "published {published}, which nobody claimed"
                );
            }
            assert!(
                results.windows(2).all(|pair| pair[0].1 <= pair[1].1),
                "one caller never sees the generation go backwards"
            );
        }
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::Acquire),
            8 * 500,
            "the counter ends at the highest claim"
        );
    }

    #[test]
    fn route_generation_role_defaults_to_authoritative_and_can_be_made_local() {
        let table = CachedPeerTable::new(Arc::new(DatabaseConnection::Disconnected));
        assert_eq!(
            table.route_generation_role(),
            RouteGenerationRole::Authoritative
        );
        table.set_route_generation_role(RouteGenerationRole::Local);
        assert_eq!(table.route_generation_role(), RouteGenerationRole::Local);
    }

    /// A restarted control plane continues the persisted route generation
    /// instead of starting again at 1 below every agent's last ACK, and the
    /// row always equals the generation the snapshot endpoint serves.
    #[tokio::test]
    async fn authoritative_generation_continues_across_restarts() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();

        let first = CachedPeerTable::new(db.clone());
        first.load_routes().await.expect("first load");
        first.load_routes().await.expect("second load");
        assert_eq!(first.current_generation(), 2);
        assert_eq!(persisted(&db).await, Some(2));

        // A previous process got further than this one ever will on its own.
        execute(&db, "UPDATE route_generation SET current = 41 WHERE id = 1").await;
        let restarted = CachedPeerTable::new(db.clone());
        restarted.load_routes().await.expect("load after restart");
        assert_eq!(restarted.current_generation(), 42);
        assert_eq!(persisted(&db).await, Some(42));
        restarted.load_routes().await.expect("reload");
        assert_eq!(restarted.current_generation(), 43);
        assert_eq!(persisted(&db).await, Some(43));

        // A database restored below the running process never takes the
        // numbering backwards: the next claim starts above both.
        execute(&db, "UPDATE route_generation SET current = 3 WHERE id = 1").await;
        restarted.load_routes().await.expect("reload after restore");
        assert_eq!(restarted.current_generation(), 44);
        assert_eq!(persisted(&db).await, Some(44));
    }

    /// The split-mode regression: a `temps proxy` that reloads more often
    /// than `temps serve` must not move the completion gate's target.
    #[tokio::test]
    async fn a_local_table_never_moves_the_persisted_generation() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();

        let serve = CachedPeerTable::new(db.clone());
        let proxy = CachedPeerTable::new(db.clone());
        proxy.set_route_generation_role(RouteGenerationRole::Local);

        serve.load_routes().await.expect("serve load");
        assert_eq!(serve.current_generation(), 1);
        for _ in 0..5 {
            proxy.load_routes().await.expect("proxy load");
        }
        assert_eq!(proxy.current_generation(), 5, "the proxy still counts");
        assert_eq!(
            persisted(&db).await,
            Some(1),
            "the gate's target is still the generation serve gave the workers"
        );

        serve.load_routes().await.expect("serve reload");
        assert_eq!(serve.current_generation(), 2);
        assert_eq!(persisted(&db).await, Some(2));
        // A proxy restart neither continues from nor writes the row.
        let restarted_proxy = CachedPeerTable::new(db.clone());
        restarted_proxy.set_route_generation_role(RouteGenerationRole::Local);
        restarted_proxy.load_routes().await.expect("proxy restart");
        assert_eq!(restarted_proxy.current_generation(), 1);
        assert_eq!(persisted(&db).await, Some(2));
    }

    /// Concurrent claimers (two control-plane replicas, or a racing reload)
    /// each get a distinct generation, and the row ends at the highest one.
    #[tokio::test]
    async fn concurrent_claims_never_collide_or_go_backwards() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();

        let tasks: Vec<_> = (0..32u64)
            .map(|i| {
                let db = db.clone();
                tokio::spawn(async move {
                    let mut claimed = Vec::new();
                    for _ in 0..5 {
                        // Stale and fresh in-memory values alike.
                        claimed.push(
                            claim_route_generation(db.as_ref(), i % 4)
                                .await
                                .expect("claim"),
                        );
                    }
                    claimed
                })
            })
            .collect();
        let mut seen = HashSet::new();
        for task in tasks {
            let claimed = task.await.expect("claim task");
            assert!(
                claimed.windows(2).all(|pair| pair[0] < pair[1]),
                "one claimer's generations must strictly increase: {claimed:?}"
            );
            for value in claimed {
                assert!(seen.insert(value), "generation {value} was claimed twice");
            }
        }
        assert_eq!(seen.len(), 32 * 5);
        let highest = seen.iter().copied().max().expect("claims");
        assert_eq!(persisted(&db).await, Some(highest as i64));

        // Two authoritative tables sharing the row interleave without
        // repeating a number.
        let a = CachedPeerTable::new(db.clone());
        let b = CachedPeerTable::new(db.clone());
        a.load_routes().await.expect("a");
        b.load_routes().await.expect("b");
        a.load_routes().await.expect("a again");
        assert_eq!(b.current_generation(), highest + 2);
        assert_eq!(a.current_generation(), highest + 3);
        assert_eq!(persisted(&db).await, Some(highest as i64 + 3));
    }

    /// Wait until the retry task publishes `expected`.
    async fn wait_for_generation(table: &CachedPeerTable, expected: u64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while table.current_generation() != expected {
            assert!(
                std::time::Instant::now() < deadline,
                "generation stayed at {} instead of reaching {expected}",
                table.current_generation()
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// A reload whose claim fails publishes no generation, so no number a
    /// worker sees can be missing from the row; its routes are live in the
    /// process, and a background retry publishes them once a claim commits.
    #[tokio::test]
    async fn a_failed_claim_publishes_nothing_until_a_retried_claim_commits() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();

        let table = CachedPeerTable::new(db.clone());
        table.load_routes().await.expect("load");
        assert_eq!(table.current_generation(), 1);

        execute(&db, "DELETE FROM route_generation WHERE id = 1").await;
        let missing = claim_route_generation(db.as_ref(), 1)
            .await
            .expect_err("no row to claim from");
        assert!(
            missing
                .to_string()
                .contains("route_generation singleton row (id = 1)"),
            "{missing}"
        );
        for _ in 0..2 {
            let unpublished = table
                .load_routes()
                .await
                .expect_err("a reload without a claimed generation is not complete");
            assert!(
                matches!(
                    unpublished,
                    super::RouteLoadError::GenerationUnpublished {
                        source: RouteGenerationError::MissingRow { previous: 1 },
                        ..
                    }
                ),
                "{unpublished:?}"
            );
            assert!(
                unpublished
                    .to_string()
                    .contains("not yet published to worker nodes"),
                "{unpublished}"
            );
        }
        assert!(table.has_loaded());
        assert_eq!(table.current_generation(), 1, "nothing published");
        assert_eq!(persisted(&db).await, None, "nothing re-creates the row");

        execute(
            &db,
            "INSERT INTO route_generation (id, current) VALUES (1, 0)",
        )
        .await;
        wait_for_generation(&table, 2).await;
        assert_eq!(persisted(&db).await, Some(2));

        table.load_routes().await.expect("load with the row back");
        assert_eq!(table.current_generation(), 3);
        assert_eq!(persisted(&db).await, Some(3));
    }

    /// A stalled database cannot hold a reload's waiters asleep: the claim
    /// gives up within its bound, Postgres cancels it so it never commits,
    /// and the generation is published by the retry once the stall ends.
    #[tokio::test]
    async fn a_stalled_claim_gives_up_without_committing_and_is_retried() {
        use sea_orm::TransactionTrait;
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();

        let table = CachedPeerTable::new(db.clone());
        table.load_routes().await.expect("load");
        assert_eq!(table.current_generation(), 1);

        // Another session holds the row, so every claim waits on its lock.
        let blocker = db.begin().await.expect("blocking transaction");
        blocker
            .execute(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT current FROM route_generation WHERE id = 1 FOR UPDATE".to_string(),
            ))
            .await
            .expect("lock the row");

        let started = std::time::Instant::now();
        let error =
            claim_route_generation_within(db.as_ref(), 1, std::time::Duration::from_millis(200))
                .await
                .expect_err("a claim behind a held lock gives up");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "the claim must give up near its bound, took {:?}",
            started.elapsed()
        );
        assert!(
            matches!(
                error,
                RouteGenerationError::Claim { previous: 1, .. }
                    | RouteGenerationError::Timeout { previous: 1, .. }
            ),
            "{error:?}"
        );

        let started = std::time::Instant::now();
        table
            .load_routes()
            .await
            .expect_err("a reload whose claim stalled is not complete");
        assert!(
            started.elapsed() < ROUTE_GENERATION_CLAIM_TIMEOUT + std::time::Duration::from_secs(3),
            "the reload must not wait on the database beyond the claim bound, took {:?}",
            started.elapsed()
        );
        assert_eq!(table.current_generation(), 1, "nothing published yet");

        blocker.rollback().await.expect("release the row");
        // Had any cancelled claim committed, the retry would land above 2.
        wait_for_generation(&table, 2).await;
        assert_eq!(persisted(&db).await, Some(2));
    }

    /// A claim whose commit fails is not published, and the row is
    /// unchanged; once commits succeed the retry publishes the next value.
    #[tokio::test]
    async fn a_claim_whose_commit_fails_is_never_published() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();
        execute(
            &db,
            "UPDATE route_generation SET current = 100 WHERE id = 1",
        )
        .await;
        // Fails every transaction that changed the row, at COMMIT time.
        execute(
            &db,
            "CREATE FUNCTION fail_route_generation_commit() RETURNS trigger \
             LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic commit failure'; END $$",
        )
        .await;
        execute(
            &db,
            "CREATE CONSTRAINT TRIGGER fail_route_generation_commit AFTER UPDATE ON \
             route_generation DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
             EXECUTE FUNCTION fail_route_generation_commit()",
        )
        .await;

        let error = claim_route_generation(db.as_ref(), 0)
            .await
            .expect_err("an uncommitted claim is an error");
        assert!(
            error.to_string().contains("synthetic commit failure"),
            "{error}"
        );
        assert_eq!(persisted(&db).await, Some(100), "the commit rolled back");

        let table = CachedPeerTable::new(db.clone());
        table
            .load_routes()
            .await
            .expect_err("a reload whose claim did not commit is not complete");
        assert!(table.has_loaded(), "routes are live in this process");
        assert_eq!(table.current_generation(), 0, "nothing published");

        execute(
            &db,
            "DROP TRIGGER fail_route_generation_commit ON route_generation",
        )
        .await;
        wait_for_generation(&table, 101).await;
        assert_eq!(persisted(&db).await, Some(101));
    }

    /// A generation a node has acknowledged is never issued again, even when
    /// the row is below it (for example a database restored from an older
    /// backup), so a worker holding it cannot mistake a new snapshot for one
    /// it already has.
    #[tokio::test]
    async fn a_restarted_process_never_reissues_a_generation_a_node_acknowledged() {
        let Some(database) = database_or_skip().await else {
            return;
        };
        let db = database.db.clone();
        execute(
            &db,
            "UPDATE route_generation SET current = 100 WHERE id = 1",
        )
        .await;
        execute(
            &db,
            "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
             labels, capacity) VALUES ('worker-1', 'synthetic-hash', '127.0.0.1', '10.0.0.2', \
             'worker', 'active', '{}', '{}')",
        )
        .await;
        // The worker acknowledged 101 before the row was set back to 100.
        execute(
            &db,
            "INSERT INTO node_route_state (node_id, applied_generation, health) \
             SELECT id, 101, 'healthy' FROM nodes WHERE name = 'worker-1'",
        )
        .await;

        let restarted = CachedPeerTable::new(db.clone());
        restarted
            .load_routes()
            .await
            .expect("first load after restart");
        assert_eq!(restarted.current_generation(), 102);
        assert_eq!(persisted(&db).await, Some(102));
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    fn meta(address_id: &str, gate: GateKind) -> GatedMeta {
        GatedMeta {
            address_id: address_id.to_string(),
            gate,
            not_before: 100,
            access: None,
        }
    }

    #[test]
    fn console_origin_keeps_only_scheme_and_authority() {
        assert_eq!(
            console_origin("https://Console.Example.test/some/path?x"),
            Some("https://console.example.test".into())
        );
        assert_eq!(
            console_origin("console.example.test"),
            Some("https://console.example.test".into())
        );
        assert_eq!(
            console_origin("http://localho.st:8080/"),
            Some("http://localho.st:8080".into())
        );
        assert_eq!(console_origin("ftp://x"), None);
        assert_eq!(console_origin("https://user@evil.example"), None);
        assert_eq!(console_origin("  "), None);
    }

    #[test]
    fn a_signed_in_address_gets_its_key_url_and_only_its_own_revocations() {
        let mut gated = HashMap::new();
        gated.insert(
            "a.example.test".to_string(),
            meta("custom:1", GateKind::Temps),
        );
        gated.insert(
            "b.example.test".to_string(),
            meta("custom:2", GateKind::Temps),
        );
        let mut revoked = HashMap::new();
        revoked.insert("custom:1".to_string(), vec!["s1".to_string()]);
        revoked.insert("custom:9".to_string(), vec!["s9".to_string()]);
        let policies = build_gate_policies(
            gated,
            Some("pk"),
            Some("https://c.example.test/_temps/gate/authorize"),
            revoked,
            &HashMap::new(),
        );
        let a = policies["a.example.test"]
            .temps
            .clone()
            .expect("temps gate");
        assert_eq!(a.public_key, "pk");
        assert_eq!(a.not_before, 100);
        assert_eq!(a.revoked, vec!["s1".to_string()]);
        let b = policies["b.example.test"]
            .temps
            .clone()
            .expect("temps gate");
        assert!(b.revoked.is_empty());
    }

    #[test]
    fn without_a_key_or_console_url_the_gate_serves_nobody() {
        for (key, url) in [
            (None, Some("https://c/_temps/gate/authorize")),
            (Some("pk"), None),
        ] {
            let mut gated = HashMap::new();
            gated.insert(
                "a.example.test".to_string(),
                meta("custom:1", GateKind::Temps),
            );
            let policies = build_gate_policies(gated, key, url, HashMap::new(), &HashMap::new());
            assert!(policies["a.example.test"].temps.is_none());
        }
        // A gate this version does not implement is never given a Temps part.
        let mut gated = HashMap::new();
        gated.insert(
            "a.example.test".to_string(),
            meta("custom:1", GateKind::Unsupported),
        );
        let policies = build_gate_policies(
            gated,
            Some("pk"),
            Some("u"),
            HashMap::new(),
            &HashMap::new(),
        );
        assert!(policies["a.example.test"].temps.is_none());
        assert_eq!(
            GatedMeta::from_row("custom:1".into(), None, None, None, None).gate,
            GateKind::Unsupported
        );
    }

    #[test]
    fn an_access_address_gets_its_teams_keys_and_its_own_aud() {
        let team = crate::access_keys::AccessTeam {
            issuer: "https://team.cloudflareaccess.com".into(),
            keys: vec![temps_core::gate::AccessKey {
                kid: "k1".into(),
                n: "n".into(),
                e: "AQAB".into(),
            }],
        };
        let teams = HashMap::from([(3, team.clone())]);
        let mut gated = HashMap::new();
        gated.insert(
            "a.example.test".to_string(),
            GatedMeta::from_row(
                "custom:1".into(),
                Some("cloudflare_access"),
                None,
                Some(3),
                Some("aud-a"),
            ),
        );
        // A token that is gone, or no AUD: no Access part, so nobody is let in.
        gated.insert(
            "b.example.test".to_string(),
            GatedMeta::from_row(
                "custom:2".into(),
                Some("cloudflare_access"),
                None,
                Some(9),
                Some("aud-b"),
            ),
        );
        gated.insert(
            "c.example.test".to_string(),
            GatedMeta::from_row(
                "custom:3".into(),
                Some("cloudflare_access"),
                None,
                Some(3),
                None,
            ),
        );
        // A Temps gate never picks up Access fields left on its row.
        gated.insert(
            "d.example.test".to_string(),
            GatedMeta::from_row("custom:4".into(), Some("temps"), None, Some(3), Some("x")),
        );
        let policies = build_gate_policies(gated, Some("pk"), Some("u"), HashMap::new(), &teams);
        let a = policies["a.example.test"].access.clone().expect("access");
        assert_eq!(a.issuer, team.issuer);
        assert_eq!(a.audience, "aud-a");
        assert_eq!(a.keys, team.keys);
        assert!(policies["a.example.test"].temps.is_none());
        assert!(policies["b.example.test"].access.is_none());
        assert!(policies["c.example.test"].access.is_none());
        assert!(policies["d.example.test"].access.is_none());
    }

    #[test]
    fn gate_lookup_is_case_insensitive_and_covers_wildcards() {
        let mut gated = HashMap::new();
        let policy = Arc::new(GatePolicy {
            address_id: "custom:1".into(),
            gate: GateKind::Temps,
            temps: None,
            access: None,
        });
        gated.insert("app.example.test".to_string(), Arc::clone(&policy));
        gated.insert("*.preview.example.test".to_string(), Arc::clone(&policy));
        let none = |_: &str| false;
        assert!(gate_lookup(&gated, "APP.example.test.", none).is_some());
        assert!(gate_lookup(&gated, "x.preview.example.test", none).is_some());
        assert!(gate_lookup(&gated, "other.example.test", none).is_none());
        assert!(gate_lookup(&HashMap::new(), "app.example.test", none).is_none());
        // An ungated exact route under a gated wildcard is not gated, as it
        // is not routed by the wildcard either.
        assert!(gate_lookup(&gated, "api.preview.example.test", |h| {
            h == "api.preview.example.test"
        })
        .is_none());
        // An exact gated address stays gated whatever else routes there.
        assert!(gate_lookup(&gated, "app.example.test", |_| true).is_some());
    }
}
