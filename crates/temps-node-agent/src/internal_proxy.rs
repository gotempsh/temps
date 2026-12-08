// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Worker HTTP proxy shared by private overlay and opt-in public ingress.
//!
//! Containers on this worker resolve `<env>.<project>.temps.local` to
//! the bridge gateway IP via the per-node Hickory resolver. They open a
//! plain HTTP connection on `:80`, which nftables redirects to this proxy's
//! own port (ADR-098). This module is what answers.
//!
//! ## Routing decision
//!
//! Every decision is read from [`crate::route_store::RouteStore`],
//! which the [`crate::route_sync_client::RouteSyncClient`] mirrors
//! from the CP. There is no DB call on the request path; lookup is
//! `HashMap::get` under a brief read lock.
//!
//! ## Backend selection
//!
//! Random pick from the host's healthy backend list. No connection
//! affinity in v1 — most internal traffic is short-lived HTTP and
//! distributing each request independently keeps the math simple. If
//! one worker is down, only ~1/N of requests fail until the next
//! sync round drops it from the list; the client retries and lands on
//! a different backend on the next try.
//!
//! ## Hop-by-hop headers
//!
//! Stripped per RFC 7230 §6.1: `connection`, `keep-alive`,
//! `proxy-authenticate`, `proxy-authorization`, `te`, `trailers`,
//! `transfer-encoding`, `upgrade`. The proxy adds standard
//! `x-forwarded-*` headers and a `x-temps-deployment-id` for log
//! correlation.
//!
//! ## Errors mapped to HTTP
//!
//! - No matching host → `404` with explanatory body.
//! - Host has no healthy backends → `503`.
//! - Upstream connection failure → `502`, retried up to 3 times against
//!   different backends before giving up.
//! - Upstream timeout → `504`.
//!
//! ## Listen scope
//!
//! The private listener binds only to the bridge address, on the proxy's own
//! port; containers' port-80 calls are redirected to it (ADR-098,
//! [`crate::internal_routing`]). Public ingress reuses
//! the routing and streaming code through [`public_router`], but its caller
//! identity, host/SNI checks, connection limits, ACME budget, and forwarding
//! metadata come from the explicitly configured public listeners.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use parking_lot::RwLock;
use rand::prelude::SliceRandom;
use tokio::net::TcpListener;
use tokio::sync::{watch, Notify, Semaphore};
use tracing::{debug, error, info, warn};

use crate::internal_access::{
    sandbox_denied, AccessDecision, DenyReason, Recheck, CROSS_PROJECT_DENIED,
};
use crate::route_store::{RouteEntry, SharedRouteStore};
use crate::worker_metrics::RequestRecorder;

#[derive(Clone, Debug)]
pub(crate) struct PublicTlsSni(pub String);

#[derive(Clone)]
pub(crate) struct PublicAcmeConfig {
    pub control_plane_url: String,
    /// Client for the control plane (trusts the cluster CA when the control
    /// plane is reached over the mesh).
    pub client: reqwest::Client,
    pub node_id: i32,
    pub node_token: String,
}

#[derive(Clone, Copy)]
pub(crate) struct PublicPeer(pub SocketAddr);

/// The visitor's TLS fingerprint (ADR 066, D4): computed by the public
/// HTTPS listener, or taken from a tunnel connector's header over
/// loopback. Shield reads it for the visitor identity and its JA4 lists.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PublicClientFingerprint(pub temps_shield::ja4::ClientFingerprint);

#[derive(Clone)]
pub(crate) struct PublicConnectionPermit(pub Arc<tokio::sync::OwnedSemaphorePermit>);

const PUBLIC_TUNNEL_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const PUBLIC_TUNNEL_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const ACME_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const ACME_CACHE_CAPACITY: usize = 256;
const ACME_POSITIVE_CACHE_TTL: Duration = Duration::from_secs(60);
const ACME_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(10);
const ACME_GCRA_PERIOD_MICROS: u64 = 500_000;
const ACME_GCRA_BURST_TOLERANCE_MICROS: u64 = 1_500_000;

/// Hop-by-hop headers per RFC 7230 §6.1. Lowercased so comparison is
/// trivial (axum normalises, but be explicit).
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
    "host",
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "x-temps-deployment-id",
    // Only the signed-in gate says who is signed in (ADR 065 D8): a client's
    // own copies are dropped on every listener, and an admitted request gets
    // the gate's from `GateIdentity`.
    "x-temps-user",
    "x-temps-user-email",
];

/// Who the signed-in gate admitted, attached to the request so both
/// forwarding paths (plain and upgrade) add the identity headers after
/// stripping the client's.
#[derive(Clone)]
struct GateIdentity(Vec<(&'static str, HeaderValue)>);

/// The JA4 headers of ADR 066 D4. A worker reads none of them from a
/// visitor, so none reaches an app, where it could pass for one the
/// platform vouched for.
fn is_forwarded_ja4_header(name: &str) -> bool {
    temps_shield::ja4::FORWARDED_JA4_HEADERS.contains(&name)
}

/// Per-attempt upstream timeout. Internal-zone calls are between
/// containers on the same overlay; if 30s isn't enough something is
/// already wrong elsewhere.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a listener that takes visitors' traffic waits for a backend to
/// accept a connection, as on the control plane's proxy. A backend behind a
/// broken link drops packets instead of refusing them, so this is how long a
/// visitor waits before a stored copy or a 504 answers (ADR-119 D3).
const PUBLIC_UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PUBLIC_UPSTREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum upstream retry attempts (across distinct backends) on
/// connect failure before returning 502.
const MAX_RETRIES: usize = 3;

/// Caller identity is derived from Docker's current network attachments. Keep
/// the acceptance window short so a recycled bridge IP cannot retain the
/// previous container's project identity.
const IDENTITY_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const IDENTITY_MAX_AGE: Duration = Duration::from_secs(3);
const IDENTITY_INSPECTION_PROJECT_BURST: usize = 16;
const IDENTITY_INSPECTION_PROJECT_REFILL: usize = 8;
const IDENTITY_INSPECTION_REFILL_INTERVAL: Duration = Duration::from_millis(125);
const IDENTITY_INSPECTION_PROJECT_CONCURRENCY: usize = 2;
const IDENTITY_INSPECTION_GLOBAL_CONCURRENCY: usize = 32;
const IDENTITY_INSPECTION_QUEUE_TIMEOUT: Duration = Duration::from_millis(100);
const IDENTITY_INSPECTION_TIMEOUT: Duration = Duration::from_millis(500);

struct CallerIdentitySnapshot {
    identities: HashMap<IpAddr, String>,
    /// The sandbox each egress proxy's address on the egress network serves
    /// (ADR 105). Only that address: a sandbox's requests leave its egress
    /// proxy from there.
    sandboxes: HashMap<IpAddr, Arc<str>>,
    refreshed_at: Instant,
}

impl CallerIdentitySnapshot {
    fn new(identities: HashMap<IpAddr, String>) -> Self {
        Self::from_sources(SourceIdentities {
            containers: identities,
            sandboxes: HashMap::new(),
        })
    }

    fn from_sources(sources: SourceIdentities) -> Self {
        Self {
            identities: sources.containers,
            sandboxes: sources.sandboxes,
            refreshed_at: Instant::now(),
        }
    }

    fn clear(&mut self) {
        self.identities.clear();
        self.sandboxes.clear();
    }
}

/// What the local Docker daemon says owns each source address.
#[derive(Debug, Default)]
struct SourceIdentities {
    containers: HashMap<IpAddr, String>,
    sandboxes: HashMap<IpAddr, Arc<str>>,
}

/// The container that owns a request's source address, and the sandbox it is
/// the egress proxy of, when it is one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CallerCandidate {
    container_id: String,
    sandbox: Option<Arc<str>>,
}

struct InspectionQuota {
    tokens: Arc<Semaphore>,
    concurrency: Arc<Semaphore>,
}

impl InspectionQuota {
    fn new() -> Self {
        Self {
            tokens: Arc::new(Semaphore::new(IDENTITY_INSPECTION_PROJECT_BURST)),
            concurrency: Arc::new(Semaphore::new(IDENTITY_INSPECTION_PROJECT_CONCURRENCY)),
        }
    }
}

/// Shared HTTP client + route store for the proxy's request handler.
struct ProxyState {
    client: reqwest::Client,
    /// How long a backend has to accept a connection: `client` is built
    /// with it, and the upgrade path dials with it.
    connect_timeout: Duration,
    store: SharedRouteStore,
    docker: Option<bollard::Docker>,
    inspection_quotas: Arc<RwLock<HashMap<Recheck, Arc<InspectionQuota>>>>,
    inspection_concurrency: Arc<Semaphore>,
    caller_identities: Arc<RwLock<CallerIdentitySnapshot>>,
    public_mode: bool,
    /// The private listener (ADR 064 D5): serves only private addresses,
    /// to TCP peers inside each address's range.
    private_mode: bool,
    forwarded_proto: &'static str,
    /// HTTPS listeners check the TLS server name against Host. A tunnel
    /// origin is told `https` by the provider, which terminated TLS, so it
    /// has no server name to check.
    require_sni: bool,
    /// The loopback origin a tunnel connector forwards to (ADR 058). The
    /// only listener that may serve a Cloudflare Access address, since
    /// Access only sees tunnel traffic (ADR 065 D9).
    tunnel_origin: bool,
    acme: Option<PublicAcmeConfig>,
    acme_relay: Arc<AcmeRelayState>,
    /// A Serve socket (ADR 065 D3): serves its one address, and is the only
    /// listener that passes tailnet identity headers on.
    serve: Option<Arc<ServeSocket>>,
    /// Who a tailnet visitor is (ADR 065 D6): on a Serve socket and the
    /// private listener, for `tailnet_users` addresses. `None` elsewhere,
    /// and a `tailnet_users` route without it admits nobody.
    tailnet: Option<Arc<crate::tailnet_identity::TailnetIdentity>>,
    /// The edge cache (ADR-119 D3): on the direct public listeners only,
    /// and used only while the route snapshot turns it on.
    cache: Option<Arc<crate::edge_cache::EdgeCache>>,
}

/// The tailnet login an admitted `tailnet_users` request is from (ADR 065
/// D6), passed to the app as `x-temps-user-login` after every client copy
/// of it is dropped.
#[derive(Clone, Debug)]
pub(crate) struct AdmittedLogin(pub String);

/// One address's Serve socket (ADR 065 D3). The socket names the address;
/// nothing in the request can name another.
pub struct ServeSocket {
    pub address_id: String,
    /// A request with `Tailscale-Funnel-Request` reached it: the address is
    /// public through Funnel. Reported, and cleared only when the agent sees
    /// Funnel off.
    pub funnel_seen: AtomicBool,
    /// The Serve entry has `AllowFunnel`: every request is refused.
    pub funnel_on: AtomicBool,
}

impl ServeSocket {
    pub fn new(address_id: impl Into<String>) -> Self {
        Self {
            address_id: address_id.into(),
            funnel_seen: AtomicBool::new(false),
            funnel_on: AtomicBool::new(false),
        }
    }
}

#[derive(Clone)]
struct AcmeCacheEntry {
    value: Option<String>,
    expires_at: Instant,
}

struct AcmeRelayState {
    started_at: Instant,
    theoretical_arrival_micros: AtomicU64,
    cache: arc_swap::ArcSwap<HashMap<String, AcmeCacheEntry>>,
    concurrency: Semaphore,
}

impl AcmeRelayState {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            theoretical_arrival_micros: AtomicU64::new(0),
            cache: arc_swap::ArcSwap::from_pointee(HashMap::new()),
            concurrency: Semaphore::new(2),
        }
    }

    fn try_take(&self) -> bool {
        self.try_take_at(duration_micros(self.started_at.elapsed()))
    }

    fn try_take_at(&self, now_micros: u64) -> bool {
        loop {
            let current = self.theoretical_arrival_micros.load(Ordering::Acquire);
            if current > now_micros.saturating_add(ACME_GCRA_BURST_TOLERANCE_MICROS) {
                return false;
            }
            let next = current
                .max(now_micros)
                .saturating_add(ACME_GCRA_PERIOD_MICROS);
            if self
                .theoretical_arrival_micros
                .compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }
}

fn duration_micros(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

/// Spawn the private listener on `addr` (a port of the bridge address, see
/// [`crate::internal_routing`]). Returns once the listener is bound; the
/// request loop and its identity tasks run in the background until `stop`
/// turns true or its sender is dropped. A watch value, not a `Notify`: the
/// supervisor releases the fallback listener while it is running, and a
/// stop must not be missed because a task was between two waits.
pub(crate) async fn spawn(
    addr: SocketAddr,
    store: SharedRouteStore,
    docker: bollard::Docker,
    stop: watch::Receiver<bool>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let listener = TcpListener::bind(addr).await?;
    info!(%addr, "internal edge proxy listening");

    let client = temps_core::http_client::client_builder()
        .timeout(UPSTREAM_TIMEOUT)
        // No redirect-following: internal traffic should be
        // self-contained, and following a redirect to a public URL
        // from inside the overlay is a foot-gun.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let initial_identities = load_source_identities(&docker)
        .await
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let caller_identities = Arc::new(RwLock::new(CallerIdentitySnapshot::from_sources(
        initial_identities,
    )));
    let inspection_quotas = Arc::new(RwLock::new(HashMap::new()));
    let state = Arc::new(ProxyState {
        client,
        connect_timeout: UPSTREAM_TIMEOUT,
        store,
        docker: Some(docker.clone()),
        inspection_quotas: Arc::clone(&inspection_quotas),
        inspection_concurrency: Arc::new(Semaphore::new(IDENTITY_INSPECTION_GLOBAL_CONCURRENCY)),
        caller_identities: Arc::clone(&caller_identities),
        public_mode: false,
        private_mode: false,
        require_sni: false,
        tunnel_origin: false,
        forwarded_proto: "http",
        acme: None,
        acme_relay: Arc::new(AcmeRelayState::new()),
        serve: None,
        tailnet: None,
        cache: None,
    });
    let app = axum::Router::new().fallback(handle).with_state(state);

    let mut identity_stop = stop.clone();
    tokio::spawn(async move {
        loop {
            let options = bollard::query_parameters::EventsOptionsBuilder::new().build();
            let mut events = docker.events(Some(options));
            let mut interval = tokio::time::interval(IDENTITY_REFRESH_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            let reconnect = loop {
                tokio::select! {
                    _ = stopped(&mut identity_stop) => return,
                    _ = interval.tick() => {
                        refresh_source_identities(&docker, &caller_identities).await;
                    }
                    event = events.next() => match event {
                        Some(Ok(event)) if identity_event_requires_refresh(&event) => {
                            // Invalidate before reloading so an IP released by
                            // this event cannot retain its old project identity.
                            caller_identities.write().clear();
                            refresh_source_identities(&docker, &caller_identities).await;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(error)) => {
                            caller_identities.write().clear();
                            warn!(%error, "Docker event stream failed; denying workload traffic until reconnect");
                            break true;
                        }
                        None => {
                            caller_identities.write().clear();
                            warn!("Docker event stream ended; denying workload traffic until reconnect");
                            break true;
                        }
                    }
                }
            };

            if reconnect {
                tokio::select! {
                    _ = stopped(&mut identity_stop) => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    });

    let mut budget_stop = stop.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(IDENTITY_INSPECTION_REFILL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = stopped(&mut budget_stop) => return,
                _ = interval.tick() => {
                    let quotas = inspection_quotas.read().values().cloned().collect::<Vec<_>>();
                    for quota in quotas {
                        let missing = IDENTITY_INSPECTION_PROJECT_BURST
                            .saturating_sub(quota.tokens.available_permits());
                        quota.tokens.add_permits(
                            missing.min(IDENTITY_INSPECTION_PROJECT_REFILL),
                        );
                    }
                }
            }
        }
    });

    // The supervisor watches this task: it ends only when told to stop, or
    // when the server fails, and then the supervisor starts it again.
    let server = tokio::spawn(async move {
        let server = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let mut stop = stop;
            stopped(&mut stop).await;
            info!(%addr, "internal edge proxy shutting down");
        });
        if let Err(e) = server.await {
            error!(%addr, error = %e, "internal edge proxy exited with error");
        }
    });
    Ok(server)
}

