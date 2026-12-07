// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Public worker ingress. Configuration and routes come exclusively from the
//! authenticated control-plane snapshot. Unknown SNI and Host values fail
//! closed; there is no control-plane console fallback.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use serde::Serialize;
use temps_shield::ja4;
use thiserror::Error;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::edge_cache::{CacheStats, EdgeCache};
use crate::route_store::SharedRouteStore;

#[derive(Clone)]
pub struct PublicIngressConfig {
    pub http_address: SocketAddr,
    pub https_address: SocketAddr,
    /// Base64 X25519 private key generated during worker enrollment.
    pub private_key_b64: String,
    pub control_plane_url: String,
    /// Trust root for the control plane, replacing the public roots: the
    /// cluster CA, for a node whose join pinned it (see
    /// [`crate::control_plane_ca`]).
    pub control_plane_ca: Option<crate::ControlPlaneCa>,
    pub node_id: i32,
    pub node_token: String,
    /// The private listener (ADR 064 D5): serves only private addresses,
    /// each to its own range, with no ACME relay; port 80 only redirects.
    pub private: bool,
    /// Who tailnet visitors are, for the private listener's
    /// `tailnet_users` addresses (ADR 065 D6).
    pub tailnet: Option<Arc<crate::tailnet_identity::TailnetIdentity>>,
}

#[derive(Debug, Error)]
pub enum PublicIngressError {
    #[error("failed to bind public ingress listener {address}: {reason}")]
    Bind { address: SocketAddr, reason: String },
    #[error("failed to configure public ingress TLS for {address}: {reason}")]
    Tls { address: SocketAddr, reason: String },
}

