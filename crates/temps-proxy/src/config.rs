// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub address: String,
    pub console_address: String,
    /// Listener that serves only the console's public routes (ADR-051): health
    /// probes and the unauthenticated-by-session receivers under `/api`
    /// (tracking, provider webhooks, ingest). Requests for the public ingress
    /// hostname, requests the admin gate denies, and public ingest paths on
    /// any host are sent here instead of to `console_address`, so they cannot
    /// reach an admin handler or the dashboard whatever their path.
    ///
    /// `None` when no such listener exists (a split `temps proxy` started
    /// without `--console-ingress-address`): the proxy then keeps the earlier
    /// behaviour, a 404 for gate-denied requests and `console_address` for
    /// public ingest paths.
    pub console_ingress_address: Option<String>,
    /// Proxy-owned loopback service for authenticated worker DNS sync.
    /// `None` keeps the routes on the console, used when cluster DNS is off.
    pub internal_dns_sync_address: Option<String>,
    pub tls_address: Option<String>,
    pub preview_domain: Option<String>, // e.g., "preview.example.com"
    /// When true, HTTP requests are served directly without redirecting to HTTPS.
    /// Useful for local development without TLS certificates.
    pub disable_https_redirect: bool,
    /// On-demand HTTP-01 TLS certificate manager (ADR-018). `None` (default)
    /// disables on-demand issuance entirely — the proxy's TLS callback behaves
    /// exactly as before, returning `Ok(None)` with no side effect when no cert
    /// is found. When wired (only when `on_demand_tls_enabled` is set in
    /// settings), the TLS callback asks this manager to provision a cert in the
    /// background for allowlisted, stable, in-zone hostnames.
    pub on_demand_cert_manager: Option<Arc<crate::on_demand_cert::OnDemandCertManager>>,
    /// Startup state of the console running in this same process
    /// (`temps serve`). When set, requests forwarded to `console_address`
    /// while the console failed to start (or is still starting) get a status
    /// page explaining why instead of a generic 503. `None` for the split
    /// `temps proxy` process, which cannot observe a separate console.
    pub console_startup: Option<Arc<temps_core::console_startup::ConsoleStartupState>>,
    /// Whether this proxy also samples the machine-wide `node.*` series
    /// (CPU, memory, disk, network). Only the single-process `temps serve`
    /// sets it: in split topology the console samples the host, which is
    /// also the only process a console-only deployment runs, and a split
    /// proxy reports just its own file descriptors.
    pub host_metrics: bool,
    /// The control plane's tunnel origin (ADR-107 D3): a loopback listener
    /// the control plane's own tunnel connectors forward to. Only the
    /// single-process `temps serve` sets it; the proxy binds the listener
    /// at startup and records the port here.
    pub tunnel_origin: Option<Arc<temps_core::tunnel_origin::ControlPlaneTunnelOrigin>>,
    /// The control plane's private ingress (ADR-115 D3): where node `0`'s
    /// private addresses are served, once the operator consents. Only the
    /// single-process `temps serve` sets it; the proxy records what its
    /// listeners bound here.
    pub private_ingress: Option<Arc<temps_core::private_ingress::ControlPlanePrivateIngress>>,
    /// Turns true once the proxy service holds every listener it was given,
    /// bound by this process. `temps serve` shares it with its self-updater,
    /// which reports an update as succeeded only after that (issue #2251).
    pub listeners_bound: Option<crate::fatal_service::ListenersBound>,
    /// Where this process stands in a self-update socket handoff (ADR-130).
    /// `None` — every ordinary start — binds its own listeners and hands
    /// nothing over.
    pub graceful_upgrade: Option<GracefulUpgrade>,
}

/// One side of Pingora's graceful upgrade, as a self-update handoff uses it
/// (ADR-130).
///
/// Both processes name the same `socket_path`; only the successor sets
/// `receive`. Cloned into the Pingora options rather than read from a config
/// file, because the path is per attempt: it lives in a directory the
/// updater creates and removes, so a stale socket can never make an
/// unrelated start try to take over listeners nobody is holding.
#[derive(Clone)]
pub struct GracefulUpgrade {
    /// Take the listening sockets from the predecessor over `socket_path`
    /// instead of binding them. Only ever true in a process started with
    /// `temps serve --successor`.
    pub receive: bool,
    /// Absolute path of the unix socket the transfer uses.
    pub socket_path: String,
    /// Called in a successor immediately before it waits on the socket, so
    /// the predecessor is told to send only once this process is there to
    /// receive. `None` in the predecessor, which has nothing to announce.
    pub before_receive: Option<Arc<dyn Fn() + Send + Sync>>,
    /// The tunnel-origin address the predecessor holds (ADR-107 D3), when it
    /// holds one.
    ///
    /// A successor claims it by address instead of choosing its own: Pingora
    /// matches inherited sockets by their bind address, and the predecessor
    /// still holds this port while the successor starts, so a fresh
    /// "first bindable" search would pick a different one — leaving the
    /// inherited socket unclaimed with no acceptor, and moving the origin
    /// one port further on every update.
    pub inherited_tunnel_origin: Option<std::net::SocketAddr>,
}

impl std::fmt::Debug for GracefulUpgrade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GracefulUpgrade")
            .field("receive", &self.receive)
            .field("socket_path", &self.socket_path)
            .field("before_receive", &self.before_receive.is_some())
            .field("inherited_tunnel_origin", &self.inherited_tunnel_origin)
            .finish()
    }
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            address: "127.0.0.1:8080".to_string(),
            console_address: "127.0.0.1:3000".to_string(),
            console_ingress_address: None,
            internal_dns_sync_address: None,
            tls_address: None,
            preview_domain: Some("localhost".to_string()), // Default for local development
            disable_https_redirect: false,
            on_demand_cert_manager: None,
            console_startup: None,
            host_metrics: false,
            tunnel_origin: None,
            private_ingress: None,
            listeners_bound: None,
            graceful_upgrade: None,
        }
    }
}