/// Resolves once `stop` is true or its sender is gone.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

/// Set on what the private listener refuses, so the worker's inside check
/// (ADR 064 D7) tells the listener's own refusal from the app's answer.
pub(crate) const PRIVATE_REFUSAL_HEADER: &str = "x-temps-private-ingress";

/// Whether a private address answers `peer`: inside the address's range, and
/// admitted by this worker's consent as it is now, so a peer the operator has
/// since stopped admitting is refused on routes applied before the change too.
fn private_peer_allowed(
    store: &crate::route_store::RouteStore,
    peer: Option<std::net::IpAddr>,
    range: &str,
) -> bool {
    peer.is_some_and(|ip| {
        temps_core::worker_ingress::ip_in_range(ip, range) && store.private_admits(ip)
    })
}

fn private_refusal(status: StatusCode, reason: &'static str, message: &str) -> Response {
    let mut response = error_body(status, message);
    response.headers_mut().insert(
        HeaderName::from_static(PRIVATE_REFUSAL_HEADER),
        HeaderValue::from_static(reason),
    );
    response
}

/// Mark an admitted `tailnet_users` request with its login, or give the
/// `403 not-allowed` answer, with why, for a refused one (ADR 065 D6).
fn admit(req: &mut Request, verdict: crate::tailnet_identity::Verdict) -> Option<Response> {
    match verdict {
        crate::tailnet_identity::Verdict::Admit { login } => {
            if let Some(login) = login {
                req.extensions_mut().insert(AdmittedLogin(login));
            }
            None
        }
        crate::tailnet_identity::Verdict::Refuse(message) => Some(private_refusal(
            StatusCode::FORBIDDEN,
            "not-allowed",
            &message,
        )),
    }
}

/// The private listener (ADR 064 D5). Only addresses whose audience is
/// private, each only to a TCP peer inside its range: the peer comes from
/// the accepted connection, never from a forwarded header. Port 80 only
/// redirects to HTTPS.
async fn handle_private(state: &ProxyState, mut req: Request) -> Response {
    let Some(host) = extract_host(req.headers()) else {
        return error_body(StatusCode::BAD_REQUEST, "missing or malformed Host header");
    };
    if state.forwarded_proto == "https"
        && req
            .extensions()
            .get::<PublicTlsSni>()
            .map(|sni| sni.0.as_str())
            != Some(host.as_str())
    {
        return error_body(
            StatusCode::MISDIRECTED_REQUEST,
            "TLS server name does not match Host",
        );
    }
    let Some(private) = state.store.lookup_private(&host) else {
        return private_refusal(
            StatusCode::NOT_FOUND,
            "no-route",
            "no private route for this host",
        );
    };
    let peer = req.extensions().get::<PublicPeer>().map(|peer| peer.0.ip());
    if !private_peer_allowed(&state.store, peer, &private.range) {
        return private_refusal(
            StatusCode::FORBIDDEN,
            "outside-range",
            "this address is only for its private network",
        );
    }
    if state.forwarded_proto == "http" {
        let path = req
            .uri()
            .path_and_query()
            .map(|p| p.as_str())
            .unwrap_or("/");
        let mut response = StatusCode::PERMANENT_REDIRECT.into_response();
        if let Ok(location) = HeaderValue::from_str(&format!("https://{host}{path}")) {
            response
                .headers_mut()
                .insert(axum::http::header::LOCATION, location);
        }
        return response;
    }
    // ADR 065 D6: `tailnet_users` asks tailscaled who the TCP peer is.
    if let Some(principals) = &private.principals {
        let verdict = match (&state.tailnet, peer) {
            (Some(identity), Some(peer)) => identity.admit_peer(principals, peer).await,
            _ => crate::tailnet_identity::Verdict::Refuse(
                temps_core::tailnet::messages::IDENTITY_UNREADABLE.to_string(),
            ),
        };
        if let Some(response) = admit(&mut req, verdict) {
            return response;
        }
    }
    if let Some(recorder) = req.extensions().get::<RequestRecorder>() {
        recorder.mark_project();
    }
    let entry = private.route;
    if entry.backends.is_empty() {
        return error_body(StatusCode::SERVICE_UNAVAILABLE, "no live backends");
    }
    if is_upgrade_request(req.headers()) {
        return proxy_upgrade(
            &entry,
            req,
            state.forwarded_proto,
            false,
            state.connect_timeout,
        )
        .await;
    }
    proxy_with_retries(state, &entry, req, MAX_RETRIES).await
}

/// A Serve socket (ADR 065 D3). Only tailscaled can connect (the socket is in
/// a `0700 root` directory), so what it sets is trusted here and nowhere
/// else: `X-Forwarded-For` is the visitor, and `Tailscale-User-*` pass on.
/// The address comes from the socket: `Host` is rewritten to its name and
/// `X-Forwarded-Host` is ignored.
async fn handle_serve(state: &ProxyState, socket: &ServeSocket, mut req: Request) -> Response {
    if req.headers().contains_key("tailscale-funnel-request") {
        if !socket.funnel_seen.swap(true, Ordering::AcqRel) {
            warn!(address_id = %socket.address_id, "a Tailscale Funnel request reached a private address; refusing it");
        }
        return private_refusal(
            StatusCode::FORBIDDEN,
            "funnel",
            "this private address is not served through Tailscale Funnel",
        );
    }
    if socket.funnel_on.load(Ordering::Acquire) {
        return private_refusal(
            StatusCode::FORBIDDEN,
            "funnel",
            "this private address is on Tailscale Funnel, which makes it public; it is not served until Funnel is off",
        );
    }
    let Some(entry) = state.store.lookup_serve(&socket.address_id) else {
        return private_refusal(
            StatusCode::NOT_FOUND,
            "no-route",
            "no private route for this address",
        );
    };
    let Some(route) = entry.route else {
        return private_refusal(
            StatusCode::NOT_FOUND,
            "no-route",
            "no private route for this address",
        );
    };
    // tailscaled replaces any client copy with the one address it saw; the
    // last value is that one.
    let visitor = req
        .headers()
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .and_then(|value| value.trim().parse::<IpAddr>().ok());
    let Some(visitor) = visitor else {
        // No visitor: only the agent's own inside check asks without one.
        if req.uri().path() == temps_core::tailnet::SERVE_PROBE_PATH {
            let mut response = (StatusCode::OK, socket.address_id.clone()).into_response();
            response.headers_mut().insert(
                HeaderName::from_static(PRIVATE_REFUSAL_HEADER),
                HeaderValue::from_static("probe"),
            );
            return response;
        }
        return private_refusal(
            StatusCode::BAD_REQUEST,
            "no-visitor",
            "the request did not come through tailscaled",
        );
    };
    if !temps_core::tailnet::is_tailscale_ip(visitor) {
        return private_refusal(
            StatusCode::FORBIDDEN,
            "outside-range",
            "this address is only for its tailnet",
        );
    }
    match HeaderValue::from_str(&entry.hostname) {
        Ok(host) => {
            req.headers_mut().insert(axum::http::header::HOST, host);
        }
        Err(_) => {
            return private_refusal(
                StatusCode::NOT_FOUND,
                "no-route",
                "no private route for this address",
            )
        }
    }
    req.extensions_mut()
        .insert(PublicPeer(SocketAddr::new(visitor, 0)));
    // ADR 065 D6: `tailnet_users` reads tailscaled's login header here,
    // and only here.
    if let Some(principals) = &entry.principals {
        let verdict = match &state.tailnet {
            Some(identity) => {
                identity
                    .admit_serve(
                        principals,
                        req.headers().get("tailscale-user-login"),
                        visitor,
                    )
                    .await
            }
            None => crate::tailnet_identity::Verdict::Refuse(
                temps_core::tailnet::messages::IDENTITY_UNREADABLE.to_string(),
            ),
        };
        if let Some(response) = admit(&mut req, verdict) {
            return response;
        }
    }
    if let Some(recorder) = req.extensions().get::<RequestRecorder>() {
        recorder.mark_project();
    }
    if route.backends.is_empty() {
        return error_body(StatusCode::SERVICE_UNAVAILABLE, "no live backends");
    }
    if is_upgrade_request(req.headers()) {
        return proxy_upgrade(&route, req, "https", true, state.connect_timeout).await;
    }
    proxy_with_retries(state, &route, req, MAX_RETRIES).await
}

async fn handle(State(state): State<Arc<ProxyState>>, mut req: Request) -> Response {
    // ADR 065 D8: the gate's identity headers are set only for a request it
    // admitted, never taken from a client, on every listener including a
    // Serve socket. Tailnet identity is filtered where requests are
    // forwarded (`forwards_header`, D3).
    temps_core::gate::strip_identity_headers(req.headers_mut());
    if let Some(socket) = state.serve.clone() {
        return handle_serve(&state, &socket, req).await;
    }
    if state.private_mode {
        return handle_private(&state, req).await;
    }
    // Reachability check from the control plane (ADR 058 D7): answered on the
    // public HTTP listener before any host routing, since the check dials the
    // bare address.
    if state.public_mode && state.forwarded_proto == "http" {
        if let (Some(nonce), Some(acme)) = (
            req.uri()
                .path()
                .strip_prefix(temps_core::worker_ingress::PROBE_PATH_PREFIX),
            state.acme.as_ref(),
        ) {
            if !temps_core::worker_ingress::is_probe_nonce(nonce) {
                return error_body(StatusCode::BAD_REQUEST, "malformed probe");
            }
            use sha2::Digest;
            let token_hash = hex::encode(sha2::Sha256::digest(acme.node_token.as_bytes()));
            return (
                StatusCode::OK,
                temps_core::worker_ingress::probe_answer(&token_hash, nonce),
            )
                .into_response();
        }
    }
    let host = match extract_host(req.headers()) {
        Some(h) => h,
        None => {
            return error_body(StatusCode::BAD_REQUEST, "missing or malformed Host header");
        }
    };

    if state.public_mode {
        if state.forwarded_proto == "https"
            && state.require_sni
            && req
                .extensions()
                .get::<PublicTlsSni>()
                .map(|sni| sni.0.as_str())
                != Some(host.as_str())
        {
            return error_body(
                StatusCode::MISDIRECTED_REQUEST,
                "TLS server name does not match Host",
            );
        }
        if state.forwarded_proto == "http"
            && req.uri().path().starts_with("/.well-known/acme-challenge/")
        {
            return proxy_acme_challenge(&state, &host, req).await;
        }
        let entry = match state.store.lookup_public(&host) {
            Some(entry) => entry,
            None => return error_body(StatusCode::NOT_FOUND, "no public route for this host"),
        };
        if let Some(recorder) = req.extensions().get::<RequestRecorder>() {
            recorder.mark_project();
        }
        // Shield (ADR 066, D10, I5): before the sign-in gate and anything
        // else, with the visitor the listener resolved. A host without
        // Shield settings goes on as before.
        let shield = state.store.shield();
        let visitor = crate::shield::Visitor {
            ip: req
                .extensions()
                .get::<PublicPeer>()
                .map(|peer| peer.0.ip())
                .or_else(|| {
                    // The tunnel origin's peer is the connector, never the
                    // visitor.
                    (!state.tunnel_origin)
                        .then(|| req.extensions().get::<ConnectInfo<SocketAddr>>())
                        .flatten()
                        .map(|peer| peer.0.ip())
                }),
            fingerprint: req
                .extensions()
                .get::<PublicClientFingerprint>()
                .map(|fingerprint| fingerprint.0),
            tls: state.forwarded_proto == "https",
        };
        let shielded = match crate::shield::guard(shield, &host, req, visitor).await {
            Ok((request, applied)) => {
                req = request;
                applied
            }
            Err(response) => return response,
        };
        // Signed-in addresses (ADR 065 D8): the gate answers before anything
        // reaches the app. Routes without a gate are not affected.
        if let Some(policy) = entry.gate.as_ref() {
            let method = req.method().clone();
            let uri = req.uri().clone();
            match crate::gate::enforce(
                policy,
                &host,
                state.forwarded_proto == "https",
                state.tunnel_origin,
                &method,
                &uri,
                req.headers_mut(),
            )
            .await
            {
                crate::gate::Enforced::Respond(response) => return response,
                crate::gate::Enforced::Admit(identity) => {
                    req.extensions_mut().insert(GateIdentity(identity));
                }
            }
        }
        // The edge cache (ADR-119 D3): after Shield, and never for a
        // signed-in address, whose responses are for one visitor.
        let cache = state.cache.as_ref().filter(|_| {
            entry.gate.is_none()
                && crate::edge_cache::policy::request_is_candidate(req.method(), req.headers())
                && state.store.edge_cache_enabled()
        });
        let mut response = match cache {
            Some(cache) => cached_or_forward(&state, cache, &host, &entry, req).await,
            None if entry.backends.is_empty() => {
                return error_body(StatusCode::SERVICE_UNAVAILABLE, "no live backends");
            }
            None if is_upgrade_request(req.headers()) => {
                proxy_upgrade(
                    &entry,
                    req,
                    state.forwarded_proto,
                    false,
                    state.connect_timeout,
                )
                .await
            }
            None => proxy_with_retries(&state, &entry, req, MAX_RETRIES).await,
        };
        if let Some(applied) = shielded {
            applied.record_status(response.status());
        }
        if entry.gate.is_some() {
            // The app may neither pass for the gate nor touch its cookies.
            temps_core::gate::strip_gate_response_headers(response.headers_mut());
        }
        return response;
    }

    // Reject non-temps.local up front. The proxy is not a generic
    // forwarder; matching only our internal zone makes accidental
    // misconfiguration (e.g. someone CNAME'd a public name to our
    // bridge) fail loudly instead of forwarding traffic somewhere it
    // shouldn't go.
    if !host.ends_with(".temps.local") {
        return error_body(
            StatusCode::NOT_FOUND,
            "internal proxy serves *.temps.local only",
        );
    }

    let entry = match state.store.lookup(&host) {
        Some(e) => e,
        None => {
            warn!(%host, "no route in local store");
            return error_body(StatusCode::NOT_FOUND, "no internal route for this host");
        }
    };

    match caller_access(&state, req.extensions(), &entry).await {
        AccessDecision::SameProject { .. } => {}
        AccessDecision::Granted {
            caller_project_id,
            caller_environment_id,
        } => {
            debug!(
                %host,
                route_project_id = ?entry.project_id,
                route_environment_id = ?entry.environment_id,
                caller_project_id,
                caller_environment_id = ?caller_environment_id,
                "internal proxy request allowed by an internal access grant"
            );
        }
        AccessDecision::SandboxGranted => {
            debug!(
                %host,
                route_project_id = ?entry.project_id,
                route_environment_id = ?entry.environment_id,
                "internal proxy request from a sandbox allowed by a sandbox grant"
            );
        }
        AccessDecision::Denied(reason) => {
            let sandbox = calling_sandbox(&state, req.extensions());
            warn!(
                %host,
                route_project_id = ?entry.project_id,
                route_has_grants = !entry.allowed_callers.is_empty(),
                route_has_sandbox_grants = !entry.allowed_sandboxes.is_empty(),
                sandbox = sandbox.as_deref(),
                reason = reason.as_str(),
                "blocked cross-project internal proxy request"
            );
            return match (reason, sandbox) {
                (DenyReason::SandboxNotGranted, Some(sandbox)) => {
                    error_body(StatusCode::FORBIDDEN, &sandbox_denied(&sandbox))
                }
                _ => error_body(StatusCode::FORBIDDEN, CROSS_PROJECT_DENIED),
            };
        }
    }

    if entry.backends.is_empty() {
        warn!(%host, "host has no backends");
        return error_body(StatusCode::SERVICE_UNAVAILABLE, "no live backends");
    }

    // WebSocket / generic protocol upgrade. Reqwest's HTTP client
    // doesn't tunnel after a 101 response — it returns the response
    // headers and considers the request done — so we have to take the
    // upgrade off the wire ourselves: open a raw TCP connection to a
    // backend, replay the request line + headers exactly, then bridge
    // bytes between the upgraded client socket and that backend
    // socket. Works for `Upgrade: websocket`, but also for any other
    // RFC 7230 Upgrade target (HTTP/2 prior knowledge isn't supported
    // here — internal traffic is plain HTTP/1.1).
    if is_upgrade_request(req.headers()) {
        return proxy_upgrade(
            &entry,
            req,
            state.forwarded_proto,
            false,
            state.connect_timeout,
        )
        .await;
    }

    proxy_with_retries(&state, &entry, req, MAX_RETRIES).await
}