pub struct PublicIngressHandle {
    http_address: SocketAddr,
    https_address: SocketAddr,
    running: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// This listener owns the edge cache.
    cache: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicIngressHealth {
    pub running: bool,
    pub last_error: Option<String>,
    pub certificate_count: i64,
    pub route_count: i64,
    pub unsupported_route_count: i64,
    pub unsupported_reasons: Vec<String>,
}

static HEALTH: std::sync::OnceLock<RwLock<PublicIngressHealth>> = std::sync::OnceLock::new();
static LISTENER_RUNNING: AtomicBool = AtomicBool::new(false);
/// The running public listener's edge cache and the store that says whether
/// it is on, for the heartbeat (ADR-119 D3).
static EDGE_CACHE: arc_swap::ArcSwapOption<(Arc<EdgeCache>, SharedRouteStore)> =
    arc_swap::ArcSwapOption::const_empty();

/// Connections one listener holds at once. Past it a new connection is
/// closed at accept, counted nowhere else: the kernel backlog and the
/// client's retry are the queue. Kept-alive connections cost memory, not
/// CPU: about 50 KiB each with TLS, so about 200 MiB at the limit.
const MAX_CONNECTIONS: usize = 4096;
/// A connection that has not sent one complete request head by then is
/// closed.
const FIRST_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection with no new request for this long is closed: after the
/// responses in flight on HTTP/2, at once on an idle HTTP/1.1 connection.
/// A browser's next navigation within it reuses the connection and skips
/// the TCP and TLS handshakes.
const IDLE_TIMEOUT: Duration = Duration::from_secs(75);
/// How often a connection is checked for [`IDLE_TIMEOUT`].
const IDLE_CHECK: Duration = Duration::from_secs(15);
/// Requests in flight on one HTTP/2 connection.
const H2_MAX_STREAMS: u32 = 128;
/// Response bytes buffered per HTTP/2 stream for a client that reads
/// slowly; past it the backend is not read further.
const H2_SEND_BUFFER: usize = 128 * 1024;
/// A peer that does not answer an HTTP/2 ping within the timeout is gone.
/// Largest TLS record written. A visitor cannot read a record until all of
/// it has arrived, and a new connection carries about 14 KB in its first
/// round trip: a full-size 16 KB record never fits, so the first byte of
/// any larger response would wait a second round trip. Three of these fit.
/// The price is 22 bytes of framing per record, about half a percent.
const TLS_RECORD_BYTES: usize = 4096;
const H2_PING_INTERVAL: Duration = Duration::from_secs(20);
const H2_PING_TIMEOUT: Duration = Duration::from_secs(10);

/// Counters of the edge cache, while this node runs one and the control
/// plane has it on.
pub fn edge_cache_stats() -> Option<CacheStats> {
    let running = EDGE_CACHE.load();
    let (cache, store) = &**running.as_ref()?;
    store.edge_cache_enabled().then(|| cache.stats())
}

pub fn health() -> Option<PublicIngressHealth> {
    HEALTH
        .get()
        .and_then(|health| health.read().ok().map(|value| value.clone()))
}

pub fn record_failure(error: impl Into<String>) {
    let health = HEALTH.get_or_init(|| {
        RwLock::new(PublicIngressHealth {
            running: false,
            last_error: None,
            certificate_count: 0,
            route_count: 0,
            unsupported_route_count: 0,
            unsupported_reasons: Vec::new(),
        })
    });
    if let Ok(mut health) = health.write() {
        LISTENER_RUNNING.store(false, Ordering::Release);
        health.running = false;
        health.last_error = Some(error.into());
    }
}

/// Routes this worker's listener serves: the public ones, or on a private
/// listener (ADR 064 D5) the private ones; each needs a prepared certificate.
fn served_route_count(snapshot: &crate::route_store::PublicIngressSnapshot) -> usize {
    snapshot.routes.len()
        + snapshot.gated_routes.len()
        + snapshot.shield_routes.len()
        + snapshot.private_routes.len()
        + snapshot.identity_private_routes.len()
}

fn missing_certificates_error(missing: usize) -> String {
    format!(
        "{missing} route(s) have no prepared exact TLS certificate; HTTPS is unavailable for \
         those hosts"
    )
}

/// What a worker reports while it serves a snapshot older than one sync
/// interval (ADR-080 D7): the control plane has not answered since, and
/// routes, certificates and removals made after `arrived_at` are not here.
/// `None` while the snapshot is no older than a healthy round leaves it.
fn stale_snapshot_error(window: Option<(i64, i64)>, now: i64) -> Option<String> {
    let (arrived_at, expires_at) = window?;
    let interval = i64::try_from(temps_core::worker_sync::ROUTE_SYNC_INTERVAL_SECS).ok()?;
    if now.saturating_sub(arrived_at) <= interval {
        return None;
    }
    let time = |seconds: i64| {
        chrono::DateTime::from_timestamp(seconds, 0).map_or_else(
            || seconds.to_string(),
            |at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )
    };
    Some(format!(
        "serving last snapshot from {}; control plane unreachable. Serving stops at {} unless a \
         sync succeeds first",
        time(arrived_at),
        time(expires_at)
    ))
}

/// Whether `stale` is the first report of an outage. The line names the
/// same two moments for as long as one snapshot is served, so comparing it
/// with the last reported error logs each outage once.
fn starts_an_outage(reported: Option<&str>, stale: &str) -> bool {
    reported != Some(stale)
}

pub fn update_snapshot_health(store: &SharedRouteStore) {
    let snapshot = store.public_ingress_snapshot();
    let (configured_enabled, authorized, prepared_certificate_count) =
        store.public_ingress_runtime_status();
    let missing_certificates =
        served_route_count(&snapshot).saturating_sub(prepared_certificate_count);
    let health = HEALTH.get_or_init(|| {
        RwLock::new(PublicIngressHealth {
            running: false,
            last_error: None,
            certificate_count: 0,
            route_count: 0,
            unsupported_route_count: 0,
            unsupported_reasons: Vec::new(),
        })
    });
    if let Ok(mut health) = health.write() {
        let listener_running = LISTENER_RUNNING.load(Ordering::Acquire);
        health.running = listener_running && configured_enabled && authorized;
        health.certificate_count = prepared_certificate_count as i64;
        health.route_count = served_route_count(&snapshot) as i64;
        health.unsupported_route_count = snapshot.unsupported_route_count as i64;
        health
            .unsupported_reasons
            .clone_from(&snapshot.unsupported_reasons);
        if !listener_running {
            if health.last_error.is_none() {
                health.last_error = Some("public ingress listener is not running".to_string());
            }
        } else if configured_enabled && !authorized {
            health.last_error = Some(
                "public ingress authorization lease expired; waiting for control-plane sync"
                    .to_string(),
            );
        } else if let Some(stale) = stale_snapshot_error(
            store.public_ingress_lease_window(),
            chrono::Utc::now().timestamp(),
        ) {
            // Ahead of a missing certificate: nothing reaches this worker
            // until a sync succeeds, a certificate included.
            if starts_an_outage(health.last_error.as_deref(), &stale) {
                // For whoever is on the node: the heartbeat that carries
                // this line may not get through.
                warn!(status = %stale, "public ingress is serving an old snapshot");
            }
            health.last_error = Some(stale);
        } else if missing_certificates > 0 {
            health.last_error = Some(missing_certificates_error(missing_certificates));
            health.unsupported_reasons.push(
                "wildcard certificate keys are not distributed to workers; affected hosts require exact leaf certificates"
                    .to_string(),
            );
        } else {
            health.last_error = None;
        }
    }
}

impl PublicIngressHandle {
    pub fn http_address(&self) -> SocketAddr {
        self.http_address
    }
    pub fn https_address(&self) -> SocketAddr {
        self.https_address
    }
    pub fn is_ready(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
    pub fn last_error(&self) -> Option<String> {
        health().and_then(|health| health.last_error)
    }

    /// Stop accepting and release both ports. Connections already accepted
    /// finish on their own.
    pub fn stop(self) {
        for task in self.tasks {
            task.abort();
        }
        self.running.store(false, Ordering::Release);
        LISTENER_RUNNING.store(false, Ordering::Release);
        if self.cache {
            EDGE_CACHE.store(None);
        }
    }
}

/// Bind both listeners. Port zero is supported and the actual bound addresses
/// are returned for integration tests and custom bootstrap configurations.
pub async fn spawn(
    config: PublicIngressConfig,
    store: SharedRouteStore,
    shutdown: Arc<Notify>,
) -> Result<PublicIngressHandle, PublicIngressError> {
    let http = tokio::net::TcpListener::bind(config.http_address)
        .await
        .map_err(|error| PublicIngressError::Bind {
            address: config.http_address,
            reason: error.to_string(),
        })?;
    let https = tokio::net::TcpListener::bind(config.https_address)
        .await
        .map_err(|error| PublicIngressError::Bind {
            address: config.https_address,
            reason: error.to_string(),
        })?;
    let http_address = http
        .local_addr()
        .map_err(|error| PublicIngressError::Bind {
            address: config.http_address,
            reason: error.to_string(),
        })?;
    let https_address = https
        .local_addr()
        .map_err(|error| PublicIngressError::Bind {
            address: config.https_address,
            reason: error.to_string(),
        })?;

    // The edge cache (ADR-119 D3), for the direct public listeners only. It
    // holds nothing until the route snapshot turns it on.
    let mut cache_tasks = Vec::new();
    let cache = if config.private {
        None
    } else {
        let (cache, refreshes) = EdgeCache::new(crate::edge_cache::DEFAULT_MEMORY_BYTES);
        let fill_client = temps_core::http_client::client_builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| PublicIngressError::Bind {
                address: https_address,
                reason: format!("edge cache client: {error}"),
            })?;
        let manifest_client = crate::with_control_plane_trust(
            temps_core::http_client::client_builder()
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none()),
            config.control_plane_ca.clone(),
        )
        .build()
        .map_err(|error| PublicIngressError::Bind {
            address: https_address,
            reason: format!("control-plane client: {error}"),
        })?;
        cache_tasks.push(tokio::spawn(crate::edge_cache::run_refresh_worker(
            Arc::clone(&cache),
            fill_client.clone(),
            refreshes,
            Arc::clone(&shutdown),
        )));
        cache_tasks.push(tokio::spawn(crate::edge_cache::prewarm::run(
            Arc::clone(&cache),
            Arc::clone(&store),
            fill_client,
            crate::edge_cache::prewarm::PrewarmConfig {
                control_plane_url: config.control_plane_url.clone(),
                client: manifest_client,
                node_id: config.node_id,
                node_token: config.node_token.clone(),
            },
            Arc::clone(&shutdown),
        )));
        EDGE_CACHE.store(Some(Arc::new((Arc::clone(&cache), Arc::clone(&store)))));
        Some(cache)
    };