/// Answer a cacheable request of an open public route (ADR-119 D3): from
/// the cache when a usable copy is stored, from a backend otherwise, with
/// the response stored on its way out when the app marked it for a shared
/// cache. A stored copy also answers when no backend can.
async fn cached_or_forward(
    state: &ProxyState,
    cache: &Arc<crate::edge_cache::EdgeCache>,
    host: &str,
    entry: &RouteEntry,
    mut req: Request,
) -> Response {
    use crate::edge_cache::{CacheKey, CacheStatus, EncodingClass, FillJob, Freshness, Scheme};

    // Each listener's own copies: the app is told the scheme and may answer
    // differently for each.
    let scheme = Scheme::of_listener(state.forwarded_proto);
    let class = EncodingClass::from_request(req.headers());
    let key = {
        let path_and_query = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or(req.uri().path());
        CacheKey::new(scheme, host, entry.deployment_id, path_and_query, class)
    };
    let stored = cache.find(&key).await;
    // A forced reload (`Cache-Control: no-cache`) asks for the app's answer:
    // no stored copy answers it, fresh or stale, and what the app says
    // still replaces the copy.
    let forced = crate::edge_cache::policy::request_wants_validation(req.headers());
    if let Some(found) = stored.as_ref().filter(|_| !forced) {
        match found.freshness {
            Freshness::Fresh => {
                cache.count(CacheStatus::Hit);
                return found.response.respond(req.headers(), CacheStatus::Hit);
            }
            Freshness::StaleWhileRevalidate => {
                if !entry.backends.is_empty() {
                    let path_and_query = req
                        .uri()
                        .path_and_query()
                        .map(|pq| pq.as_str())
                        .unwrap_or(req.uri().path());
                    cache.request_refresh(
                        FillJob::new(
                            scheme,
                            host,
                            entry.deployment_id,
                            path_and_query,
                            class,
                            entry
                                .backends
                                .iter()
                                .map(|backend| backend.address.clone())
                                .collect(),
                        ),
                        &found.response,
                    );
                }
                cache.count(CacheStatus::Stale);
                return found.response.respond(req.headers(), CacheStatus::Stale);
            }
            // Only when the backend cannot answer, below.
            Freshness::StaleIfError => {}
        }
    }
    let superseded = stored.as_ref().map(|found| Arc::clone(&found.response));
    let found = stored.filter(|_| !forced);
    let stale = |found: crate::edge_cache::Found, headers: &HeaderMap| {
        cache.count(CacheStatus::StaleError);
        found.response.respond(headers, CacheStatus::StaleError)
    };
    if entry.backends.is_empty() {
        return match found {
            Some(found) => stale(found, req.headers()),
            None => error_body(StatusCode::SERVICE_UNAVAILABLE, "no live backends"),
        };
    }
    // Every request of one class asks the backend for the same encodings,
    // so the stored copy fits all of them.
    req.headers_mut().insert(
        axum::http::header::ACCEPT_ENCODING,
        HeaderValue::from_static(class.upstream_accept_encoding().unwrap_or("identity")),
    );
    // Kept only when a stored copy could still answer for a failed backend.
    let conditional = found.as_ref().map(|_| {
        let mut headers = HeaderMap::new();
        if let Some(value) = req.headers().get(axum::http::header::IF_NONE_MATCH) {
            headers.insert(axum::http::header::IF_NONE_MATCH, value.clone());
        }
        headers
    });
    // A stored copy answers as soon as one backend cannot: the visitor is
    // not kept waiting on every replica of an app that is unreachable, and
    // the next request asks a backend again. When no copy can answer any
    // more by then, the other replicas are tried as for any request.
    let stand_in = conditional.as_ref().map(|headers| StandIn {
        cache,
        key: &key,
        headers,
    });
    let forwarded = forward_with_stand_in(state, entry, req, MAX_RETRIES, stand_in.as_ref()).await;
    let response = match forwarded {
        Forwarded::StoodIn(response) => return response,
        Forwarded::Answered(response) => response,
    };
    // RFC 5861 §4: the statuses a stored response may stand in for.
    if matches!(response.status().as_u16(), 500 | 502 | 503 | 504) {
        if let Some(stand_in) = &stand_in {
            if let Some(response) = stand_in.answer().await {
                return response;
            }
        }
        // Nothing stored to stand in: the failure goes to the visitor.
        cache.count(CacheStatus::Miss);
        return cache.observe(key, class, response);
    }
    cache.count(CacheStatus::Miss);
    // The app answered: what it said replaces a copy stored earlier, also
    // when its answer is one this cache may not keep.
    cache
        .observe_replacing(key, class, response, superseded.as_ref())
        .await
}

/// The stored copy that may answer a request whose backend cannot.
struct StandIn<'a> {
    cache: &'a Arc<crate::edge_cache::EdgeCache>,
    key: &'a crate::edge_cache::CacheKey,
    /// The request's conditional headers, for a `304`.
    headers: &'a HeaderMap,
}

impl StandIn<'_> {
    /// The answer from what is stored now, if anything stored may still
    /// answer. Looked up again each time: the attempt took time, and the
    /// copy found before it may have run out of its window, or been
    /// retired or replaced by what the app told another request since.
    async fn answer(&self) -> Option<Response> {
        use crate::edge_cache::{CacheStatus, Freshness};
        let found = self.cache.find(self.key).await?;
        let status = match found.freshness {
            Freshness::Fresh => CacheStatus::Hit,
            Freshness::StaleWhileRevalidate | Freshness::StaleIfError => CacheStatus::StaleError,
        };
        self.cache.count(status);
        Some(found.response.respond(self.headers, status))
    }
}

/// Bind the public HTTP listener, accepting port zero for integration tests.
/// Only exact hosts present in the authenticated public snapshot are served.
pub async fn spawn_public_http(
    address: SocketAddr,
    store: SharedRouteStore,
    shutdown: Arc<Notify>,
) -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind(address).await?;
    let bound = listener.local_addr()?;
    let app = public_router(store, "http", None, None)?;
    tokio::spawn(async move {
        let server = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown.notified().await;
        });
        if let Err(error) = server.await {
            error!(%error, "public worker HTTP ingress exited");
        }
    });
    Ok(bound)
}

/// `cache` is the edge cache this listener serves from and fills (ADR-119
/// D3); `None` for a listener that never caches.
pub(crate) fn public_router(
    store: SharedRouteStore,
    forwarded_proto: &'static str,
    acme: Option<PublicAcmeConfig>,
    cache: Option<Arc<crate::edge_cache::EdgeCache>>,
) -> std::io::Result<axum::Router> {
    public_router_with(store, forwarded_proto, acme, true, false, cache)
}

/// The private listener's router (ADR 064 D5): no ACME relay (a private
/// address takes its certificate through DNS-01), no reachability probe.
pub(crate) fn private_router(
    store: SharedRouteStore,
    forwarded_proto: &'static str,
    tailnet: Option<Arc<crate::tailnet_identity::TailnetIdentity>>,
) -> std::io::Result<axum::Router> {
    router_with(
        store,
        RouterOptions {
            forwarded_proto,
            acme: None,
            require_sni: true,
            private_mode: true,
            tunnel_origin: false,
            tailnet,
            cache: None,
            connect_timeout: PUBLIC_UPSTREAM_CONNECT_TIMEOUT,
        },
    )
}

/// The headers a tunnel origin trusts from its loopback connector. The
/// connector supervisor swaps them in place on every sync, so a running
/// listener never keeps settings the control plane has since changed.
#[derive(Debug, Default)]
pub struct TunnelOriginHeaders {
    pub(crate) client_address: Option<HeaderName>,
    pub(crate) client_ja4: Option<(HeaderName, temps_shield::ja4::Ja4Source)>,
}

impl TunnelOriginHeaders {
    /// `client_ja4` is the header a connector puts the visitor's JA4 in, and
    /// the source it stands for (ADR 066, D4).
    pub fn new(
        client_address_header: Option<&str>,
        client_ja4: Option<(&str, temps_shield::ja4::Ja4Source)>,
    ) -> std::io::Result<Self> {
        let header = |name: &str| {
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| std::io::Error::other(error.to_string()))
        };
        Ok(Self {
            client_address: client_address_header.map(header).transpose()?,
            client_ja4: client_ja4
                .map(|(name, source)| header(name).map(|name| (name, source)))
                .transpose()?,
        })
    }
}

/// Remove a tunnel connector's JA4 header and, when the connection came
/// from loopback, return what it says (ADR 066, D4). The header is removed
/// either way, and a value not in the exact JA4 format counts as none.
fn take_forwarded_ja4(
    headers: &mut HeaderMap,
    from_loopback: bool,
    name: &HeaderName,
    source: temps_shield::ja4::Ja4Source,
) -> Option<PublicClientFingerprint> {
    let ja4 = headers.remove(name).and_then(|value| {
        value
            .to_str()
            .ok()
            .and_then(temps_shield::ja4::Ja4::parse_forwarded)
    });
    from_loopback.then_some(PublicClientFingerprint(
        temps_shield::ja4::ClientFingerprint { ja4, source },
    ))
}

/// The loopback origin an ingress connector forwards to (ADR 058): serves
/// the public snapshot like the public HTTPS listener, without a server name
/// to check, and takes the visitor's address from `client_address_header`
/// when, and only when, the connection comes from loopback. The visitor's
/// JA4 comes from `client_ja4`'s header the same way (ADR 066, D4): the
/// connector ended TLS, so nothing else here can know it. Both are read
/// from `headers` on every request.
pub async fn spawn_tunnel_origin(
    address: SocketAddr,
    store: SharedRouteStore,
    shutdown: Arc<Notify>,
    headers: Arc<arc_swap::ArcSwap<TunnelOriginHeaders>>,
) -> std::io::Result<SocketAddr> {
    spawn_tunnel_origin_with(address, store, shutdown, headers, OriginPeers::Loopback).await
}

/// Who a tunnel origin accepts connections from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OriginPeers {
    /// Any loopback peer: on a host where only the node's own processes
    /// reach its loopback.
    #[default]
    Loopback,
    /// Only processes this process's `/proc` lists: a Mac worker's edge
    /// container (ADR-123 §5), whose loopback the Docker app forwards to the
    /// Mac and so to workloads. Linux only.
    EdgeProcesses,
}

/// A listener that drops every connection [`OriginPeers::EdgeProcesses`]
/// does not admit before it reaches the server.
struct EdgeProcessListener {
    inner: TcpListener,
}

impl axum::serve::Listener for EdgeProcessListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, peer) = axum::serve::Listener::accept(&mut self.inner).await;
            let Ok(local) = stream.local_addr() else {
                continue;
            };
            let admitted = tokio::task::spawn_blocking(move || {
                crate::connectors::peer_process::opened_by_visible_process(local, peer)
            })
            .await;
            match admitted {
                Ok(Ok(true)) => return (stream, peer),
                Ok(Ok(false)) => tracing::warn!(
                    %peer,
                    %local,
                    "refused a tunnel origin connection from a process outside the edge; only \
                     the edge's own connectors may connect"
                ),
                Ok(Err(error)) => tracing::warn!(
                    %peer,
                    %error,
                    "refused a tunnel origin connection: its process could not be identified"
                ),
                Err(error) => tracing::warn!(%peer, %error, "tunnel origin peer check failed"),
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// [`spawn_tunnel_origin`] admitting the connections `peers` allows.
pub async fn spawn_tunnel_origin_with(
    address: SocketAddr,
    store: SharedRouteStore,
    shutdown: Arc<Notify>,
    headers: Arc<arc_swap::ArcSwap<TunnelOriginHeaders>>,
    peers: OriginPeers,
) -> std::io::Result<SocketAddr> {
    if !address.ip().is_loopback() {
        return Err(std::io::Error::other(
            "the tunnel origin listener binds loopback only",
        ));
    }
    let listener = TcpListener::bind(address).await?;
    let bound = listener.local_addr()?;
    let app = public_router_with(store, "https", None, false, true, None)?.layer(
        axum::middleware::from_fn(move |mut req: Request, next: axum::middleware::Next| {
            let trusted = headers.load_full();
            async move {
                let from_loopback = req
                    .extensions()
                    .get::<ConnectInfo<SocketAddr>>()
                    .is_some_and(|peer| peer.0.ip().is_loopback());
                if let Some((name, source)) = &trusted.client_ja4 {
                    if let Some(fingerprint) =
                        take_forwarded_ja4(req.headers_mut(), from_loopback, name, *source)
                    {
                        req.extensions_mut().insert(fingerprint);
                    }
                }
                if let Some(name) = &trusted.client_address {
                    let visitor = req
                        .headers()
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.trim().parse::<IpAddr>().ok());
                    req.headers_mut().remove(name);
                    if let (true, Some(ip)) = (from_loopback, visitor) {
                        req.extensions_mut()
                            .insert(PublicPeer(SocketAddr::new(ip, 0)));
                    }
                }
                next.run(req).await
            }
        }),
    );
    tokio::spawn(async move {
        let service = app.into_make_service_with_connect_info::<SocketAddr>();
        let stopped = async move {
            shutdown.notified().await;
        };
        let served = match peers {
            OriginPeers::Loopback => {
                axum::serve(listener, service)
                    .with_graceful_shutdown(stopped)
                    .await
            }
            OriginPeers::EdgeProcesses => {
                use axum::serve::ListenerExt;
                // `tap_io` gives the wrapped listener the `ConnectInfo`
                // the router reads.
                let listener = EdgeProcessListener { inner: listener }.tap_io(|_| {});
                axum::serve(listener, service)
                    .with_graceful_shutdown(stopped)
                    .await
            }
        };
        if let Err(error) = served {
            error!(%error, "tunnel origin listener exited");
        }
    });
    Ok(bound)
}