    let (http_router, https_router) = if config.private {
        (
            crate::internal_proxy::private_router(
                Arc::clone(&store),
                "http",
                config.tailnet.clone(),
            )
            .map_err(|error| PublicIngressError::Bind {
                address: http_address,
                reason: error.to_string(),
            })?,
            crate::internal_proxy::private_router(
                Arc::clone(&store),
                "https",
                config.tailnet.clone(),
            )
            .map_err(|error| PublicIngressError::Tls {
                address: https_address,
                reason: error.to_string(),
            })?,
        )
    } else {
        let acme_client = crate::with_control_plane_trust(
            temps_core::http_client::client_builder()
                .timeout(std::time::Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none()),
            config.control_plane_ca.clone(),
        )
        .build()
        .map_err(|error| PublicIngressError::Bind {
            address: http_address,
            reason: format!("control-plane client: {error}"),
        })?;
        let http_router = crate::internal_proxy::public_router(
            Arc::clone(&store),
            "http",
            Some(crate::internal_proxy::PublicAcmeConfig {
                control_plane_url: config.control_plane_url.clone(),
                client: acme_client,
                node_id: config.node_id,
                node_token: config.node_token.clone(),
            }),
            cache.clone(),
        )
        .map_err(|error| PublicIngressError::Bind {
            address: http_address,
            reason: error.to_string(),
        })?;
        let https_router =
            crate::internal_proxy::public_router(Arc::clone(&store), "https", None, cache.clone())
                .map_err(|error| PublicIngressError::Tls {
                    address: https_address,
                    reason: error.to_string(),
                })?;
        (http_router, https_router)
    };
    store.configure_public_tls(config.private_key_b64);
    let running = Arc::new(AtomicBool::new(true));
    LISTENER_RUNNING.store(true, Ordering::Release);
    let http_shutdown = Arc::clone(&shutdown);
    let mut tasks = cache_tasks;
    tasks.push(tokio::spawn(serve_http(
        http,
        http_router,
        http_shutdown,
        Arc::clone(&running),
    )));

    let resolver = Arc::new(SnapshotCertResolver::new(
        Arc::clone(&store),
        config.private,
    ));
    let tls_shutdown = Arc::clone(&shutdown);
    tasks.push(tokio::spawn(serve_tls(
        https,
        https_router,
        Arc::new(tls_config(resolver)),
        tls_shutdown,
        Arc::clone(&running),
    )));
    info!(%http_address, %https_address, private = config.private, "worker ingress listening");
    let snapshot = store.public_ingress_snapshot();
    let (_, _, prepared_certificate_count) = store.public_ingress_runtime_status();
    let health = HEALTH.get_or_init(|| {
        RwLock::new(PublicIngressHealth {
            running: true,
            last_error: None,
            certificate_count: prepared_certificate_count as i64,
            route_count: served_route_count(&snapshot) as i64,
            unsupported_route_count: snapshot.unsupported_route_count as i64,
            unsupported_reasons: snapshot.unsupported_reasons.clone(),
        })
    });
    if let Ok(mut health) = health.write() {
        *health = PublicIngressHealth {
            running: true,
            last_error: None,
            certificate_count: prepared_certificate_count as i64,
            route_count: served_route_count(&snapshot) as i64,
            unsupported_route_count: snapshot.unsupported_route_count as i64,
            unsupported_reasons: snapshot.unsupported_reasons.clone(),
        };
    }
    update_snapshot_health(&store);
    let health_store = Arc::clone(&store);
    let health_shutdown = Arc::clone(&shutdown);
    tasks.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = interval.tick() => update_snapshot_health(&health_store),
                _ = health_shutdown.notified() => break,
            }
        }
    }));
    Ok(PublicIngressHandle {
        http_address,
        https_address,
        running,
        tasks,
        cache: cache.is_some(),
    })
}

struct SnapshotCertResolver {
    store: SharedRouteStore,
    /// Hand out certificates for private addresses only, never public ones.
    private: bool,
}

impl std::fmt::Debug for SnapshotCertResolver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SnapshotCertResolver")
            .finish_non_exhaustive()
    }
}

impl SnapshotCertResolver {
    fn new(store: SharedRouteStore, private: bool) -> Self {
        Self { store, private }
    }

    fn load(&self, host: &str) -> Option<Arc<CertifiedKey>> {
        if self.private {
            self.store.lookup_private(host)?;
        } else {
            self.store.lookup_public(host)?;
        }
        self.store.lookup_public_tls_key(host)
    }
}

impl ResolvesServerCert for SnapshotCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.load(
            client_hello
                .server_name()?
                .trim_end_matches('.')
                .to_ascii_lowercase()
                .as_str(),
        )
    }
}

/// The listener's TLS settings, whatever certificates it serves.
fn tls_config(resolver: Arc<dyn rustls::server::ResolvesServerCert>) -> rustls::ServerConfig {
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    // HTTP/2 first: a browser then sends every request of a page down one
    // connection instead of opening six.
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    tls.max_fragment_size = Some(TLS_RECORD_BYTES);
    tls
}

/// Send what is written at once. Without it the kernel holds a small write
/// until the previous one is acknowledged, which a kept-alive or HTTP/2
/// connection does all the time (headers, then body; frame after frame),
/// and each hold is tens of milliseconds for the visitor.
fn send_at_once(stream: &tokio::net::TcpStream) {
    if let Err(error) = stream.set_nodelay(true) {
        debug!(%error, "could not turn off write coalescing on a public connection");
    }
}

async fn serve_tls(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    config: Arc<rustls::ServerConfig>,
    shutdown: Arc<Notify>,
    running: Arc<AtomicBool>,
) {
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    let connections = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let accepted = tokio::select! { _ = shutdown.notified() => break, accepted = listener.accept() => accepted };
        let Ok((stream, peer)) = accepted else {
            record_failure("public HTTPS listener failed while accepting a connection");
            break;
        };
        send_at_once(&stream);
        let acceptor = acceptor.clone();
        let router = router.clone();
        let Ok(connection_permit) = Arc::clone(&connections).try_acquire_owned() else {
            continue;
        };
        tokio::spawn(async move {
            let connection_permit = Arc::new(connection_permit);
            // ADR 066, I6: rustls keeps no ClientHello extensions it does not
            // know, so the JA4 comes from the raw hello, read first and then
            // handed to rustls whole. The handshake timeout covers both; a
            // connection that sends no ClientHello fails in rustls as before.
            let handshake = async move {
                let mut stream = stream;
                let mut read = Vec::with_capacity(2048);
                let ja4 = ja4::read_client_hello(&mut stream, &mut read)
                    .await
                    .map(|hello| ja4::ja4(&hello, ja4::Transport::Tcp));
                let stream = acceptor
                    .accept(crate::rewind::Rewind::new(read, stream))
                    .await?;
                Ok::<_, std::io::Error>((stream, ja4))
            };
            let Ok(Ok((stream, ja4))) =
                tokio::time::timeout(std::time::Duration::from_secs(10), handshake).await
            else {
                return;
            };
            let fingerprint =
                crate::internal_proxy::PublicClientFingerprint(ja4::ClientFingerprint {
                    ja4,
                    source: ja4::Ja4Source::Direct,
                });
            let Some(sni) = stream
                .get_ref()
                .1
                .server_name()
                .map(|name| name.trim_end_matches('.').to_ascii_lowercase())
            else {
                return;
            };
            serve_connection(
                stream,
                router,
                move |extensions: &mut http::Extensions| {
                    extensions.insert(crate::internal_proxy::PublicTlsSni(sni.clone()));
                    extensions.insert(fingerprint);
                    extensions.insert(crate::internal_proxy::PublicPeer(peer));
                    extensions.insert(crate::internal_proxy::PublicConnectionPermit(Arc::clone(
                        &connection_permit,
                    )));
                },
                Protocols::Negotiated,
                "public HTTPS connection failed",
            )
            .await;
        });
    }
    running.store(false, Ordering::Release);
    LISTENER_RUNNING.store(false, Ordering::Release);
}