/// Serve one address on its Serve socket (ADR 065 D3). The caller creates
/// the `0700 root` directory; this binds the socket, makes it `0600`, and
/// serves until `stop` fires or the task is aborted.
pub async fn spawn_serve_socket(
    path: &std::path::Path,
    store: SharedRouteStore,
    socket: Arc<ServeSocket>,
    tailnet: Arc<crate::tailnet_identity::TailnetIdentity>,
    stop: Arc<Notify>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    // A socket left by an earlier run: only a socket is ever removed.
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => {
            return Err(std::io::Error::other(format!(
                "{} exists and is not a socket",
                path.display()
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let client = temps_core::http_client::client_builder()
        .connect_timeout(PUBLIC_UPSTREAM_CONNECT_TIMEOUT)
        .read_timeout(PUBLIC_UPSTREAM_IDLE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let address_id = socket.address_id.clone();
    let state = Arc::new(ProxyState {
        client,
        connect_timeout: PUBLIC_UPSTREAM_CONNECT_TIMEOUT,
        store,
        docker: None,
        inspection_quotas: Arc::new(RwLock::new(HashMap::new())),
        inspection_concurrency: Arc::new(Semaphore::new(1)),
        caller_identities: Arc::new(RwLock::new(CallerIdentitySnapshot::new(HashMap::new()))),
        public_mode: true,
        private_mode: false,
        forwarded_proto: "https",
        require_sni: false,
        tunnel_origin: false,
        acme: None,
        acme_relay: Arc::new(AcmeRelayState::new()),
        serve: Some(socket),
        tailnet: Some(tailnet),
        cache: None,
    });
    let app = crate::worker_metrics::recorded(
        axum::Router::new().fallback(handle).with_state(state),
        crate::worker_metrics::proxy_metrics(),
    );
    Ok(tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            stop.notified().await;
        });
        if let Err(error) = server.await {
            error!(%error, %address_id, "Serve socket listener exited");
        }
    }))
}

fn public_router_with(
    store: SharedRouteStore,
    forwarded_proto: &'static str,
    acme: Option<PublicAcmeConfig>,
    require_sni: bool,
    tunnel_origin: bool,
    cache: Option<Arc<crate::edge_cache::EdgeCache>>,
) -> std::io::Result<axum::Router> {
    router_with(
        store,
        RouterOptions {
            forwarded_proto,
            acme,
            require_sni,
            private_mode: false,
            tunnel_origin,
            tailnet: None,
            cache,
            connect_timeout: PUBLIC_UPSTREAM_CONNECT_TIMEOUT,
        },
    )
}

/// What tells one public-snapshot listener from another.
struct RouterOptions {
    forwarded_proto: &'static str,
    acme: Option<PublicAcmeConfig>,
    require_sni: bool,
    private_mode: bool,
    tunnel_origin: bool,
    tailnet: Option<Arc<crate::tailnet_identity::TailnetIdentity>>,
    cache: Option<Arc<crate::edge_cache::EdgeCache>>,
    connect_timeout: Duration,
}

fn router_with(store: SharedRouteStore, options: RouterOptions) -> std::io::Result<axum::Router> {
    let client = temps_core::http_client::client_builder()
        .connect_timeout(options.connect_timeout)
        // Reqwest applies this between successful reads, rather than to the
        // whole response. Active uploads, SSE responses, and streamed bodies
        // may therefore live indefinitely while stalled upstreams are bounded.
        .read_timeout(PUBLIC_UPSTREAM_IDLE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let state = Arc::new(ProxyState {
        client,
        connect_timeout: options.connect_timeout,
        store,
        docker: None,
        inspection_quotas: Arc::new(RwLock::new(HashMap::new())),
        inspection_concurrency: Arc::new(Semaphore::new(1)),
        caller_identities: Arc::new(RwLock::new(CallerIdentitySnapshot::new(HashMap::new()))),
        public_mode: true,
        private_mode: options.private_mode,
        forwarded_proto: options.forwarded_proto,
        require_sni: options.require_sni,
        tunnel_origin: options.tunnel_origin,
        acme: options.acme,
        acme_relay: Arc::new(AcmeRelayState::new()),
        serve: None,
        tailnet: options.tailnet,
        cache: options.cache,
    });
    // ADR 061: public edge traffic is counted like the control plane's proxy.
    Ok(crate::worker_metrics::recorded(
        axum::Router::new().fallback(handle).with_state(state),
        crate::worker_metrics::proxy_metrics(),
    ))
}

async fn proxy_acme_challenge(state: &ProxyState, host: &str, req: Request) -> Response {
    if !matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) || {
        let (enabled, authorized, _) = state.store.public_ingress_runtime_status();
        !enabled || !authorized
    } {
        return error_body(StatusCode::NOT_FOUND, "ACME challenge not available");
    }
    let token = req
        .uri()
        .path()
        .trim_start_matches("/.well-known/acme-challenge/");
    if token.is_empty()
        || token.len() > 512
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return error_body(StatusCode::BAD_REQUEST, "invalid ACME challenge token");
    }
    let Some(acme) = state.acme.as_ref() else {
        return error_body(
            StatusCode::SERVICE_UNAVAILABLE,
            "ACME challenge origin unavailable",
        );
    };
    let cache_key = format!("{host}\0{token}");
    let cache = state.acme_relay.cache.load();
    if let Some(entry) = cache.get(&cache_key) {
        if entry.expires_at > Instant::now() {
            return match &entry.value {
                Some(value) => Response::new(Body::from(value.clone())),
                None => error_body(StatusCode::NOT_FOUND, "ACME challenge not available"),
            };
        }
    }
    drop(cache);
    if !state.acme_relay.try_take() {
        return acme_rate_limited();
    }
    let Ok(_lookup_permit) = state.acme_relay.concurrency.try_acquire() else {
        return acme_rate_limited();
    };
    let url = format!(
        "{}/api/internal/nodes/{}/acme-challenge",
        acme.control_plane_url.trim_end_matches('/'),
        acme.node_id,
    );
    let lookup = async {
        let upstream = acme
            .client
            .get(url)
            .bearer_auth(&acme.node_token)
            .query(&[("host", host), ("token", token)])
            .send()
            .await
            .map_err(|_| ())?;
        let status = upstream.status();
        let mut stream = upstream.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| ())?;
            if body.len().saturating_add(chunk.len()) > 16 * 1024 {
                return Err(());
            }
            body.extend_from_slice(&chunk);
        }
        Ok::<_, ()>((status, body))
    };
    let Ok(Ok((upstream_status, body))) = tokio::time::timeout(ACME_LOOKUP_TIMEOUT, lookup).await
    else {
        return error_body(StatusCode::BAD_GATEWAY, "ACME challenge origin unavailable");
    };
    if upstream_status != reqwest::StatusCode::OK {
        cache_acme_result(state, cache_key, None, ACME_NEGATIVE_CACHE_TTL);
        return error_body(StatusCode::NOT_FOUND, "ACME challenge not available");
    }
    #[derive(serde::Deserialize)]
    struct ChallengeResponse {
        key_authorization: String,
    }
    match serde_json::from_slice::<ChallengeResponse>(&body) {
        Ok(challenge) if challenge.key_authorization.len() <= 4096 => {
            cache_acme_result(
                state,
                cache_key,
                Some(challenge.key_authorization.clone()),
                ACME_POSITIVE_CACHE_TTL,
            );
            Response::new(Body::from(challenge.key_authorization))
        }
        _ => error_body(StatusCode::BAD_GATEWAY, "ACME challenge origin unavailable"),
    }
}

fn acme_rate_limited() -> Response {
    let mut response = error_body(StatusCode::TOO_MANY_REQUESTS, "ACME lookup rate limited");
    response
        .headers_mut()
        .insert("retry-after", HeaderValue::from_static("1"));
    response
}

fn cache_acme_result(state: &ProxyState, key: String, value: Option<String>, ttl: Duration) {
    let expires_at = Instant::now() + ttl;
    state.acme_relay.cache.rcu(|current| {
        let mut cache = (**current).clone();
        let now = Instant::now();
        cache.retain(|_, entry| entry.expires_at > now);
        if cache.len() >= ACME_CACHE_CAPACITY {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(
            key.clone(),
            AcmeCacheEntry {
                value: value.clone(),
                expires_at,
            },
        );
        Arc::new(cache)
    });
}

/// Who the caller is and whether it may call `entry` (ADR 101 D6). The
/// Docker re-check runs only for an allowed caller, charged to the caller's
/// own project.
async fn caller_access(
    state: &ProxyState,
    extensions: &axum::http::Extensions,
    entry: &RouteEntry,
) -> AccessDecision {
    let Some(peer) = extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0) else {
        return AccessDecision::Denied(DenyReason::UnknownCaller);
    };
    let candidate = candidate_caller(&state.caller_identities, peer.ip());
    let container = candidate.as_ref().map(|c| c.container_id.as_str());
    let sandbox = candidate.as_ref().and_then(|c| c.sandbox.as_ref());
    crate::internal_access::authorize(
        &state.store,
        container,
        sandbox,
        entry,
        |recheck| async move {
            match container {
                Some(container_id) => {
                    source_container_is_current(state, peer.ip(), container_id, recheck).await
                }
                None => false,
            }
        },
    )
    .await
}

/// The sandbox whose egress proxy owns `source_ip`, for a refusal's text.
fn calling_sandbox(state: &ProxyState, extensions: &axum::http::Extensions) -> Option<Arc<str>> {
    let peer = extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0)?;
    candidate_caller(&state.caller_identities, peer.ip()).and_then(|candidate| candidate.sandbox)
}