async fn serve_http(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    shutdown: Arc<Notify>,
    running: Arc<AtomicBool>,
) {
    let connections = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let accepted = tokio::select! { _ = shutdown.notified() => break, accepted = listener.accept() => accepted };
        let Ok((stream, peer)) = accepted else {
            record_failure("public HTTP listener failed while accepting a connection");
            break;
        };
        send_at_once(&stream);
        let Ok(connection_permit) = Arc::clone(&connections).try_acquire_owned() else {
            continue;
        };
        let router = router.clone();
        tokio::spawn(async move {
            let connection_permit = Arc::new(connection_permit);
            serve_connection(
                stream,
                router,
                move |extensions: &mut http::Extensions| {
                    extensions.insert(crate::internal_proxy::PublicPeer(peer));
                    extensions.insert(crate::internal_proxy::PublicConnectionPermit(Arc::clone(
                        &connection_permit,
                    )));
                },
                Protocols::Http1,
                "public HTTP connection failed",
            )
            .await;
        });
    }
    running.store(false, Ordering::Release);
    LISTENER_RUNNING.store(false, Ordering::Release);
}

/// Which HTTP versions a listener speaks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocols {
    /// HTTP/1.1 only: the plain listener, which redirects and answers
    /// ACME and probes.
    Http1,
    /// HTTP/2 or HTTP/1.1, as the TLS handshake negotiated.
    Negotiated,
}

/// An HTTP/2 request names its host in `:authority` and carries no `Host`
/// header. Routing, the server-name check and the backend all read `Host`,
/// so it is set from the authority, replacing any the client also sent.
fn host_from_authority<B>(request: &mut hyper::Request<B>) {
    if request.version() != hyper::Version::HTTP_2 {
        return;
    }
    let Some(host) = request
        .uri()
        .authority()
        .and_then(|authority| http::HeaderValue::from_str(authority.as_str()).ok())
    else {
        return;
    };
    request.headers_mut().insert(http::header::HOST, host);
}

/// Serve one accepted connection until it ends. Requests are kept alive
/// and, on TLS, multiplexed; the connection is closed when no complete
/// request arrives within [`FIRST_REQUEST_TIMEOUT`], or none for
/// [`IDLE_TIMEOUT`] after that.
async fn serve_connection<S>(
    stream: S,
    router: axum::Router,
    mark: impl Fn(&mut http::Extensions) + Send + Sync + 'static,
    protocols: Protocols,
    failure: &'static str,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
    use tower::Service;

    let started = Instant::now();
    let first_request = Arc::new(Notify::new());
    let last_request = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let service = hyper::service::service_fn({
        let first_request = Arc::clone(&first_request);
        let last_request = Arc::clone(&last_request);
        move |mut request: hyper::Request<hyper::body::Incoming>| {
            first_request.notify_one();
            last_request.store(
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
            host_from_authority(&mut request);
            mark(request.extensions_mut());
            let mut router = router.clone();
            async move { router.call(request).await }
        }
    });
    let watch = ConnectionWatch {
        started,
        first_request,
        last_request,
        failure,
    };
    match protocols {
        // hyper-util's builder reads the protocol off the wire for a
        // connection that may upgrade, whatever it was told to speak, so
        // the HTTP/1.1 listener uses the HTTP/1.1 server itself.
        Protocols::Http1 => {
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .timer(TokioTimer::new())
                .header_read_timeout(IDLE_TIMEOUT);
            let connection = builder
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades();
            watch
                .drive(connection, |connection| connection.graceful_shutdown())
                .await;
        }
        Protocols::Negotiated => {
            let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout(IDLE_TIMEOUT);
            builder
                .http2()
                .timer(TokioTimer::new())
                .keep_alive_interval(H2_PING_INTERVAL)
                .keep_alive_timeout(H2_PING_TIMEOUT)
                .max_concurrent_streams(H2_MAX_STREAMS)
                .max_send_buf_size(H2_SEND_BUFFER);
            let connection = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
            watch
                .drive(connection, |connection| connection.graceful_shutdown())
                .await;
        }
    }
}

/// When a connection's requests arrived, to close it on time.
struct ConnectionWatch {
    started: Instant,
    first_request: Arc<Notify>,
    /// Milliseconds after `started` at which the last request began.
    last_request: Arc<std::sync::atomic::AtomicU64>,
    failure: &'static str,
}

impl ConnectionWatch {
    /// Run `connection` to its end, closing it when no complete request
    /// arrives within [`FIRST_REQUEST_TIMEOUT`], or none for
    /// [`IDLE_TIMEOUT`] after that.
    async fn drive<C, E>(self, connection: C, shut_down: impl Fn(std::pin::Pin<&mut C>))
    where
        C: std::future::Future<Output = Result<(), E>>,
        E: std::fmt::Display,
    {
        let failure = self.failure;
        tokio::pin!(connection);
        tokio::select! {
            result = &mut connection => {
                if let Err(error) = result {
                    warn!(%error, "{failure}");
                }
                return;
            }
            _ = self.first_request.notified() => {}
            _ = tokio::time::sleep(FIRST_REQUEST_TIMEOUT) => return,
        }
        let mut closing = false;
        loop {
            tokio::select! {
                result = &mut connection => {
                    if let Err(error) = result {
                        warn!(%error, "{failure}");
                    }
                    return;
                }
                _ = tokio::time::sleep(IDLE_CHECK), if !closing => {
                    let last = Duration::from_millis(self.last_request.load(Ordering::Relaxed));
                    if self.started.elapsed().saturating_sub(last) >= IDLE_TIMEOUT {
                        // Responses in flight finish; nothing new is accepted.
                        shut_down(connection.as_mut());
                        closing = true;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route_store::{PrivateRouteEntry, PublicIngressSnapshot, RouteEntry};

    /// 2026-11-01T00:00:00Z.
    const ARRIVED: i64 = 1_793_491_200;
    const WEEK: i64 = 7 * 24 * 60 * 60;

    #[test]
    fn a_snapshot_within_one_sync_interval_is_not_reported() {
        let interval = temps_core::worker_sync::ROUTE_SYNC_INTERVAL_SECS as i64;
        let window = Some((ARRIVED, ARRIVED + WEEK));
        assert_eq!(stale_snapshot_error(window, ARRIVED), None);
        assert_eq!(stale_snapshot_error(window, ARRIVED + interval), None);
        // A clock set back never makes a fresh snapshot look old.
        assert_eq!(stale_snapshot_error(window, ARRIVED - 3600), None);
        // Nothing is served without a lease, so nothing is stale.
        assert_eq!(stale_snapshot_error(None, ARRIVED + WEEK), None);
    }

    #[test]
    fn an_outage_is_logged_once_and_a_later_one_again() {
        let interval = temps_core::worker_sync::ROUTE_SYNC_INTERVAL_SECS as i64;
        let window = Some((ARRIVED, ARRIVED + WEEK));
        let first = stale_snapshot_error(window, ARRIVED + interval + 1).unwrap();
        // Healthy before, or reporting something else: the outage starts.
        assert!(starts_an_outage(None, &first));
        assert!(starts_an_outage(
            Some("public ingress listener is not running"),
            &first
        ));
        // Every later health update of the same outage says the same line.
        let days_in = stale_snapshot_error(window, ARRIVED + 3 * 24 * 60 * 60).unwrap();
        assert!(!starts_an_outage(Some(&first), &days_in));
        // A sync got through and the control plane went away again.
        let later = Some((ARRIVED + WEEK, ARRIVED + 2 * WEEK));
        let second = stale_snapshot_error(later, ARRIVED + WEEK + interval + 1).unwrap();
        assert!(starts_an_outage(Some(&first), &second));
    }

    #[test]
    fn a_snapshot_older_than_one_sync_interval_says_when_it_arrived_and_when_it_ends() {
        let interval = temps_core::worker_sync::ROUTE_SYNC_INTERVAL_SECS as i64;
        let window = Some((ARRIVED, ARRIVED + WEEK));
        let line = stale_snapshot_error(window, ARRIVED + interval + 1).unwrap();
        assert_eq!(
            line,
            "serving last snapshot from 2026-11-01T00:00:00Z; control plane unreachable. \
             Serving stops at 2026-11-08T00:00:00Z unless a sync succeeds first"
        );
        // Three days in, the same snapshot and the same end.
        assert_eq!(
            stale_snapshot_error(window, ARRIVED + 3 * 24 * 60 * 60).unwrap(),
            line
        );
    }

    #[test]
    fn a_worker_restarted_during_an_outage_reports_the_snapshot_it_came_back_with() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("routes.json");
        let store = crate::route_store::RouteStore::new(path.clone());
        store.apply_public_snapshot(PublicIngressSnapshot {
            enabled: true,
            lease_secs: Some(WEEK as u64),
            ..PublicIngressSnapshot::default()
        });
        let now = chrono::Utc::now().timestamp();
        // Just synced: healthy.
        assert_eq!(
            stale_snapshot_error(store.public_ingress_lease_window(), now),
            None
        );

        // The file as it is two days into an outage.
        let mut on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        on_disk["public_ingress_expires_at"] = serde_json::json!(now + 5 * 24 * 60 * 60);
        std::fs::write(&path, on_disk.to_string()).unwrap();
        let restarted = crate::route_store::RouteStore::new(path);
        restarted.load_from_disk();

        let line = stale_snapshot_error(restarted.public_ingress_lease_window(), now).unwrap();
        assert!(line.starts_with("serving last snapshot from "), "{line}");
        assert!(line.contains("; control plane unreachable"), "{line}");

        // Refused (what the sync client applies on a 401, 403 or 404):
        // nothing is served, so nothing is reported as stale, then or later.
        restarted.apply_public_snapshot(PublicIngressSnapshot::default());
        assert_eq!(
            stale_snapshot_error(restarted.public_ingress_lease_window(), now + WEEK),
            None
        );
    }

    fn route(host: &str) -> RouteEntry {
        RouteEntry {
            host: host.into(),
            backends: Vec::new(),
            deployment_id: None,
            project_id: None,
            environment_id: None,
            gate: None,
            shield: None,
            allowed_callers: Vec::new(),
            allowed_sandboxes: Vec::new(),
        }
    }

    // A private-mode worker gets private routes and no public ones; they
    // count, and the certificate error does not call them public.
    #[test]
    fn private_routes_count_and_the_certificate_error_is_neutral() {
        let snapshot = PublicIngressSnapshot {
            private_routes: vec![PrivateRouteEntry {
                route: route("app.tail.example"),
                address_id: "a1".into(),
                range: "100.64.0.0/10".into(),
                listener: "100.64.0.7".into(),
                principals: None,
            }],
            ..Default::default()
        };
        assert_eq!(served_route_count(&snapshot), 1);
        let message = missing_certificates_error(1);
        assert!(
            message.starts_with("1 route(s) have no prepared"),
            "{message}"
        );
        assert!(!message.contains("public"), "{message}");
    }

    /// A listener's connection over an in-memory pipe, answering every
    /// request with the `Host` it routed on.
    fn connection(protocols: Protocols) -> tokio::io::DuplexStream {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let router = axum::Router::new().fallback(|headers: http::HeaderMap| async move {
            headers
                .get(http::header::HOST)
                .and_then(|host| host.to_str().ok())
                .unwrap_or("none")
                .to_string()
        });
        tokio::spawn(serve_connection(
            server,
            router,
            |_| {},
            protocols,
            "test connection failed",
        ));
        client
    }

    /// Read one `content-length` response and return its body.
    async fn read_response(stream: &mut tokio::io::DuplexStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut received = Vec::new();
        loop {
            let text = String::from_utf8_lossy(&received).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .and_then(|value| value.parse().ok())
                    .expect("response declares its length");
                if body.len() >= length {
                    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
                    return body[..length].to_string();
                }
            }
            let mut chunk = [0u8; 1024];
            let read = stream.read(&mut chunk).await.expect("read response");
            assert!(read > 0, "connection closed before the response ended");
            received.extend_from_slice(&chunk[..read]);
        }
    }

    /// How long until the listener closes the connection.
    async fn time_until_closed(stream: &mut tokio::io::DuplexStream) -> Duration {
        use tokio::io::AsyncReadExt;
        let waiting = tokio::time::Instant::now();
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await.expect("read to close");
        assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
        waiting.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_serves_one_request_after_another() {
        use tokio::io::AsyncWriteExt;
        let mut stream = connection(Protocols::Http1);
        for host in ["one.example.test", "two.example.test"] {
            stream
                .write_all(format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
                .await
                .expect("write request");
            assert_eq!(read_response(&mut stream).await, host);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_sends_no_request_is_closed_after_ten_seconds() {
        use tokio::io::AsyncWriteExt;
        let mut stream = connection(Protocols::Negotiated);
        // Half a request head, then nothing: it holds no slot for long.
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: slow.example.test\r\n")
            .await
            .expect("write partial request");
        let waited = time_until_closed(&mut stream).await;
        assert!(
            waited >= FIRST_REQUEST_TIMEOUT && waited < FIRST_REQUEST_TIMEOUT + IDLE_CHECK,
            "{waited:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_kept_alive_connection_is_closed() {
        use tokio::io::AsyncWriteExt;
        let mut stream = connection(Protocols::Http1);
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: app.example.test\r\n\r\n")
            .await
            .expect("write request");
        assert_eq!(read_response(&mut stream).await, "app.example.test");

        let waited = time_until_closed(&mut stream).await;
        assert!(
            waited >= IDLE_TIMEOUT && waited <= IDLE_TIMEOUT + IDLE_CHECK,
            "{waited:?}"
        );
    }

    #[tokio::test]
    async fn http2_requests_share_a_connection_and_route_on_their_authority() {
        use http_body_util::BodyExt;
        use hyper_util::rt::{TokioExecutor, TokioIo};

        let stream = connection(Protocols::Negotiated);
        let (mut sender, driver) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                .await
                .expect("HTTP/2 handshake");
        tokio::spawn(driver);

        let ask = |sender: &mut hyper::client::conn::http2::SendRequest<String>, host: &str| {
            let request = hyper::Request::builder()
                .uri(format!("https://{host}/"))
                // A `Host` that disagrees with the authority is not believed.
                .header(http::header::HOST, "other.example.test")
                .body(String::new())
                .expect("build request");
            sender.send_request(request)
        };
        let (first, second) = tokio::join!(
            ask(&mut sender.clone(), "one.example.test"),
            ask(&mut sender, "two.example.test"),
        );
        for (response, host) in [(first, "one.example.test"), (second, "two.example.test")] {
            let response = response.expect("HTTP/2 response");
            assert_eq!(response.version(), hyper::Version::HTTP_2);
            let body = response.into_body().collect().await.expect("read body");
            assert_eq!(body.to_bytes(), host.as_bytes());
        }
    }

    #[tokio::test]
    async fn the_plain_listener_refuses_http2() {
        use hyper_util::rt::{TokioExecutor, TokioIo};

        let stream = connection(Protocols::Http1);
        let outcome = async {
            let (mut sender, driver) = hyper::client::conn::http2::handshake::<_, _, String>(
                TokioExecutor::new(),
                TokioIo::new(stream),
            )
            .await?;
            tokio::spawn(driver);
            let request = hyper::Request::builder()
                .uri("http://app.example.test/")
                .body(String::new())
                .expect("build request");
            sender.send_request(request).await
        }
        .await;
        assert!(outcome.is_err(), "the plain listener answered HTTP/2");
    }

    #[derive(Debug)]
    struct NoCertificates;

    impl rustls::server::ResolvesServerCert for NoCertificates {
        fn resolve(
            &self,
            _hello: rustls::server::ClientHello<'_>,
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            None
        }
    }

    #[test]
    fn tls_offers_http2_first_and_writes_records_that_fit_a_new_connection() {
        temps_core::tls_provider::install_default();
        let tls = tls_config(Arc::new(NoCertificates));
        assert_eq!(
            tls.alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );
        // Three records and their framing within ten 1,460-byte segments.
        let record = tls.max_fragment_size.expect("a record size is set");
        assert_eq!(record, TLS_RECORD_BYTES);
        assert!(3 * (record + 22) <= 10 * 1460, "{record}");
    }

    #[derive(Debug)]
    struct OneCertificate(Arc<rustls::sign::CertifiedKey>);

    impl rustls::server::ResolvesServerCert for OneCertificate {
        fn resolve(
            &self,
            _hello: rustls::server::ClientHello<'_>,
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            Some(self.0.clone())
        }
    }

    /// Handshake a visitor on `visitor` with the public listener's own TLS
    /// settings, serving a certificate for `app.example.test`, and return
    /// the key exchange group each end reports, visitor first.
    fn visitor_key_exchange(
        visitor: Arc<rustls::crypto::CryptoProvider>,
    ) -> (rustls::NamedGroup, rustls::NamedGroup) {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};

        // `temps` installs the process provider at startup.
        temps_core::tls_provider::install_default();
        let ca = temps_core::node_pki::generate_cluster_ca().expect("test CA");
        let sans = ["app.example.test".to_string()];
        let csr = temps_core::node_pki::generate_node_keypair_csr("app.example.test", &sans)
            .expect("test CSR");
        let leaf =
            temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans)
                .expect("test leaf");
        let key = temps_core::tls_provider::crypto_provider()
            .key_provider
            .load_private_key(PrivateKeyDer::from_pem_slice(csr.key_pem.as_bytes()).expect("key"))
            .expect("load key");
        let certified = rustls::sign::CertifiedKey::new(
            vec![CertificateDer::from_pem_slice(leaf.cert_pem.as_bytes()).expect("leaf")],
            key,
        );
        let server = tls_config(Arc::new(OneCertificate(Arc::new(certified))));

        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(ca.cert_pem.as_bytes()).expect("CA"))
            .expect("trust the test CA");
        let client = rustls::ClientConfig::builder_with_provider(visitor)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        crate::server::key_exchange_tests::key_exchange(
            rustls::ClientConnection::new(
                Arc::new(client),
                ServerName::try_from("app.example.test").expect("name"),
            )
            .expect("client"),
            rustls::ServerConnection::new(Arc::new(server)).expect("server"),
        )
    }

    /// A visitor that offers the post-quantum hybrid, as current browsers
    /// do, gets it from an edge node's public listener (ADR-126).
    #[test]
    fn the_public_listener_agrees_on_the_hybrid_key_exchange_when_the_visitor_offers_it() {
        assert_eq!(
            visitor_key_exchange(temps_core::tls_provider::crypto_provider()),
            (
                rustls::NamedGroup::X25519MLKEM768,
                rustls::NamedGroup::X25519MLKEM768
            )
        );
    }

    /// The hybrid is preferred, not required: a visitor with classical key
    /// exchange only is served as before.
    #[test]
    fn the_public_listener_still_serves_a_classical_only_visitor() {
        #[allow(
            clippy::disallowed_methods,
            deprecated,
            reason = "ring is the classical-only client: it has no ML-KEM"
        )]
        let classical = Arc::new(rustls::crypto::CryptoProvider {
            // The order of ring's key exchange groups before rustls 0.23.48, which
            // every release from before the switch shipped with.
            kx_groups: vec![
                rustls::crypto::ring::kx_group::X25519,
                rustls::crypto::ring::kx_group::SECP256R1,
                rustls::crypto::ring::kx_group::SECP384R1,
            ],
            ..rustls::crypto::ring::default_provider()
        });
        assert_eq!(
            visitor_key_exchange(classical),
            (rustls::NamedGroup::X25519, rustls::NamedGroup::X25519)
        );
    }

    #[tokio::test]
    async fn an_accepted_connection_sends_small_writes_at_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let (_client, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
        let (stream, _) = accepted.expect("accept");
        assert!(!stream.nodelay().expect("read the option"));
        send_at_once(&stream);
        assert!(stream.nodelay().expect("read the option"));
    }

    #[test]
    fn only_an_http2_request_takes_its_host_from_the_authority() {
        let request = |version| {
            let mut request = hyper::Request::builder()
                .uri("https://app.example.test:8443/path")
                .header(http::header::HOST, "other.example.test")
                .body(())
                .expect("build request");
            *request.version_mut() = version;
            host_from_authority(&mut request);
            request.headers()[http::header::HOST].clone()
        };
        assert_eq!(request(hyper::Version::HTTP_2), "app.example.test:8443");
        assert_eq!(request(hyper::Version::HTTP_11), "other.example.test");
    }
}