/// Verify the cached candidate against Docker's current running-container and
/// network state. A bounded token bucket prevents workload traffic from
/// amplifying without limit into Docker-daemon API calls; exhausted requests
/// fail closed.
async fn source_container_is_current(
    state: &ProxyState,
    source_ip: IpAddr,
    container_id: &str,
    recheck: Recheck,
) -> bool {
    use bollard::query_parameters::InspectContainerOptions;

    let quota = inspection_quota(state, &recheck);
    let project_slot = Arc::clone(&quota.concurrency).try_acquire_owned().ok();
    let Some(_project_slot) = project_slot else {
        return false;
    };
    let token = Arc::clone(&quota.tokens).try_acquire_owned().ok();
    let Some(token) = token else {
        return false;
    };
    token.forget();

    let global_slot = tokio::time::timeout(
        IDENTITY_INSPECTION_QUEUE_TIMEOUT,
        Arc::clone(&state.inspection_concurrency).acquire_owned(),
    )
    .await;
    let Ok(Ok(_global_slot)) = global_slot else {
        return false;
    };

    let Some(docker) = state.docker.as_ref() else {
        return false;
    };
    let inspected = tokio::time::timeout(
        IDENTITY_INSPECTION_TIMEOUT,
        docker.inspect_container(container_id, None::<InspectContainerOptions>),
    )
    .await;
    let Ok(Ok(inspected)) = inspected else {
        return false;
    };
    if inspected.state.and_then(|container| container.running) != Some(true) {
        return false;
    }
    let Some(networks) = inspected
        .network_settings
        .as_ref()
        .and_then(|settings| settings.networks.as_ref())
    else {
        return false;
    };
    if let Recheck::Sandbox(sandbox) = &recheck {
        // Docker must still say this is that sandbox's egress proxy, and that
        // the source address is its endpoint on the egress network.
        let names: Vec<&str> = networks.keys().map(String::as_str).collect();
        let labels = inspected
            .config
            .as_ref()
            .and_then(|config| config.labels.as_ref());
        let name = inspected.name.as_deref().unwrap_or_default();
        let is_that_sandbox =
            temps_sandbox_providers::docker::egress_proxy_sandbox(name, labels, &names)
                .is_some_and(|found| *found == **sandbox);
        let on_egress_network = networks
            .get(temps_sandbox_providers::docker::SANDBOX_EGRESS_NETWORK)
            .is_some_and(|endpoint| endpoint_owns(endpoint, source_ip));
        return is_that_sandbox && on_egress_network;
    }
    let owns_source_ip = networks.values().any(|endpoint| {
        [
            endpoint.ip_address.as_deref(),
            endpoint.global_ipv6_address.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter_map(|address| address.parse::<IpAddr>().ok())
        .any(|address| address == source_ip)
    });
    owns_source_ip
}

/// Whether `endpoint` holds `source_ip`.
fn endpoint_owns(endpoint: &bollard::models::EndpointSettings, source_ip: IpAddr) -> bool {
    [
        endpoint.ip_address.as_deref(),
        endpoint.global_ipv6_address.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|address| address.parse::<IpAddr>().ok())
    .any(|address| address == source_ip)
}

fn inspection_quota(state: &ProxyState, recheck: &Recheck) -> Arc<InspectionQuota> {
    if let Some(quota) = state.inspection_quotas.read().get(recheck).cloned() {
        return quota;
    }
    state
        .inspection_quotas
        .write()
        .entry(recheck.clone())
        .or_insert_with(|| Arc::new(InspectionQuota::new()))
        .clone()
}

/// Resolve the peer address through the local Docker daemon. The daemon's
/// network attachment state is the authority for which container owns an IP;
/// route destination addresses are not caller identity and may be hostnames or
/// shared node addresses.
/// The container that owns `source_ip`, and the sandbox it is the egress
/// proxy of, from the last Docker snapshot. A stale snapshot knows nobody.
fn candidate_caller(
    caller_identities: &RwLock<CallerIdentitySnapshot>,
    source_ip: IpAddr,
) -> Option<CallerCandidate> {
    let snapshot = caller_identities.read();
    if snapshot.refreshed_at.elapsed() > IDENTITY_MAX_AGE {
        return None;
    }
    let container_id = snapshot.identities.get(&source_ip)?.clone();
    Some(CallerCandidate {
        container_id,
        sandbox: snapshot.sandboxes.get(&source_ip).cloned(),
    })
}

fn identity_event_requires_refresh(event: &bollard::models::EventMessage) -> bool {
    use bollard::models::EventMessageTypeEnum;

    let identity_action = matches!(
        event.action.as_deref(),
        Some("start" | "stop" | "die" | "kill" | "destroy" | "connect" | "disconnect")
    );
    identity_action
        && matches!(
            event.typ,
            Some(EventMessageTypeEnum::CONTAINER | EventMessageTypeEnum::NETWORK)
        )
}

async fn refresh_source_identities(
    docker: &bollard::Docker,
    caller_identities: &RwLock<CallerIdentitySnapshot>,
) {
    match load_source_identities(docker).await {
        Ok(snapshot) => {
            *caller_identities.write() = CallerIdentitySnapshot::from_sources(snapshot);
        }
        Err(error) => {
            caller_identities.write().clear();
            warn!(%error, "failed to refresh internal proxy caller identities; denying workload traffic");
        }
    }
}

async fn load_source_identities(
    docker: &bollard::Docker,
) -> Result<SourceIdentities, bollard::errors::Error> {
    use bollard::query_parameters::ListContainersOptions;

    let containers = docker
        .list_containers(Some(ListContainersOptions {
            all: false,
            ..Default::default()
        }))
        .await?;
    Ok(source_identities(containers))
}

/// Every running container's addresses, and, for a sandbox's egress proxy,
/// the sandbox its address on the egress network speaks for (ADR 105).
fn source_identities(containers: Vec<bollard::models::ContainerSummary>) -> SourceIdentities {
    let mut identities = SourceIdentities::default();
    for container in containers {
        let Some(container_id) = container.id else {
            continue;
        };
        let Some(networks) = container
            .network_settings
            .as_ref()
            .and_then(|settings| settings.networks.as_ref())
        else {
            continue;
        };
        let network_names: Vec<&str> = networks.keys().map(String::as_str).collect();
        let sandbox: Option<Arc<str>> = container
            .names
            .as_ref()
            .and_then(|names| names.first())
            .and_then(|name| {
                temps_sandbox_providers::docker::egress_proxy_sandbox(
                    name,
                    container.labels.as_ref(),
                    &network_names,
                )
            })
            .map(Arc::from);
        for (network, endpoint) in networks {
            for address in [
                endpoint.ip_address.as_deref(),
                endpoint.global_ipv6_address.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                let Ok(ip) = address.parse::<IpAddr>() else {
                    continue;
                };
                identities.containers.insert(ip, container_id.clone());
                if let Some(sandbox) = &sandbox {
                    if network == temps_sandbox_providers::docker::SANDBOX_EGRESS_NETWORK {
                        identities.sandboxes.insert(ip, Arc::clone(sandbox));
                    }
                }
            }
        }
    }
    identities
}

/// True if the client requested a protocol upgrade. We check both the
/// `connection: upgrade` token (per RFC 7230 §6.7) and the presence of
/// `upgrade:` — the websocket case must satisfy both.
fn is_upgrade_request(headers: &HeaderMap) -> bool {
    let conn = headers
        .get("connection")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let has_upgrade_token = conn.split(',').any(|t| t.trim() == "upgrade");
    has_upgrade_token && headers.contains_key("upgrade")
}

/// Tunnel an HTTP/1.1 Upgrade through to a backend. Picks one backend
/// at random (no retries — upgraded connections are unique to a
/// specific backend, retrying after a partial handshake would mean
/// duplicating client bytes). Forwards the original request line and
/// headers (minus `Host`, which we override so the backend sees the
/// real downstream host), reads the backend's status line + headers
/// up to the empty line, and pipes bytes bidirectionally until either
/// side closes.
async fn proxy_upgrade(
    entry: &RouteEntry,
    mut req: Request,
    forwarded_proto: &'static str,
    serve_socket: bool,
    connect_timeout: Duration,
) -> Response {
    // The gate's cookies never reach an app, admitted or not, gated host or
    // not: a cookie left from before an address stopped being signed-in is
    // still a token (ADR 065 D8).
    temps_core::gate::strip_gate_cookies(req.headers_mut());
    use rand::prelude::IndexedRandom;
    let backend = {
        let mut rng = rand::rng();
        entry.backends.choose(&mut rng).cloned()
    };
    let Some(backend) = backend else {
        return error_body(StatusCode::SERVICE_UNAVAILABLE, "no live backends");
    };

    let method = req.method().clone();
    let uri = req.uri().clone();
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();
    let headers = req.headers().clone();
    let identity = req.extensions().get::<GateIdentity>().cloned();
    let public_peer = req.extensions().get::<PublicPeer>().copied().or_else(|| {
        req.extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|peer| PublicPeer(peer.0))
    });
    let connection_permit = req
        .extensions()
        .get::<PublicConnectionPermit>()
        .map(|permit| Arc::clone(&permit.0));
    // Held by the tunnel task, so the session is recorded when it ends.
    let recorder = req.extensions().get::<RequestRecorder>().cloned();
    // ADR 065 D6: one header line, so no control character may pass.
    let login = req
        .extensions()
        .get::<AdmittedLogin>()
        .map(|login| login.0.clone())
        .filter(|login| !login.chars().any(char::is_control));
    let dialled = Instant::now();
    let original_host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // Dial backend up front. If this fails the client sees a 502
    // before its own upgrade attempt is committed, which is the
    // friendly outcome.
    let mut backend_sock = match tokio::time::timeout(
        connect_timeout,
        tokio::net::TcpStream::connect(&backend.address),
    )
    .await
    {
        Ok(Ok(socket)) => socket,
        Ok(Err(e)) => {
            warn!(backend = %backend.address, error = %e, "ws upgrade backend connect failed");
            return error_body(StatusCode::BAD_GATEWAY, "application backend unavailable");
        }
        Err(_) => {
            return error_body(
                StatusCode::GATEWAY_TIMEOUT,
                "application backend unavailable",
            )
        }
    };

    // Build the request as raw bytes. Manually so we don't have to
    // wrestle with hyper's typed encoder for this narrow path.
    let mut wire = format!("{} {} HTTP/1.1\r\n", method.as_str(), path_and_query).into_bytes();
    for (name, value) in headers.iter() {
        let name_str = name.as_str();
        // Drop hop-by-hop except `connection` and `upgrade`, which the
        // upgrade flow needs preserved verbatim per RFC 6455 §4.
        if matches!(
            name_str,
            "proxy-authenticate" | "proxy-authorization" | "te" | "trailers" | "transfer-encoding"
        ) {
            continue;
        }
        // Strip client-supplied forwarding/identity headers (ADR-020 WS-3 /
        // netiso-5). The proxy sets `x-forwarded-*` and `x-temps-deployment-id`
        // authoritatively below; passing inbound copies through would let any
        // overlay client spoof its source host/proto or impersonate another
        // deployment to the backend.
        if name_str == "forwarded"
            || name_str.starts_with("x-forwarded-")
            || name_str.starts_with("x-temps-")
            || name_str == "x-real-ip"
            || is_forwarded_ja4_header(name_str)
        {
            continue;
        }
        if name_str == "host" || !temps_core::tailnet::forwards_header(name_str, serve_socket) {
            continue;
        }
        wire.extend_from_slice(name_str.as_bytes());
        wire.extend_from_slice(b": ");
        wire.extend_from_slice(value.as_bytes());
        wire.extend_from_slice(b"\r\n");
    }
    if let Some(h) = &original_host {
        wire.extend_from_slice(format!("host: {}\r\n", h).as_bytes());
    }
    for (name, value) in identity.iter().flat_map(|identity| identity.0.iter()) {
        wire.extend_from_slice(name.as_bytes());
        wire.extend_from_slice(b": ");
        wire.extend_from_slice(value.as_bytes());
        wire.extend_from_slice(b"\r\n");
    }
    if let Some(deployment_id) = entry.deployment_id {
        wire.extend_from_slice(format!("x-temps-deployment-id: {}\r\n", deployment_id).as_bytes());
    }
    if let Some(login) = &login {
        wire.extend_from_slice(
            format!("{}: {login}\r\n", temps_core::tailnet::TAILNET_LOGIN_HEADER).as_bytes(),
        );
    }
    if let Some(h) = &original_host {
        wire.extend_from_slice(format!("x-forwarded-host: {}\r\n", h).as_bytes());
    }
    wire.extend_from_slice(format!("x-forwarded-proto: {forwarded_proto}\r\n\r\n").as_bytes());
    if let Some(peer) = public_peer {
        let forwarding = format!(
            "x-forwarded-for: {}\r\nx-real-ip: {}\r\n",
            peer.0.ip(),
            peer.0.ip()
        );
        let insert_at = wire.len().saturating_sub(2);
        wire.splice(insert_at..insert_at, forwarding.bytes());
    }

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    match tokio::time::timeout(UPSTREAM_TIMEOUT, backend_sock.write_all(&wire)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            warn!(backend = %backend.address, error = %e, "ws backend write request failed");
            return error_body(StatusCode::BAD_GATEWAY, "upstream write failed");
        }
        Err(_) => {
            return error_body(
                StatusCode::GATEWAY_TIMEOUT,
                "application backend unavailable",
            )
        }
    }

    // Read the backend's response headers. We only need to peek at
    // the status line — anything in the 100s/200s with the upgrade
    // sequence completes the tunnel; anything else we relay verbatim
    // and stop. We hand-parse to avoid pulling in another HTTP
    // parser; the response shape is "STATUS\r\nHEADER\r\n...\r\n\r\n".
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        match tokio::time::timeout(UPSTREAM_TIMEOUT, backend_sock.read(&mut tmp)).await {
            Ok(Ok(0)) => {
                warn!(backend = %backend.address, "backend closed before headers");
                return error_body(StatusCode::BAD_GATEWAY, "upstream closed early");
            }
            Ok(Ok(n)) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(idx) = find_header_end(&buf) {
                    break idx;
                }
                if buf.len() > 64 * 1024 {
                    warn!("ws backend headers exceed 64KiB; aborting");
                    return error_body(StatusCode::BAD_GATEWAY, "upstream header too large");
                }
            }
            Ok(Err(e)) => {
                warn!(backend = %backend.address, error = %e, "ws backend read failed");
                return error_body(StatusCode::BAD_GATEWAY, "upstream read failed");
            }
            Err(_) => {
                return error_body(
                    StatusCode::GATEWAY_TIMEOUT,
                    "application backend unavailable",
                )
            }
        }
    };
    let header_bytes = buf[..header_end].to_vec();
    let leftover = buf[header_end..].to_vec();

    // Parse status code + parse the header block back into typed
    // headers we can hand to axum.
    let (status, headers_out) = match parse_response_head(&header_bytes) {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, "ws backend response parse failed");
            return error_body(StatusCode::BAD_GATEWAY, "upstream malformed");
        }
    };
    if let Some(recorder) = &recorder {
        recorder.upstream_answered(dialled);
    }

    // Non-101 ⇒ backend declined the upgrade; relay status+headers
    // and any leftover body, then close. No bidirectional tunnel.
    if status != StatusCode::SWITCHING_PROTOCOLS {
        let mut resp = Response::new(Body::from(leftover));
        *resp.status_mut() = status;
        relay_response_headers(&headers_out, resp.headers_mut(), false);
        return resp;
    }

    // 101: upgrade the *client* connection so axum hands us the raw
    // socket, then bridge bytes both ways. The `on_upgrade` future
    // resolves once axum's response (the 101 we're about to build)
    // has been written.
    let on_upgrade = hyper::upgrade::on(req);
    let response_bytes = headers_out;
    // Build the 101 response we send to the client. Mirror the
    // backend's headers verbatim — Sec-WebSocket-Accept comes from
    // there and must round-trip unchanged.
    let mut client_resp = Response::new(Body::empty());
    *client_resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    relay_response_headers(&response_bytes, client_resp.headers_mut(), true);

    // Spawn the bidirectional copy after the response is sent. We
    // need to detach the futures since axum returns the response
    // before the tunnel starts.
    tokio::spawn(async move {
        // Keep the listener's bounded connection slot owned until the
        // detached upgraded tunnel actually exits.
        let _connection_permit = connection_permit;
        let _recorder = recorder;
        let upgraded = match tokio::time::timeout(UPSTREAM_TIMEOUT, on_upgrade).await {
            Ok(Ok(u)) => u,
            Ok(Err(e)) => {
                warn!(error = %e, "ws client upgrade failed");
                return;
            }
            Err(_) => {
                warn!("ws client upgrade timed out");
                return;
            }
        };
        // hyper::upgrade::Upgraded uses hyper's I/O traits, not
        // tokio's. Wrap with TokioIo so `copy_bidirectional` and
        // `write_all` work.
        let mut client_sock = hyper_util::rt::TokioIo::new(upgraded);
        // Replay any leftover bytes the backend already sent past the
        // header terminator (ws frames often arrive in the same
        // packet as the 101 from the upstream).
        if !leftover.is_empty() {
            if let Err(e) = tokio::time::timeout(
                PUBLIC_TUNNEL_WRITE_TIMEOUT,
                client_sock.write_all(&leftover),
            )
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "leftover write timed out")
            })
            .and_then(|result| result)
            {
                warn!(error = %e, "ws leftover write to client failed");
                return;
            }
        }
        let result =
            copy_tunnel_with_idle(client_sock, backend_sock, PUBLIC_TUNNEL_IDLE_TIMEOUT).await;
        match result {
            Ok((up, down)) => {
                debug!(up_bytes = up, down_bytes = down, "ws tunnel closed");
            }
            Err(e) => {
                debug!(error = %e, "ws tunnel ended with error");
            }
        }
    });

    client_resp
}

async fn copy_tunnel_with_idle<C, B>(
    client: C,
    backend: B,
    idle_timeout: Duration,
) -> std::io::Result<(u64, u64)>
where
    C: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (client_read, client_write) = tokio::io::split(client);
    let (backend_read, backend_write) = tokio::io::split(backend);
    let activity_origin = Instant::now();
    let last_activity_micros = Arc::new(AtomicU64::new(0));
    let tunnel = async {
        tokio::try_join!(
            copy_tunnel_direction(
                client_read,
                backend_write,
                activity_origin,
                Arc::clone(&last_activity_micros)
            ),
            copy_tunnel_direction(
                backend_read,
                client_write,
                activity_origin,
                Arc::clone(&last_activity_micros)
            )
        )
    };
    tokio::pin!(tunnel);
    let result = loop {
        let observed = last_activity_micros.load(Ordering::Acquire);
        let deadline = activity_origin + Duration::from_micros(observed) + idle_timeout;
        tokio::select! {
            result = &mut tunnel => break result,
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                let elapsed_since_observed = activity_origin
                    .elapsed()
                    .saturating_sub(Duration::from_micros(observed));
                if elapsed_since_observed >= idle_timeout
                    && last_activity_micros.load(Ordering::Acquire) == observed
                {
                    break Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "tunnel idle timeout",
                    ));
                }
            }
        }
    };
    result
}

async fn copy_tunnel_direction<R, W>(
    mut reader: R,
    mut writer: W,
    activity_origin: Instant,
    last_activity_micros: Arc<AtomicU64>,
) -> std::io::Result<u64>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut copied = 0u64;
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            tokio::time::timeout(PUBLIC_TUNNEL_WRITE_TIMEOUT, writer.shutdown())
                .await
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "tunnel shutdown timeout")
                })??;
            return Ok(copied);
        }
        tokio::time::timeout(
            PUBLIC_TUNNEL_WRITE_TIMEOUT,
            writer.write_all(&buffer[..read]),
        )
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "tunnel write timeout"))??;
        last_activity_micros.fetch_max(
            duration_micros(activity_origin.elapsed()),
            Ordering::Release,
        );
        copied = copied.saturating_add(read as u64);
    }
}

/// Find the position immediately after the first `\r\n\r\n` in `buf`.
/// Returns `None` if the terminator isn't yet present.
fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Parse a raw HTTP response head (status line + headers) into a
/// typed `(StatusCode, HeaderMap)`. Strict about CRLF — internal
/// servers all conform.
fn parse_response_head(buf: &[u8]) -> Result<(StatusCode, HeaderMap), String> {
    let text = std::str::from_utf8(buf).map_err(|e| format!("non-utf8: {e}"))?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().ok_or("empty response")?;
    // "HTTP/1.1 101 Switching Protocols"
    let mut parts = status_line.splitn(3, ' ');
    let _version = parts.next().ok_or("missing version")?;
    let code_str = parts.next().ok_or("missing code")?;
    let code: u16 = code_str.parse().map_err(|e| format!("bad code: {e}"))?;
    let status = StatusCode::from_u16(code).map_err(|e| format!("bad status: {e}"))?;

    let mut headers = HeaderMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').ok_or("malformed header")?;
        let name_trim = name.trim();
        let value_trim = value.trim();
        if name_trim.is_empty() {
            continue;
        }
        let name = HeaderName::from_bytes(name_trim.as_bytes())
            .map_err(|e| format!("bad header name {name_trim:?}: {e}"))?;
        let value =
            HeaderValue::from_str(value_trim).map_err(|e| format!("bad header value: {e}"))?;
        headers.append(name, value);
    }
    Ok((status, headers))
}

/// Forward to a backend, moving on to another one (`max_attempts` in all)
/// when one cannot be reached and the request can be sent again.
async fn proxy_with_retries(
    state: &ProxyState,
    entry: &RouteEntry,
    req: Request,
    max_attempts: usize,
) -> Response {
    match forward_with_stand_in(state, entry, req, max_attempts, None).await {
        Forwarded::Answered(response) | Forwarded::StoodIn(response) => response,
    }
}

/// Where the answer to a forwarded request came from.
enum Forwarded {
    /// A backend, or the error that stands for none of them answering.
    Answered(Response),
    /// A stored copy, after a backend could not be reached.
    StoodIn(Response),
}

/// [`proxy_with_retries`] for a request a stored copy may answer: after a
/// backend that cannot be reached, `stand_in` is asked before the next one
/// is tried.
async fn forward_with_stand_in(
    state: &ProxyState,
    entry: &RouteEntry,
    req: Request,
    max_attempts: usize,
    stand_in: Option<&StandIn<'_>>,
) -> Forwarded {
    // Snapshot method/uri/headers up front; we may need to clone
    // body bytes if we want true retries on body-bearing requests.
    // For v1 we only retry idempotent methods (GET/HEAD/OPTIONS) so
    // the body issue is moot. Methods with bodies get one shot.
    let method = req.method().clone();
    let uri = req.uri().clone();
    let mut headers = req.headers().clone();
    // As in `proxy_upgrade`: no app ever receives the gate's cookies.
    temps_core::gate::strip_gate_cookies(&mut headers);
    let public_peer = req.extensions().get::<PublicPeer>().copied().or_else(|| {
        req.extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|peer| PublicPeer(peer.0))
    });
    let recorder = req.extensions().get::<RequestRecorder>().cloned();
    let identity = req.extensions().get::<GateIdentity>().cloned();
    let login = req
        .extensions()
        .get::<AdmittedLogin>()
        .map(|login| login.0.clone());
    let metadata = ForwardRequestMetadata {
        method,
        uri,
        headers,
        public_peer,
        recorder,
        identity,
        login,
    };
    let retryable = metadata.method == axum::http::Method::GET
        || metadata.method == axum::http::Method::HEAD
        || metadata.method == axum::http::Method::OPTIONS;

    // Pre-shuffle the backend order so attempts hit distinct
    // backends. We don't want an unhealthy first-in-list backend to
    // hot-spot every request.
    let mut order: Vec<usize> = (0..entry.backends.len()).collect();
    {
        let mut rng = rand::rng();
        order.shuffle(&mut rng);
    }
    let has_body = metadata
        .headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value != "0")
        || metadata
            .headers
            .contains_key(axum::http::header::TRANSFER_ENCODING);
    let attempts = if retryable && !has_body {
        max_attempts.min(order.len())
    } else {
        1
    };

    // Body has to be consumed once. If we want to retry across
    // backends we'd have to buffer it; for v1 we accept "method with
    // body = single attempt" and let clients retry at their layer.
    let body = req.into_body();

    if attempts <= 1 || !retryable {
        let backend = &entry.backends[order[0]];
        return Forwarded::Answered(forward_once(state, entry, backend, &metadata, body).await);
    }

    // Buffer the body so we can replay across attempts. For
    // GET/HEAD/OPTIONS the body is normally empty; this is a no-op.
    let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            error!(error = %e, "failed to buffer request body");
            return Forwarded::Answered(error_body(
                StatusCode::BAD_REQUEST,
                "request body read failed",
            ));
        }
    };

    let mut last_err: Option<String> = None;
    for idx in order.iter().take(attempts) {
        let backend = &entry.backends[*idx];
        let body = Body::from(bytes.clone());
        let resp = forward_once(state, entry, backend, &metadata, body).await;
        // Treat 502/504 as retryable transport errors.
        let status = resp.status();
        if status == StatusCode::BAD_GATEWAY || status == StatusCode::GATEWAY_TIMEOUT {
            if let Some(stand_in) = stand_in {
                if let Some(response) = stand_in.answer().await {
                    return Forwarded::StoodIn(response);
                }
            }
            last_err = Some(format!(
                "backend {} returned {}",
                backend.address,
                status.as_u16()
            ));
            continue;
        }
        return Forwarded::Answered(resp);
    }

    warn!(
        host = %entry.host,
        attempts,
        last_err = ?last_err,
        "all backends failed",
    );
    let message = if state.public_mode {
        "application backend unavailable".to_string()
    } else {
        format!(
            "all {} backend(s) for {} failed: {}",
            attempts,
            entry.host,
            last_err.unwrap_or_default()
        )
    };
    Forwarded::Answered(error_body(StatusCode::BAD_GATEWAY, &message))
}

struct ForwardRequestMetadata {
    method: axum::http::Method,
    uri: Uri,
    headers: HeaderMap,
    public_peer: Option<PublicPeer>,
    /// Public listeners only (ADR 061).
    recorder: Option<RequestRecorder>,
    /// Who the signed-in gate admitted (ADR 065 D8).
    identity: Option<GateIdentity>,
    /// An admitted tailnet login (ADR 065 D6).
    login: Option<String>,
}

async fn forward_once(
    state: &ProxyState,
    entry: &RouteEntry,
    backend: &crate::route_store::RouteBackend,
    metadata: &ForwardRequestMetadata,
    body: Body,
) -> Response {
    let path_and_query = metadata
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(metadata.uri.path());
    let upstream_url = format!("http://{}{}", backend.address, path_and_query);

    debug!(
        host = %entry.host,
        upstream = %upstream_url,
        method = %metadata.method,
        "forwarding internal request"
    );

    // Build the outbound request. We translate axum's Method/HeaderMap
    // into reqwest's; reqwest re-uses the http crate types so this is
    // a parse round-trip rather than reflection.
    let mut builder = state.client.request(metadata.method.clone(), &upstream_url);

    for (name, value) in metadata.headers.iter() {
        // Every `x-temps-*` header is Temps' to set, below; a client's copy
        // never passes, as on the upgrade path. Tailnet identity is trusted
        // only from a Serve socket (ADR 065 D3).
        if HOP_BY_HOP.contains(&name.as_str())
            || name.as_str().starts_with("x-temps-")
            || is_forwarded_ja4_header(name.as_str())
            || !temps_core::tailnet::forwards_header(name.as_str(), state.serve.is_some())
        {
            continue;
        }
        builder = builder.header(name.as_str(), value);
    }

    // X-Forwarded-* — give backends visibility into the original
    // request shape. Internal proxy is plain HTTP only, so proto is
    // always "http".
    builder = builder.header("x-forwarded-proto", state.forwarded_proto);
    if let Some(peer) = metadata.public_peer {
        builder = builder
            .header("x-forwarded-for", peer.0.ip().to_string())
            .header("x-real-ip", peer.0.ip().to_string());
    }
    if let Some(orig_host) = metadata.headers.get("host").and_then(|v| v.to_str().ok()) {
        builder = builder
            .header("host", orig_host)
            .header("x-forwarded-host", orig_host);
    }
    if let Some(deployment_id) = entry.deployment_id {
        builder = builder.header("x-temps-deployment-id", deployment_id.to_string());
    }
    for (name, value) in metadata
        .identity
        .iter()
        .flat_map(|identity| identity.0.iter())
    {
        builder = builder.header(*name, value.clone());
    }
    if let Some(login) = metadata
        .login
        .as_deref()
        .and_then(|login| HeaderValue::from_bytes(login.as_bytes()).ok())
    {
        builder = builder.header(temps_core::tailnet::TAILNET_LOGIN_HEADER, login);
    }

    // Stream the request body. reqwest accepts a `Body` built from a
    // bytes Stream; we adapt axum's Body via http_body_util.
    let stream = body_to_stream(
        body,
        state.public_mode.then_some(PUBLIC_UPSTREAM_IDLE_TIMEOUT),
    );
    builder = builder.body(reqwest::Body::wrap_stream(stream));

    let dialled = Instant::now();
    let upstream = match builder.send().await {
        Ok(r) => {
            if let Some(recorder) = &metadata.recorder {
                recorder.upstream_answered(dialled);
            }
            r
        }
        Err(e) => {
            warn!(
                upstream = %upstream_url,
                error = %e,
                "upstream connect failed"
            );
            // reqwest doesn't expose `is_timeout` reliably across
            // versions; rely on the surfaced display string.
            let timeout =
                e.is_timeout() || format!("{e}").to_ascii_lowercase().contains("timed out");
            let status = if timeout {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            let message = if state.public_mode {
                "application backend unavailable".to_string()
            } else {
                format!("upstream {}: {}", backend.address, e)
            };
            return error_body(status, &message);
        }
    };

    // Capture status + headers BEFORE consuming the response body
    // stream — `bytes_stream(self)` takes the response by value.
    let mut out = Response::new(Body::empty());
    *out.status_mut() = upstream.status();
    relay_response_headers(upstream.headers(), out.headers_mut(), false);
    if state.cache.is_some() {
        // For the edge cache: the response is as old as this attempt, not
        // as its headers' arrival.
        out.extensions_mut()
            .insert(crate::edge_cache::Requested(dialled));
    }
    *out.body_mut() = Body::from_stream(upstream.bytes_stream());
    out
}

/// Copy an app's response headers onto the response the client gets.
///
/// Always appends: a field may repeat, and `Set-Cookie` must never be folded
/// into one (RFC 6265 §3). `HeaderMap::insert` keeps only the last value of a
/// name, so a sign-in setting several cookies would reach the browser with
/// the last one alone (#2043). `keep_hop_by_hop` is for a 101, whose
/// `Connection` and `Upgrade` the client needs.
pub(crate) fn relay_response_headers(
    upstream: &HeaderMap,
    out: &mut HeaderMap,
    keep_hop_by_hop: bool,
) {
    for (name, value) in upstream {
        if (!keep_hop_by_hop && HOP_BY_HOP.contains(&name.as_str())) || !app_may_send(name) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
}

/// Whether an app's response may carry `name` to the client. No app, gated
/// or not, may send `x-temps-gate`: monitors read it as the gate's own
/// answer (ADR 065 D10), so an app could pass for a gate that is up.
fn app_may_send(name: &axum::http::HeaderName) -> bool {
    name.as_str() != temps_core::gate::GATE_HEADER
}

/// Convert axum's `Body` into a stream of `Result<Bytes, _>` that
/// `reqwest::Body::wrap_stream` accepts. Backpressure preserved.
fn body_to_stream(
    body: Body,
    idle_timeout: Option<Duration>,
) -> impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send + 'static {
    use futures::StreamExt;
    use http_body_util::BodyStream;
    futures::stream::unfold(
        (BodyStream::new(body), false),
        move |(mut stream, finished)| async move {
            if finished {
                return None;
            }
            let frame = match idle_timeout {
                Some(timeout) => match tokio::time::timeout(timeout, stream.next()).await {
                    Ok(frame) => frame,
                    Err(_) => {
                        return Some((
                            Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "request body idle timeout",
                            )),
                            (stream, true),
                        ));
                    }
                },
                None => stream.next().await,
            };
            match frame {
                Some(Ok(frame)) => frame
                    .into_data()
                    .ok()
                    .map(|data| (Ok(data), (stream, false))),
                Some(Err(error)) => Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        error.to_string(),
                    )),
                    (stream, true),
                )),
                None => None,
            }
        },
    )
}

fn extract_host(headers: &HeaderMap) -> Option<String> {
    if headers.get_all("host").iter().count() != 1 {
        return None;
    }
    let authority: axum::http::uri::Authority = headers.get("host")?.to_str().ok()?.parse().ok()?;
    let host = authority.host().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.len() > 253 || host.parse::<IpAddr>().is_ok() {
        return None;
    }
    if !host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    }) {
        return None;
    }
    Some(host)
}

fn error_body(status: StatusCode, message: &str) -> Response {
    let body = format!("{}: {}\n", status.canonical_reason().unwrap_or(""), message);
    let mut resp = (status, body).into_response();
    resp.headers_mut().insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Narrowing the worker's consent from 10.0.0.0/8 to 10.8.0.0/24 refuses a
    /// peer outside the new range on an address applied with the old one;
    /// an admit list the worker could not compute (empty) refuses everyone.
    #[test]
    fn a_private_route_follows_the_consent_as_it_is_now() {
        let store = crate::route_store::RouteStore::new(
            std::env::temp_dir().join(format!("temps-private-admit-{}.json", std::process::id())),
        );
        let old_range = "10.0.0.0/8";
        let peer = |ip: &str| Some(ip.parse::<std::net::IpAddr>().unwrap());
        store.set_private_admit(vec!["10.0.0.0/8".parse().unwrap()]);
        assert!(private_peer_allowed(&store, peer("10.9.0.1"), old_range));
        store.set_private_admit(vec!["10.8.0.0/24".parse().unwrap()]);
        assert!(!private_peer_allowed(&store, peer("10.9.0.1"), old_range));
        assert!(private_peer_allowed(&store, peer("10.8.0.9"), old_range));
        assert!(private_peer_allowed(
            &store,
            peer("::ffff:10.8.0.9"),
            old_range
        ));
        // Still inside consent, but outside the address's own range.
        assert!(!private_peer_allowed(
            &store,
            peer("10.8.0.9"),
            "10.9.0.0/16"
        ));
        store.set_private_admit(Vec::new());
        assert!(!private_peer_allowed(&store, peer("10.8.0.9"), old_range));
        assert!(!private_peer_allowed(&store, None, old_range));
    }
    use crate::route_store::{RouteBackend, RouteEntry, RouteStore};
    use std::path::PathBuf;

    fn route(host: &str, project_id: i32, container_id: &str) -> RouteEntry {
        RouteEntry {
            host: host.to_string(),
            backends: vec![RouteBackend {
                address: format!("{container_id}:3000"),
                container_id: Some(container_id.to_string()),
                container_name: None,
            }],
            deployment_id: Some(project_id * 10),
            project_id: Some(project_id),
            environment_id: Some(project_id * 100),
            gate: None,
            shield: None,
            allowed_callers: Vec::new(),
            allowed_sandboxes: Vec::new(),
        }
    }

    /// #2043: repeated fields survive the relay in order, on an ordinary
    /// response and on a 101 alike; a 101 alone keeps `Connection` and
    /// `Upgrade`, and the gate header never passes.
    #[test]
    fn relayed_response_headers_keep_every_repeated_field() {
        let mut upstream = HeaderMap::new();
        for cookie in ["a=1; Path=/", "b=2; Path=/", "c=3; Path=/"] {
            upstream.append("set-cookie", HeaderValue::from_static(cookie));
        }
        upstream.insert("connection", HeaderValue::from_static("upgrade"));
        upstream.insert("upgrade", HeaderValue::from_static("websocket"));
        upstream.insert(
            temps_core::gate::GATE_HEADER,
            HeaderValue::from_static("sign-in"),
        );

        for keep_hop_by_hop in [false, true] {
            let mut out = HeaderMap::new();
            relay_response_headers(&upstream, &mut out, keep_hop_by_hop);
            let cookies: Vec<_> = out.get_all("set-cookie").iter().collect();
            assert_eq!(
                cookies,
                vec!["a=1; Path=/", "b=2; Path=/", "c=3; Path=/"],
                "keep_hop_by_hop={keep_hop_by_hop}"
            );
            assert_eq!(out.contains_key("connection"), keep_hop_by_hop);
            assert_eq!(out.contains_key("upgrade"), keep_hop_by_hop);
            assert!(!out.contains_key(temps_core::gate::GATE_HEADER));
        }
    }

    const EGRESS_IP: &str = "172.29.0.5";
    const SANDBOX: &str = "temps-sandbox-alpha";

    /// A sandbox's egress proxy as `docker ps` lists it: on the egress
    /// network and on its sandbox's own network.
    fn egress_proxy_summary(sandbox: &str, egress_ip: &str) -> bollard::models::ContainerSummary {
        use bollard::models::{ContainerSummaryNetworkSettings, EndpointSettings};
        let endpoint = |ip: &str| EndpointSettings {
            ip_address: Some(ip.to_string()),
            ..Default::default()
        };
        bollard::models::ContainerSummary {
            id: Some(format!("container-proxy-{sandbox}")),
            names: Some(vec![format!("/temps-sandbox-egress-proxy-v2-{sandbox}")]),
            labels: Some(HashMap::from([
                (
                    "sh.temps.sandbox-egress-policy".to_string(),
                    "1".to_string(),
                ),
                (
                    "sh.temps.sandbox-network-for".to_string(),
                    sandbox.to_string(),
                ),
            ])),
            network_settings: Some(ContainerSummaryNetworkSettings {
                networks: Some(HashMap::from([
                    (
                        temps_sandbox_providers::docker::SANDBOX_EGRESS_NETWORK.to_string(),
                        endpoint(egress_ip),
                    ),
                    (
                        temps_sandbox_providers::docker::sandbox_network_name(sandbox),
                        endpoint("10.250.0.2"),
                    ),
                ])),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn only_the_egress_address_of_a_sandbox_proxy_speaks_for_the_sandbox() {
        let identities = source_identities(vec![egress_proxy_summary(SANDBOX, EGRESS_IP)]);
        let egress: IpAddr = EGRESS_IP.parse().unwrap();
        let inner: IpAddr = "10.250.0.2".parse().unwrap();
        assert_eq!(
            identities.sandboxes.get(&egress).map(|s| &**s),
            Some(SANDBOX)
        );
        assert!(
            !identities.sandboxes.contains_key(&inner),
            "the address on the sandbox's own network is where the sandbox reaches the proxy"
        );
        assert_eq!(identities.containers.len(), 2);

        // A container that only looks like one (no labels) speaks for nobody.
        let mut lookalike = egress_proxy_summary(SANDBOX, EGRESS_IP);
        lookalike.labels = None;
        assert!(source_identities(vec![lookalike]).sandboxes.is_empty());
    }

    /// A proxy for internal calls only, with these identities and routes.
    fn internal_state(
        identities: SourceIdentities,
        routes: Vec<RouteEntry>,
    ) -> (tempfile::TempDir, Arc<ProxyState>) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(RouteStore::new(dir.path().join("routes.json")));
        store.apply_snapshot(1, routes);
        let state = Arc::new(ProxyState {
            client: temps_core::http_client::client(),
            connect_timeout: UPSTREAM_TIMEOUT,
            store,
            docker: None,
            inspection_quotas: Arc::new(RwLock::new(HashMap::new())),
            inspection_concurrency: Arc::new(Semaphore::new(1)),
            caller_identities: Arc::new(RwLock::new(CallerIdentitySnapshot::from_sources(
                identities,
            ))),
            public_mode: false,
            private_mode: false,
            forwarded_proto: "http",
            require_sni: false,
            tunnel_origin: false,
            acme: None,
            acme_relay: Arc::new(AcmeRelayState::new()),
            serve: None,
            tailnet: None,
            cache: None,
        });
        (dir, state)
    }

    async fn call(
        state: &Arc<ProxyState>,
        peer: &str,
        host: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let mut request = Request::builder().uri("/").header("host", host);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut request = request.body(Body::empty()).unwrap();
        let peer: SocketAddr = format!("{peer}:40000").parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        let response = handle(State(Arc::clone(state)), request).await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// The sandbox is whoever Docker says owns the source address. Headers
    /// naming a sandbox, an address or a project change nothing.
    #[tokio::test]
    async fn a_sandbox_identity_cannot_be_claimed_with_headers() {
        let mut granted = route("production.api.temps.local", 42, "container-api");
        granted.allowed_sandboxes =
            vec![temps_core::internal_access::InternalAccessSandboxCaller {
                name: SANDBOX.to_string(),
                public_id: "sbx_alpha0000001".to_string(),
            }];
        let identities = source_identities(vec![
            egress_proxy_summary(SANDBOX, EGRESS_IP),
            egress_proxy_summary("temps-sandbox-beta", "172.29.0.6"),
        ]);
        let (_dir, state) = internal_state(identities, vec![granted]);
        let forged = [
            ("x-temps-sandbox", SANDBOX),
            ("x-temps-caller-sandbox", SANDBOX),
            ("x-forwarded-for", EGRESS_IP),
            ("x-real-ip", EGRESS_IP),
            ("forwarded", "for=172.29.0.5"),
            ("x-temps-project-id", "42"),
        ];

        // Sandbox beta claims to be alpha: refused, as beta.
        let (status, body) =
            call(&state, "172.29.0.6", "production.api.temps.local", &forged).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("sandbox temps-sandbox-beta"), "{body}");
        assert!(!body.contains(SANDBOX), "{body}");

        // An address nobody owns: refused, whatever it claims.
        let (status, body) =
            call(&state, "172.29.0.99", "production.api.temps.local", &forged).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("not accessible from this workload"), "{body}");
    }

    #[tokio::test]
    async fn a_sandbox_without_a_grant_is_told_what_to_add_and_where() {
        let route = route("production.api.temps.local", 42, "container-api");
        let identities = source_identities(vec![egress_proxy_summary(SANDBOX, EGRESS_IP)]);
        let (_dir, state) = internal_state(identities, vec![route]);
        let (status, body) = call(&state, EGRESS_IP, "production.api.temps.local", &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains(&format!("sandbox {SANDBOX}")), "{body}");
        assert!(
            body.contains("Settings > Protection > Internal access"),
            "{body}"
        );
    }

    /// Admitted by the snapshot, the sandbox is still refused when Docker
    /// cannot confirm its egress proxy (here: no Docker at all).
    #[tokio::test]
    async fn a_granted_sandbox_needs_docker_to_confirm_its_proxy() {
        let mut granted = route("production.api.temps.local", 42, "container-api");
        granted.allowed_sandboxes =
            vec![temps_core::internal_access::InternalAccessSandboxCaller {
                name: SANDBOX.to_string(),
                public_id: "sbx_alpha0000001".to_string(),
            }];
        let identities = source_identities(vec![egress_proxy_summary(SANDBOX, EGRESS_IP)]);
        let (_dir, state) = internal_state(identities, vec![granted]);
        let (status, _) = call(&state, EGRESS_IP, "production.api.temps.local", &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// A held port fails the spawn with the bind error, before Docker is
    /// contacted, so the supervisor can explain it and fall back.
    #[tokio::test]
    async fn a_held_port_fails_the_spawn_with_its_bind_error() {
        let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = blocker.local_addr().unwrap();
        let store = Arc::new(RouteStore::new(PathBuf::from("/tmp/unused-routes.json")));
        // Never contacted: the bind fails before the proxy touches Docker.
        let docker = bollard::Docker::connect_with_http(
            "http://127.0.0.1:9",
            1,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let (_stop, stopped) = watch::channel(false);
        let error = spawn(addr, store, docker, stopped).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        drop(blocker);
    }

    #[test]
    fn tunnel_connector_ja4_is_trusted_from_loopback_only() {
        use temps_shield::ja4::Ja4Source;
        const SPEC_JA4: &str = "t13d1516h2_8daaf6152771_e5627efa2ab1";
        let name = HeaderName::from_static("cf-ja4");
        let headers = |value: &'static str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(&name, HeaderValue::from_static(value));
            headers
        };

        let mut from_connector = headers(SPEC_JA4);
        let fingerprint =
            take_forwarded_ja4(&mut from_connector, true, &name, Ja4Source::Cloudflare)
                .expect("a loopback connector is trusted");
        assert_eq!(
            fingerprint.0.ja4.as_ref().map(|ja4| ja4.as_str()),
            Some(SPEC_JA4)
        );
        assert_eq!(fingerprint.0.source, Ja4Source::Cloudflare);
        assert!(from_connector.is_empty(), "the header never goes upstream");

        let mut malformed = headers("not a ja4");
        let fingerprint = take_forwarded_ja4(&mut malformed, true, &name, Ja4Source::Cloudflare)
            .expect("still the connector's request");
        assert_eq!(fingerprint.0.ja4, None);
        assert!(malformed.is_empty());

        let mut elsewhere = headers(SPEC_JA4);
        assert!(take_forwarded_ja4(&mut elsewhere, false, &name, Ja4Source::Cloudflare).is_none());
        assert!(elsewhere.is_empty());
    }

    #[test]
    fn caller_policy_allows_same_project_container() {
        let store = Arc::new(RouteStore::new(PathBuf::from("/tmp/unused-routes.json")));
        let target = route("prod.alpha.temps.local", 42, "container-alpha");
        store.apply_snapshot(1, vec![target.clone()]);

        assert!(store.container_id_has_project("container-alpha", 42));
    }

    #[test]
    fn caller_policy_blocks_cross_project_container() {
        let store = Arc::new(RouteStore::new(PathBuf::from("/tmp/unused-routes.json")));
        let attacker = route("prod.attacker.temps.local", 7, "container-attacker");
        let victim = route("prod.victim.temps.local", 42, "container-victim");
        store.apply_snapshot(1, vec![attacker, victim.clone()]);

        assert!(!store.container_id_has_project("container-attacker", 42));
    }

    #[tokio::test]
    async fn public_request_body_stream_fails_after_idle_timeout() {
        use futures::StreamExt;

        let pending = futures::stream::pending::<Result<bytes::Bytes, std::io::Error>>();
        let mut stream = Box::pin(body_to_stream(
            Body::from_stream(pending),
            Some(Duration::from_millis(10)),
        ));

        let error = stream
            .next()
            .await
            .expect("timeout emits one terminal error")
            .expect_err("stalled request body must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(stream.next().await.is_none());
    }

    #[test]
    fn caller_policy_blocks_unknown_container() {
        let store = Arc::new(RouteStore::new(PathBuf::from("/tmp/unused-routes.json")));
        let target = route("prod.alpha.temps.local", 42, "container-alpha");
        store.apply_snapshot(1, vec![target.clone()]);

        assert!(!store.container_id_has_project("unknown", 42));
    }

    #[test]
    fn caller_identity_lookup_is_memory_only_and_fails_closed() {
        let identities = RwLock::new(CallerIdentitySnapshot::new(HashMap::from([(
            "172.20.1.10".parse().unwrap(),
            "container-alpha".to_string(),
        )])));

        assert_eq!(
            candidate_caller(&identities, "172.20.1.10".parse().unwrap())
                .map(|candidate| candidate.container_id)
                .as_deref(),
            Some("container-alpha")
        );
        assert!(candidate_caller(&identities, "172.20.1.99".parse().unwrap()).is_none());
    }

    #[test]
    fn caller_identity_lookup_rejects_stale_or_cleared_snapshots() {
        let source_ip = "172.20.1.10".parse().unwrap();
        let identities = RwLock::new(CallerIdentitySnapshot {
            identities: HashMap::from([(source_ip, "departed-container".to_string())]),
            sandboxes: HashMap::new(),
            refreshed_at: Instant::now() - IDENTITY_MAX_AGE - Duration::from_millis(1),
        });

        assert!(candidate_caller(&identities, source_ip).is_none());

        let mut snapshot = identities.write();
        snapshot.refreshed_at = Instant::now();
        snapshot.clear();
        drop(snapshot);
        assert!(candidate_caller(&identities, source_ip).is_none());
    }

    #[test]
    fn identity_events_refresh_only_for_network_ownership_changes() {
        use bollard::models::EventMessageTypeEnum;

        let mut event = bollard::models::EventMessage {
            typ: Some(EventMessageTypeEnum::CONTAINER),
            action: Some("start".to_string()),
            ..Default::default()
        };
        assert!(identity_event_requires_refresh(&event));

        event.action = Some("health_status: healthy".to_string());
        assert!(!identity_event_requires_refresh(&event));

        event.typ = Some(EventMessageTypeEnum::NETWORK);
        event.action = Some("disconnect".to_string());
        assert!(identity_event_requires_refresh(&event));
    }

    #[test]
    fn inspection_quotas_are_bounded_and_project_local() {
        let project_a = InspectionQuota::new();
        let project_b = InspectionQuota::new();

        for _ in 0..IDENTITY_INSPECTION_PROJECT_BURST {
            project_a.tokens.try_acquire().unwrap().forget();
        }
        assert!(project_a.tokens.try_acquire().is_err());
        assert!(project_b.tokens.try_acquire().is_ok());

        let first = project_a.concurrency.try_acquire().unwrap();
        let second = project_a.concurrency.try_acquire().unwrap();
        assert!(project_a.concurrency.try_acquire().is_err());
        drop((first, second));
        assert!(project_a.concurrency.try_acquire().is_ok());
    }

    #[test]
    fn acme_gcra_allows_burst_four_and_refills_twice_per_second() {
        let relay = AcmeRelayState::new();
        for _ in 0..4 {
            assert!(relay.try_take_at(0));
        }
        assert!(!relay.try_take_at(0));
        assert!(relay.try_take_at(ACME_GCRA_PERIOD_MICROS));
        assert!(!relay.try_take_at(ACME_GCRA_PERIOD_MICROS));
        assert!(relay.try_take_at(ACME_GCRA_PERIOD_MICROS * 2));
    }

    #[test]
    fn acme_gcra_concurrent_callers_cannot_exceed_global_burst() {
        let relay = Arc::new(AcmeRelayState::new());
        let start = Arc::new(std::sync::Barrier::new(17));
        let callers = (0..16)
            .map(|_| {
                let relay = Arc::clone(&relay);
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    relay.try_take_at(0)
                })
            })
            .collect::<Vec<_>>();
        start.wait();
        let admitted = callers
            .into_iter()
            .map(|caller| caller.join().expect("rate-limit caller completes"))
            .filter(|allowed| *allowed)
            .count();
        assert_eq!(admitted, 4);
    }

    #[tokio::test]
    async fn upgraded_tunnel_permit_stays_saturated_until_detached_task_exits() {
        use std::convert::Infallible;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let backend_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test backend");
        let backend_address = backend_listener.local_addr().expect("backend address");
        let backend = tokio::spawn(async move {
            let (mut socket, _) = backend_listener.accept().await.expect("accept proxy");
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            tokio::time::timeout(Duration::from_secs(1), async {
                while !request.ends_with(b"\r\n\r\n") {
                    socket
                        .read_exact(&mut byte)
                        .await
                        .expect("read upgrade request");
                    request.push(byte[0]);
                }
            })
            .await
            .expect("backend receives upgrade headers");
            socket
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n",
                )
                .await
                .expect("write backend 101");
            let mut drain = [0u8; 32];
            while socket.read(&mut drain).await.expect("drain tunnel") != 0 {}
        });

        let capacity = Arc::new(Semaphore::new(1));
        let proxy_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test proxy");
        let proxy_address = proxy_listener.local_addr().expect("proxy address");
        let proxy_capacity = Arc::clone(&capacity);
        let proxy = tokio::spawn(async move {
            use hyper_util::rt::{TokioExecutor, TokioIo};
            let (stream, _) = proxy_listener.accept().await.expect("accept client");
            let permit = Arc::new(
                proxy_capacity
                    .try_acquire_owned()
                    .expect("test capacity available"),
            );
            let entry = RouteEntry {
                host: "upgrade.example.test".to_string(),
                backends: vec![RouteBackend {
                    address: backend_address.to_string(),
                    container_id: None,
                    container_name: None,
                }],
                deployment_id: Some(1),
                project_id: Some(1),
                environment_id: Some(1),
                gate: None,
                shield: None,
                allowed_callers: Vec::new(),
                allowed_sandboxes: Vec::new(),
            };
            let service = hyper::service::service_fn(move |mut request| {
                request
                    .extensions_mut()
                    .insert(PublicConnectionPermit(Arc::clone(&permit)));
                let entry = entry.clone();
                async move {
                    Ok::<_, Infallible>(
                        proxy_upgrade(
                            &entry,
                            request.map(Body::new),
                            "http",
                            false,
                            UPSTREAM_TIMEOUT,
                        )
                        .await,
                    )
                }
            });
            hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(TokioIo::new(stream), service)
                .await
                .expect("serve upgraded connection");
        });

        let mut client = tokio::net::TcpStream::connect(proxy_address)
            .await
            .expect("connect test client");
        client
            .write_all(
                b"GET /socket HTTP/1.1\r\nhost: upgrade.example.test\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n",
            )
            .await
            .expect("write client upgrade");
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(1), async {
            while !response.ends_with(b"\r\n\r\n") {
                client.read_exact(&mut byte).await.expect("read proxy 101");
                response.push(byte[0]);
            }
        })
        .await
        .expect("client receives proxy 101");
        assert!(response.starts_with(b"HTTP/1.1 101"));
        tokio::time::timeout(Duration::from_secs(1), proxy)
            .await
            .expect("HTTP connection task exits after handing off upgrade")
            .expect("proxy task exits");
        assert!(capacity.clone().try_acquire_owned().is_err());

        drop(client);
        tokio::time::timeout(Duration::from_secs(1), backend)
            .await
            .expect("backend exits after upgraded client closes")
            .expect("backend task exits");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if capacity.clone().try_acquire_owned().is_ok() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("capacity releases after upgraded socket closes");
    }

    #[tokio::test]
    async fn tunnel_idle_deadline_tracks_activity_across_both_directions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut client, tunnel_client) = tokio::io::duplex(256);
        let (tunnel_backend, mut backend) = tokio::io::duplex(256);
        let tunnel = tokio::spawn(copy_tunnel_with_idle(
            tunnel_client,
            tunnel_backend,
            Duration::from_millis(80),
        ));

        for byte in 0u8..6 {
            client.write_all(&[byte]).await.expect("write test byte");
            let mut received = [0u8; 1];
            backend
                .read_exact(&mut received)
                .await
                .expect("read forwarded test byte");
            assert_eq!(received[0], byte);
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert!(
                !tunnel.is_finished(),
                "one-way activity must reset shared idle deadline"
            );
        }

        let result = tokio::time::timeout(Duration::from_millis(200), tunnel)
            .await
            .expect("fully idle tunnel must terminate")
            .expect("tunnel task joins");
        assert_eq!(
            result.expect_err("idle tunnel returns timeout").kind(),
            std::io::ErrorKind::TimedOut
        );
    }
    // ---- a public listener whose backends cannot be reached (ADR-119 D3) ----

    const EDGE_HOST: &str = "app.example.test";

    /// A router as an edge's HTTPS listener builds it, over one open route.
    fn edge_router(
        dir: &tempfile::TempDir,
        backends: &[SocketAddr],
        cache: &Arc<crate::edge_cache::EdgeCache>,
        connect_timeout: Duration,
    ) -> axum::Router {
        edge_listener("https", dir, backends, cache, connect_timeout)
    }

    /// The same for either of an edge's public listeners.
    fn edge_listener(
        forwarded_proto: &'static str,
        dir: &tempfile::TempDir,
        backends: &[SocketAddr],
        cache: &Arc<crate::edge_cache::EdgeCache>,
        connect_timeout: Duration,
    ) -> axum::Router {
        let store = Arc::new(RouteStore::new(dir.path().join("routes.json")));
        store.apply_public_snapshot(crate::route_store::PublicIngressSnapshot {
            enabled: true,
            routes: vec![RouteEntry {
                host: EDGE_HOST.to_string(),
                backends: backends
                    .iter()
                    .map(|address| RouteBackend {
                        address: address.to_string(),
                        container_id: None,
                        container_name: None,
                    })
                    .collect(),
                deployment_id: Some(1),
                project_id: Some(1),
                environment_id: Some(1),
                gate: None,
                shield: None,
                allowed_callers: Vec::new(),
                allowed_sandboxes: Vec::new(),
            }],
            edge_cache: true,
            ..Default::default()
        });
        router_with(
            store,
            RouterOptions {
                forwarded_proto,
                acme: None,
                require_sni: false,
                private_mode: false,
                tunnel_origin: false,
                tailnet: None,
                cache: Some(Arc::clone(cache)),
                connect_timeout,
            },
        )
        .unwrap()
    }

    /// A copy of `/data.json` that is past its freshness and may only stand
    /// in for a backend that cannot answer.
    async fn store_expired_copy(cache: &crate::edge_cache::EdgeCache) {
        cache
            .store(
                crate::edge_cache::CacheKey::new(
                    crate::edge_cache::Scheme::Https,
                    EDGE_HOST,
                    Some(1),
                    "/data.json",
                    crate::edge_cache::EncodingClass::BROWSER,
                ),
                HeaderMap::new(),
                bytes::Bytes::from_static(b"stored"),
                crate::edge_cache::policy::Lifetime {
                    fresh: Duration::ZERO,
                    stale_while_revalidate: Duration::ZERO,
                    stale_if_error: Duration::from_secs(3600),
                    age: Duration::ZERO,
                },
            )
            .await;
    }

    async fn ask_edge(router: axum::Router) -> (StatusCode, Option<String>, bytes::Bytes) {
        ask_edge_with(router, &[]).await
    }

    /// [`ask_edge`] with more request headers.
    async fn ask_edge_with(
        router: axum::Router,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Option<String>, bytes::Bytes) {
        use tower::ServiceExt;
        let mut request = Request::builder()
            .uri("/data.json")
            .header("host", EDGE_HOST)
            .header("accept-encoding", "gzip, br");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = router
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let cache = response
            .headers()
            .get(crate::edge_cache::CACHE_STATUS_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, cache, body)
    }

    /// A backend that neither accepts nor refuses a connection, as one
    /// behind a link that drops packets: its listen queue is kept full. The
    /// returned sockets keep it that way while they live. Linux drops what
    /// a full queue cannot take; other systems refuse it, which is the
    /// case `dropping_backend` covers.
    #[cfg(target_os = "linux")]
    async fn unanswering_backend() -> (
        SocketAddr,
        tokio::net::TcpListener,
        Vec<tokio::net::TcpStream>,
    ) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let address = listener.local_addr().unwrap();
        let mut held = Vec::new();
        loop {
            let connect = tokio::net::TcpStream::connect(address);
            match tokio::time::timeout(Duration::from_millis(300), connect).await {
                Ok(Ok(stream)) => held.push(stream),
                Ok(Err(error)) => panic!("filling the listen queue failed: {error}"),
                Err(_) => break,
            }
            assert!(held.len() < 512, "the listen queue never filled");
        }
        (address, listener, held)
    }

    /// A backend that drops every connection without answering, counting
    /// the connections it was sent.
    async fn dropping_backend() -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });
        (address, connections)
    }

    /// The link to the app drops packets. The visitor gets the stored copy
    /// once the connect timeout passes, not after the operating system's.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_stored_copy_answers_when_the_backend_does_not_accept_the_connection() {
        let (address, _listener, _held) = unanswering_backend().await;
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);
        store_expired_copy(&cache).await;
        let router = edge_router(&dir, &[address], &cache, Duration::from_millis(400));

        let asked = Instant::now();
        let (status, cache_status, body) =
            tokio::time::timeout(Duration::from_secs(20), ask_edge(router))
                .await
                .expect("the edge answers without waiting for the operating system's timeout");

        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache_status.as_deref(), Some("STALE-ERROR"));
        assert_eq!(&body[..], b"stored");
        assert!(
            asked.elapsed() >= Duration::from_millis(350),
            "the backend was given its connect timeout first"
        );
    }

    /// The same link with nothing stored: a 504 after the connect timeout.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_backend_that_does_not_accept_the_connection_is_a_504_after_the_timeout() {
        let (address, _listener, _held) = unanswering_backend().await;
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);
        let router = edge_router(&dir, &[address], &cache, Duration::from_millis(400));

        let (status, cache_status, _) =
            tokio::time::timeout(Duration::from_secs(20), ask_edge(router))
                .await
                .expect("the edge answers without waiting for the operating system's timeout");

        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_ne!(cache_status.as_deref(), Some("STALE-ERROR"));
    }

    /// With a copy to answer from, one unreachable replica is enough: the
    /// visitor does not wait for a timeout per replica.
    #[tokio::test]
    async fn a_stored_copy_answers_after_the_first_backend_fails() {
        let (first, first_connections) = dropping_backend().await;
        let (second, second_connections) = dropping_backend().await;
        let (third, third_connections) = dropping_backend().await;
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);
        store_expired_copy(&cache).await;
        let router = edge_router(
            &dir,
            &[first, second, third],
            &cache,
            Duration::from_secs(5),
        );

        let (status, cache_status, body) = ask_edge(router).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache_status.as_deref(), Some("STALE-ERROR"));
        assert_eq!(&body[..], b"stored");
        let asked = first_connections.load(Ordering::SeqCst)
            + second_connections.load(Ordering::SeqCst)
            + third_connections.load(Ordering::SeqCst);
        assert_eq!(asked, 1, "one backend was asked, not every replica");
    }

    /// With nothing stored, every replica is still tried before the visitor
    /// gets an error.
    #[tokio::test]
    async fn without_a_stored_copy_every_backend_is_tried() {
        let (first, first_connections) = dropping_backend().await;
        let (second, second_connections) = dropping_backend().await;
        let (third, third_connections) = dropping_backend().await;
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);
        let router = edge_router(
            &dir,
            &[first, second, third],
            &cache,
            Duration::from_secs(5),
        );

        let (status, cache_status, _) = ask_edge(router).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_ne!(cache_status.as_deref(), Some("STALE-ERROR"));
        for connections in [first_connections, second_connections, third_connections] {
            assert_eq!(connections.load(Ordering::SeqCst), 1);
        }
    }

    /// An app that answers with the scheme it was told (an absolute link, a
    /// redirect to HTTPS) must never have what it said to the plain
    /// listener served by the TLS one, or the reverse: the two share one
    /// cache and keep their own copies in it.
    #[tokio::test]
    async fn the_two_public_listeners_keep_their_own_copies() {
        let app = axum::Router::new().route(
            "/data.json",
            axum::routing::get(|headers: HeaderMap| async move {
                let scheme = headers
                    .get("x-forwarded-proto")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("none")
                    .to_string();
                (
                    [(axum::http::header::CACHE_CONTROL, "public, max-age=600")],
                    scheme,
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);
        let ask = |scheme: &'static str| {
            ask_edge(edge_listener(
                scheme,
                &dir,
                &[backend],
                &cache,
                Duration::from_secs(5),
            ))
        };

        for (scheme, expected) in [
            ("http", "MISS"),
            ("https", "MISS"),
            ("https", "HIT"),
            ("http", "HIT"),
        ] {
            let (status, cache_status, body) = ask(scheme).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(cache_status.as_deref(), Some(expected), "{scheme}");
            assert_eq!(
                &body[..],
                scheme.as_bytes(),
                "{scheme} got the other's copy"
            );
        }
    }

    /// A forced reload (`Cache-Control: no-cache`) is the visitor asking for
    /// the app's answer: no stored copy answers it, and what the app says
    /// is what the next visitor gets.
    #[tokio::test]
    async fn a_forced_reload_is_answered_by_the_app_and_replaces_the_copy() {
        let answers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&answers);
        let app = axum::Router::new().route(
            "/data.json",
            axum::routing::get(move || {
                let counted = Arc::clone(&counted);
                async move {
                    let number = counted.fetch_add(1, Ordering::SeqCst) + 1;
                    (
                        [(axum::http::header::CACHE_CONTROL, "public, max-age=600")],
                        format!("answer {number}"),
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);
        let ask = |headers: &'static [(&'static str, &'static str)]| {
            ask_edge_with(
                edge_router(&dir, &[backend], &cache, Duration::from_secs(5)),
                headers,
            )
        };
        const FORCED: &[(&str, &str)] = &[("cache-control", "no-cache")];

        for (headers, expected_cache, expected_body) in [
            (&[][..], "MISS", "answer 1"),
            (&[][..], "HIT", "answer 1"),
            // Any other request directive leaves the copy to answer.
            (&[("cache-control", "max-age=0")][..], "HIT", "answer 1"),
            (FORCED, "MISS", "answer 2"),
            (&[][..], "HIT", "answer 2"),
        ] {
            let (status, cache_status, body) = ask(headers).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(cache_status.as_deref(), Some(expected_cache), "{headers:?}");
            assert_eq!(&body[..], expected_body.as_bytes(), "{headers:?}");
        }
        assert_eq!(answers.load(Ordering::SeqCst), 2);
    }

    /// A forced reload is not answered by a stale copy either: the visitor
    /// asked for the app, and is told the app could not answer.
    #[tokio::test]
    async fn a_forced_reload_is_told_when_the_app_cannot_answer() {
        let (backend, _connections) = dropping_backend().await;
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);
        store_expired_copy(&cache).await;
        let router = || edge_router(&dir, &[backend], &cache, Duration::from_secs(5));

        let (status, cache_status, _) =
            ask_edge_with(router(), &[("cache-control", "no-cache")]).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_ne!(cache_status.as_deref(), Some("STALE-ERROR"));

        // The copy is still there for a visitor who did not ask for that.
        let (status, cache_status, body) = ask_edge(router()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache_status.as_deref(), Some("STALE-ERROR"));
        assert_eq!(&body[..], b"stored");
    }

    fn edge_key() -> crate::edge_cache::CacheKey {
        crate::edge_cache::CacheKey::new(
            crate::edge_cache::Scheme::Https,
            EDGE_HOST,
            Some(1),
            "/data.json",
            crate::edge_cache::EncodingClass::BROWSER,
        )
    }

    /// A copy of `/data.json` that is stale from the start and may stand in
    /// for a failing backend for `window`.
    async fn store_copy_for(cache: &crate::edge_cache::EdgeCache, window: Duration) {
        cache
            .store(
                edge_key(),
                HeaderMap::new(),
                bytes::Bytes::from_static(b"stored"),
                crate::edge_cache::policy::Lifetime {
                    fresh: Duration::ZERO,
                    stale_while_revalidate: Duration::ZERO,
                    stale_if_error: window,
                    age: Duration::ZERO,
                },
            )
            .await;
    }

    /// A replica that fails the way these tests need. It notes whether a
    /// copy could still answer when the request reached it, so a test that
    /// was too slow to have one fails instead of proving nothing. While
    /// there is such a copy it holds the request until the copy's window
    /// has run out and then answers `while_usable`; with none, `afterwards`.
    async fn replica_that_outlasts_the_copy(
        cache: &Arc<crate::edge_cache::EdgeCache>,
        while_usable: StatusCode,
        afterwards: StatusCode,
    ) -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        let saw_a_usable_copy = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let noted = Arc::clone(&saw_a_usable_copy);
        let cache = Arc::clone(cache);
        let app = axum::Router::new().route(
            "/data.json",
            axum::routing::get(move || {
                let cache = Arc::clone(&cache);
                let noted = Arc::clone(&noted);
                async move {
                    if cache.find(&edge_key()).await.is_none() {
                        return (afterwards, "from the app");
                    }
                    noted.fetch_add(1, Ordering::SeqCst);
                    while cache.find(&edge_key()).await.is_some() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    (while_usable, "failed")
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (address, saw_a_usable_copy)
    }

    /// RFC 5861 §4: a copy stands in for a failing backend only inside its
    /// `stale-if-error` window. The window is checked again once the
    /// backend has failed: an attempt that outlasts it must not be answered
    /// with a copy that expired while the visitor waited.
    #[tokio::test]
    async fn a_copy_that_expires_while_the_backend_is_asked_does_not_answer() {
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);
        let (backend, saw_a_usable_copy) = replica_that_outlasts_the_copy(
            &cache,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
        store_copy_for(&cache, Duration::from_secs(1)).await;

        let (status, cache_status, body) = ask_edge(edge_router(
            &dir,
            &[backend],
            &cache,
            Duration::from_secs(5),
        ))
        .await;

        assert_eq!(
            saw_a_usable_copy.load(Ordering::SeqCst),
            1,
            "the copy had expired before the backend was asked: nothing was tested"
        );
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_ne!(cache_status.as_deref(), Some("STALE-ERROR"));
        assert_ne!(&body[..], b"stored");
    }

    /// With a copy to answer from, the first replica that cannot be reached
    /// is enough. When the copy runs out during that attempt there is
    /// nothing to answer from, so the other replicas are tried as for a
    /// request that never had a copy.
    #[tokio::test]
    async fn the_other_replicas_are_tried_when_the_copy_expires_during_the_first() {
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);
        // Whichever is asked first holds the request until the copy has
        // expired and fails like an unreachable backend; the other then
        // answers.
        let (first, first_saw) =
            replica_that_outlasts_the_copy(&cache, StatusCode::BAD_GATEWAY, StatusCode::OK).await;
        let (second, second_saw) =
            replica_that_outlasts_the_copy(&cache, StatusCode::BAD_GATEWAY, StatusCode::OK).await;
        store_copy_for(&cache, Duration::from_secs(1)).await;

        let (status, cache_status, body) = ask_edge(edge_router(
            &dir,
            &[first, second],
            &cache,
            Duration::from_secs(5),
        ))
        .await;

        assert_eq!(
            first_saw.load(Ordering::SeqCst) + second_saw.load(Ordering::SeqCst),
            1,
            "the copy had expired before a backend was asked: nothing was tested"
        );
        assert_eq!(status, StatusCode::OK, "the healthy replica was not tried");
        assert_eq!(cache_status.as_deref(), Some("MISS"));
        assert_eq!(&body[..], b"from the app");
    }

    /// The copy a request found may be retired while it waits on the
    /// backend: the app told another request, definitively, that it no
    /// longer offers it. A failure after that is not answered from it.
    #[tokio::test]
    async fn a_copy_retired_while_the_backend_is_asked_does_not_answer() {
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);
        let retired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let noted = Arc::clone(&retired);
        let app_cache = Arc::clone(&cache);
        let app = axum::Router::new().route(
            "/data.json",
            axum::routing::get(move || {
                let cache = Arc::clone(&app_cache);
                let noted = Arc::clone(&noted);
                async move {
                    // What another request's answer would do meanwhile.
                    if let Some(found) = cache.find(&edge_key()).await {
                        cache.retire(&edge_key(), &found.response).await;
                        noted.fetch_add(1, Ordering::SeqCst);
                    }
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        store_expired_copy(&cache).await;

        let (status, cache_status, body) = ask_edge(edge_router(
            &dir,
            &[backend],
            &cache,
            Duration::from_secs(5),
        ))
        .await;

        assert_eq!(retired.load(Ordering::SeqCst), 1);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_ne!(cache_status.as_deref(), Some("STALE-ERROR"));
        assert_ne!(&body[..], b"stored");
    }

    /// The time a backend takes to answer is part of the age of what it
    /// says (RFC 9111 §4.2.3): the age counts from when it was asked.
    #[tokio::test]
    async fn the_time_a_backend_takes_to_answer_counts_towards_the_age() {
        const TAKES: Duration = Duration::from_millis(200);
        let app = axum::Router::new().route(
            "/data.json",
            axum::routing::get(|| async {
                tokio::time::sleep(TAKES).await;
                (
                    [(axum::http::header::CACHE_CONTROL, "public, max-age=600")],
                    "slow to come",
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::TempDir::new().unwrap();
        let (cache, _jobs) = crate::edge_cache::EdgeCache::new(1024 * 1024);

        let (status, cache_status, _) = ask_edge(edge_router(
            &dir,
            &[backend],
            &cache,
            Duration::from_secs(5),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache_status.as_deref(), Some("MISS"));

        let found = cache.find(&edge_key()).await.expect("stored");
        assert!(
            found.response.age() >= TAKES,
            "the age started when the answer arrived: {:?}",
            found.response.age()
        );
    }

    /// The timeout a visitor's request is held to is the control plane
    /// proxy's, not the thirty seconds calls between containers get.
    #[test]
    fn public_listeners_give_a_backend_five_seconds_to_accept() {
        assert_eq!(PUBLIC_UPSTREAM_CONNECT_TIMEOUT, Duration::from_secs(5));
        assert!(PUBLIC_UPSTREAM_CONNECT_TIMEOUT < UPSTREAM_TIMEOUT);
    }
}
