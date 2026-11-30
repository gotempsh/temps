// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Benchmark for ADR-119: is a Temps edge faster for a visitor than a CDN
//! in front of Temps, and than no edge at all?
//!
//! Three ways to the same app, each over links with a simulated round-trip
//! time, in one process and with no privileges:
//!
//! - **edge**: client → Temps edge (near) → app (far). The edge is the real
//!   public ingress listener of this crate, with its cache, deploy-time
//!   pre-warm and kept-alive upstream connections.
//! - **cdn**: client → CDN-like proxy (near) → origin over TLS (far). It
//!   fills on demand and starts cold. Measured twice: opening a new origin
//!   connection for every miss (a site with little traffic), and reusing
//!   origin connections (a busy one).
//! - **direct**: client → origin over TLS (far).
//!
//! The links model round trips and TCP slow start (ten segments, doubling
//! each round trip, reset after idle). They do not model loss, jitter,
//! HTTP/3 or 0-RTT. See `tools/edge-bench/README.md`.
//!
//! ```text
//! cargo run --release -p temps-node-agent --example edge_bench -- --profile us-east
//! ```

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use futures::StreamExt;
use temps_core::worker_ingress::{PrewarmAsset, PrewarmManifest};
use temps_node_agent::public_ingress::{self, PublicIngressConfig};
use temps_node_agent::route_store::{
    PublicIngressCertBundle, PublicIngressCertificates, PublicIngressSnapshot, RouteBackend,
    RouteEntry, RouteStore,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

const HOST: &str = "app.example.test";
const DEPLOYMENT_ID: i32 = 1;
const NODE_ID: i32 = 1;
const NODE_TOKEN: &str = "bench-node-token";

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Options {
    profile: String,
    iterations: usize,
    /// Round-trip times, in milliseconds.
    edge_rtt: u64,
    cdn_rtt: u64,
    origin_rtt: u64,
    direct_rtt: u64,
    asset_kb: usize,
    think_ms: u64,
    slow_start: bool,
    idle_reset: bool,
    /// Directory every sample is written to, in the order it was taken.
    raw: Option<std::path::PathBuf>,
}

impl Options {
    fn profile(name: &str) -> Option<(u64, u64, u64, u64)> {
        // (client↔edge, client↔CDN, edge or CDN↔origin, client↔origin).
        // The CDN is always given the nearer point of presence.
        match name {
            // A visitor on the US east coast, an edge in the same region,
            // an origin in western Europe.
            "us-east" => Some((20, 10, 90, 100)),
            "us-west" => Some((25, 10, 150, 160)),
            "asia" => Some((40, 15, 220, 240)),
            // The edge as close as the CDN: what the edge is worth when
            // distance is taken out of the comparison.
            "same-distance" => Some((10, 10, 90, 100)),
            _ => None,
        }
    }

    fn parse() -> Result<Self> {
        let mut options = Options {
            profile: "us-east".to_string(),
            iterations: 20,
            edge_rtt: 20,
            cdn_rtt: 10,
            origin_rtt: 90,
            direct_rtt: 100,
            asset_kb: 150,
            think_ms: 20,
            slow_start: true,
            idle_reset: true,
            raw: None,
        };
        let mut args = std::env::args().skip(1);
        let mut overrides: Vec<(String, u64)> = Vec::new();
        while let Some(flag) = args.next() {
            let mut value = |name: &str| -> Result<String> {
                args.next()
                    .ok_or_else(|| format!("{name} needs a value").into())
            };
            match flag.as_str() {
                "--profile" => options.profile = value("--profile")?,
                "--iterations" => options.iterations = value("--iterations")?.parse()?,
                "--asset-kb" => options.asset_kb = value("--asset-kb")?.parse()?,
                "--think-ms" => options.think_ms = value("--think-ms")?.parse()?,
                "--edge-rtt-ms" | "--cdn-rtt-ms" | "--origin-rtt-ms" | "--direct-rtt-ms" => {
                    overrides.push((flag.clone(), value(&flag)?.parse()?));
                }
                "--no-slow-start" => options.slow_start = false,
                "--no-idle-reset" => options.idle_reset = false,
                "--raw" => options.raw = Some(value("--raw")?.into()),
                "--help" | "-h" => {
                    println!(
                        "edge_bench [--profile us-east|us-west|asia|same-distance] \
                         [--iterations N] [--edge-rtt-ms N] [--cdn-rtt-ms N] \
                         [--origin-rtt-ms N] [--direct-rtt-ms N] [--asset-kb N] \
                         [--think-ms N] [--no-slow-start] [--no-idle-reset] [--raw DIRECTORY]"
                    );
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument {other}").into()),
            }
        }
        let (edge, cdn, origin, direct) = Options::profile(&options.profile)
            .ok_or_else(|| format!("unknown profile {}", options.profile))?;
        options.edge_rtt = edge;
        options.cdn_rtt = cdn;
        options.origin_rtt = origin;
        options.direct_rtt = direct;
        for (flag, value) in overrides {
            match flag.as_str() {
                "--edge-rtt-ms" => options.edge_rtt = value,
                "--cdn-rtt-ms" => options.cdn_rtt = value,
                "--origin-rtt-ms" => options.origin_rtt = value,
                _ => options.direct_rtt = value,
            }
        }
        if options.iterations == 0 {
            return Err("--iterations must be at least 1".into());
        }
        Ok(options)
    }
}

// ---------------------------------------------------------------------------
// Simulated links
// ---------------------------------------------------------------------------

/// Bumped between measurements: every simulated connection then starts
/// again from the initial congestion window, as a TCP connection does after
/// an idle period (Linux `tcp_slow_start_after_idle`, on by default).
static IDLE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Ten segments of 1,460 bytes (RFC 6928).
const INITIAL_WINDOW: usize = 14_600;
const MAX_WINDOW: usize = 4 * 1024 * 1024;
/// The TLS record size of the CDN stand-in.
const CDN_TLS_RECORD_BYTES: usize = 4096;

#[derive(Clone, Copy)]
struct Link {
    rtt: Duration,
    slow_start: bool,
}

/// One direction of one simulated connection: when bytes handed to it
/// arrive at the other end.
struct Shaper {
    link: Link,
    /// Nothing leaves before the TCP handshake has finished.
    not_before: Option<Instant>,
    window: usize,
    round_start: Option<Instant>,
    used: usize,
    epoch: u64,
}

impl Shaper {
    fn new(link: Link, not_before: Option<Instant>) -> Self {
        Self {
            link,
            not_before,
            window: INITIAL_WINDOW,
            round_start: None,
            used: 0,
            epoch: IDLE_EPOCH.load(Ordering::Relaxed),
        }
    }

    /// Split `len` bytes read at `now` into pieces with their arrival time.
    fn schedule(&mut self, now: Instant, len: usize) -> Vec<(Instant, usize)> {
        let one_way = self.link.rtt / 2;
        let mut at = self.not_before.map_or(now, |earliest| earliest.max(now));
        if !self.link.slow_start {
            return vec![(at + one_way, len)];
        }
        let epoch = IDLE_EPOCH.load(Ordering::Relaxed);
        if epoch != self.epoch {
            self.epoch = epoch;
            self.window = INITIAL_WINDOW;
            self.round_start = None;
            self.used = 0;
        }
        let mut pieces = Vec::new();
        let mut remaining = len;
        while remaining > 0 {
            match self.round_start {
                Some(start) if at < start + self.link.rtt => {}
                Some(_) => {
                    // A round that used its whole window doubles the next.
                    if self.used >= self.window {
                        self.window = (self.window * 2).min(MAX_WINDOW);
                    }
                    self.round_start = Some(at);
                    self.used = 0;
                }
                None => {
                    self.round_start = Some(at);
                    self.used = 0;
                }
            }
            let room = self.window - self.used;
            if room == 0 {
                // Wait for the acknowledgements of this round.
                at = self.round_start.map_or(at, |start| start + self.link.rtt);
                continue;
            }
            let piece = room.min(remaining);
            pieces.push((at + one_way, piece));
            self.used += piece;
            remaining -= piece;
        }
        pieces
    }
}

/// Wait until `at`, to within a fraction of a millisecond. A timer on a busy
/// machine fires late, by more the longer it was set for, and a link that is
/// late by a tenth of its delay would make every path look slower than it
/// is. So the wait is taken in short steps, and the last stretch by yielding.
async fn wait_until(at: Instant) {
    const STEP: Duration = Duration::from_millis(4);
    const SPIN: Duration = Duration::from_micros(1500);
    loop {
        let left = at.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        if left <= SPIN {
            tokio::task::yield_now().await;
        } else {
            tokio::time::sleep((left - SPIN).min(STEP)).await;
        }
    }
}

async fn pipe(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    mut shaper: Shaper,
) {
    // Bounded: a reader that outruns the delayed writer waits.
    let (queue, mut arrivals) = mpsc::channel::<(Instant, Option<Bytes>)>(1024);
    let writer = tokio::spawn(async move {
        while let Some((at, chunk)) = arrivals.recv().await {
            wait_until(at).await;
            match chunk {
                Some(chunk) => {
                    if to.write_all(&chunk).await.is_err() {
                        return;
                    }
                }
                None => {
                    let _ = to.shutdown().await;
                    return;
                }
            }
        }
    });
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = match from.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        let mut chunk = Bytes::copy_from_slice(&buffer[..read]);
        for (at, len) in shaper.schedule(Instant::now(), read) {
            if queue.send((at, Some(chunk.split_to(len)))).await.is_err() {
                return;
            }
        }
    }
    let close_at = shaper.schedule(Instant::now(), 0);
    let at = close_at
        .first()
        .map_or_else(|| Instant::now() + shaper.link.rtt / 2, |(at, _)| *at);
    let _ = queue.send((at, None)).await;
    let _ = writer.await;
}

/// A listener that forwards every connection to `target` over `link`.
async fn spawn_link(target: SocketAddr, link: Link) -> Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let accepted = Instant::now();
                let Ok(upstream) = TcpStream::connect(target).await else {
                    return;
                };
                let _ = client.set_nodelay(true);
                let _ = upstream.set_nodelay(true);
                let (client_read, client_write) = client.into_split();
                let (upstream_read, upstream_write) = upstream.into_split();
                // SYN and SYN-ACK: the client's first bytes leave one round
                // trip after it started connecting.
                let outbound = Shaper::new(link, Some(accepted + link.rtt));
                let inbound = Shaper::new(link, None);
                tokio::join!(
                    pipe(client_read, upstream_write, outbound),
                    pipe(upstream_read, client_write, inbound),
                );
            });
        }
    });
    Ok(address)
}

// ---------------------------------------------------------------------------
// TLS material
// ---------------------------------------------------------------------------

struct Pki {
    ca_pem: String,
    leaf_cert_pem: String,
    leaf_key_pem: String,
}

fn pki() -> Result<Pki> {
    let ca = temps_core::node_pki::generate_cluster_ca().map_err(|error| error.to_string())?;
    let leaf = temps_core::node_pki::generate_node_keypair_csr(HOST, &[HOST.to_string()])
        .map_err(|error| error.to_string())?;
    let signed = temps_core::node_pki::sign_node_csr(
        &ca.cert_pem,
        &ca.key_pem,
        &leaf.csr_pem,
        &[HOST.to_string()],
    )
    .map_err(|error| error.to_string())?;
    Ok(Pki {
        ca_pem: ca.cert_pem,
        leaf_cert_pem: signed.cert_pem,
        leaf_key_pem: leaf.key_pem,
    })
}

/// `record` is the largest TLS record the server writes; `None` is the
/// 16 KB most servers use.
fn server_tls(pki: &Pki, record: Option<usize>) -> Result<Arc<rustls::ServerConfig>> {
    let certificates = rustls_pemfile::certs(&mut pki.leaf_cert_pem.as_bytes())
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let key = rustls_pemfile::private_key(&mut pki.leaf_key_pem.as_bytes())?
        .ok_or("the generated leaf has no private key")?;
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certificates, key)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    config.max_fragment_size = record;
    Ok(Arc::new(config))
}

fn client_tls(pki: &Pki) -> Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in rustls_pemfile::certs(&mut pki.ca_pem.as_bytes()) {
        roots.add(certificate?)?;
    }
    let mut config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Serve `router` over TLS, HTTP/2 or HTTP/1.1, keeping connections alive.
async fn serve_tls(router: axum::Router, tls: Arc<rustls::ServerConfig>) -> Result<SocketAddr> {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tower::Service;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let _ = stream.set_nodelay(true);
            let acceptor = acceptor.clone();
            let router = router.clone();
            tokio::spawn(async move {
                let Ok(stream) = acceptor.accept(stream).await else {
                    return;
                };
                let service = hyper::service::service_fn(
                    move |request: hyper::Request<hyper::body::Incoming>| {
                        let mut router = router.clone();
                        async move { router.call(request).await }
                    },
                );
                let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Ok(address)
}

// ---------------------------------------------------------------------------
// The app (origin)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct App {
    asset: Bytes,
    think: Duration,
}

fn app_router(app: App) -> axum::Router {
    axum::Router::new()
        .route(
            "/assets/{name}",
            get(
                |State(app): State<App>, Path(name): Path<String>| async move {
                    (
                        [
                            (
                                header::CACHE_CONTROL,
                                HeaderValue::from_static("public, max-age=31536000, immutable"),
                            ),
                            (
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("text/javascript"),
                            ),
                            (
                                header::ETAG,
                                HeaderValue::from_str(&format!("\"{name}\""))
                                    .unwrap_or(HeaderValue::from_static("\"asset\"")),
                            ),
                        ],
                        app.asset.clone(),
                    )
                },
            ),
        )
        .route(
            "/api/data",
            get(|State(app): State<App>| async move {
                wait_until(Instant::now() + app.think).await;
                (
                    [
                        (
                            header::CACHE_CONTROL,
                            HeaderValue::from_static("private, no-store"),
                        ),
                        (
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        ),
                    ],
                    format!(
                        "{{\"items\":[{}]}}",
                        "0,".repeat(1000).trim_end_matches(',')
                    ),
                )
            }),
        )
        .with_state(app)
}

// ---------------------------------------------------------------------------
// The CDN-like proxy
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Cdn {
    cache: Arc<parking_lot::Mutex<HashMap<String, (HeaderMap, Bytes)>>>,
    origin: reqwest::Client,
    origin_base: String,
}

fn shared_cacheable(headers: &HeaderMap) -> bool {
    headers
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("public") && value.contains("max-age"))
}

async fn cdn_handle(State(cdn): State<Cdn>, request: axum::extract::Request) -> Response {
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", |target| target.as_str())
        .to_string();
    if let Some((headers, body)) = cdn.cache.lock().get(&path).cloned() {
        let mut response = Response::new(Body::from(body));
        *response.headers_mut() = headers;
        response
            .headers_mut()
            .insert("x-cache", HeaderValue::from_static("HIT"));
        return response;
    }
    let upstream = match cdn
        .origin
        .get(format!("{}{path}", cdn.origin_base))
        .send()
        .await
    {
        Ok(upstream) => upstream,
        Err(error) => {
            return (StatusCode::BAD_GATEWAY, error.to_string()).into_response();
        }
    };
    let status = upstream.status();
    let mut headers = HeaderMap::new();
    for (name, value) in upstream.headers() {
        if name != header::CONNECTION && name != header::TRANSFER_ENCODING {
            headers.append(name.clone(), value.clone());
        }
    }
    headers.insert("x-cache", HeaderValue::from_static("MISS"));
    // The server stops reading a body once it has sent the declared
    // length, so the copy is kept when that many bytes have gone through.
    let length = upstream.content_length();
    let store =
        (status == StatusCode::OK && shared_cacheable(&headers) && length.is_some()).then(|| {
            let mut stored = headers.clone();
            stored.remove("x-cache");
            (cdn.cache.clone(), path, stored, Vec::new())
        });
    // Streamed to the client as it arrives, kept when it is complete.
    let body = futures::stream::unfold(
        (upstream.bytes_stream(), store),
        move |(mut chunks, mut store)| async move {
            match chunks.next().await {
                Some(Ok(chunk)) => {
                    if let Some((_, _, _, collected)) = store.as_mut() {
                        collected.extend_from_slice(&chunk);
                    }
                    let complete = store
                        .as_ref()
                        .is_some_and(|(_, _, _, collected)| Some(collected.len() as u64) == length);
                    if complete {
                        if let Some((cache, path, headers, collected)) = store.take() {
                            cache.lock().insert(path, (headers, Bytes::from(collected)));
                        }
                    }
                    Some((Ok(chunk), (chunks, store)))
                }
                Some(Err(error)) => Some((Err(error), (chunks, None))),
                None => None,
            }
        },
    );
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// A CDN point of presence in front of `origin_link` (the far link to the
/// origin's TLS listener). `warm_origin` reuses origin connections.
async fn spawn_cdn(pki: &Pki, origin_link: SocketAddr, warm_origin: bool) -> Result<SocketAddr> {
    // TLS 1.3 to the origin, as a CDN negotiates: one round trip, not two.
    let mut origin = reqwest::Client::builder()
        .use_rustls_tls()
        .http1_only()
        .add_root_certificate(reqwest::Certificate::from_pem(pki.ca_pem.as_bytes())?)
        .resolve(HOST, origin_link)
        .redirect(reqwest::redirect::Policy::none());
    if !warm_origin {
        origin = origin.pool_max_idle_per_host(0);
    }
    let cdn = Cdn {
        cache: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        origin: origin.build()?,
        origin_base: format!("https://{HOST}:{}", origin_link.port()),
    };
    serve_tls(
        axum::Router::new().fallback(cdn_handle).with_state(cdn),
        // A CDN sizes its first TLS records to fit a new connection's first
        // round trip, so the stand-in does too.
        server_tls(pki, Some(CDN_TLS_RECORD_BYTES))?,
    )
    .await
}

// ---------------------------------------------------------------------------
// The Temps edge
// ---------------------------------------------------------------------------

struct Edge {
    https: SocketAddr,
    _shutdown: Arc<Notify>,
    _snapshot_dir: tempfile::TempDir,
}

/// The real public ingress of this crate, cache on, routing `HOST` to
/// `backend` (the far link to the app), with a control plane that serves
/// the pre-warm manifest listing `prewarm`.
async fn spawn_edge(
    pki: &Pki,
    backend: SocketAddr,
    prewarm: Vec<String>,
    asset_bytes: usize,
) -> Result<Edge> {
    use base64::Engine;
    let secret =
        temps_core::ecies::generate_x25519_static_secret().map_err(|error| error.to_string())?;
    let public = x25519_dalek::PublicKey::from(&secret);
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let encryption = temps_core::ecies::EncryptionSession::new(&encode(public.as_bytes()))
        .map_err(|error| error.to_string())?;
    let encrypted = encryption
        .encrypt(format!("{}\n{}", pki.leaf_cert_pem, pki.leaf_key_pem).as_bytes())
        .map_err(|error| error.to_string())?;

    let manifest = PrewarmManifest {
        deployment_id: DEPLOYMENT_ID,
        assets: prewarm
            .into_iter()
            .map(|path| PrewarmAsset {
                path,
                size_bytes: asset_bytes as i64,
            })
            .collect(),
        truncated: false,
    };
    let control_plane = TcpListener::bind("127.0.0.1:0").await?;
    let control_plane_address = control_plane.local_addr()?;
    let control_plane_router = axum::Router::new().route(
        "/api/internal/nodes/{node_id}/ingress/prewarm/{deployment_id}",
        get(move || {
            let manifest = manifest.clone();
            async move { axum::Json(manifest) }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(control_plane, control_plane_router).await;
    });

    let snapshot_dir = tempfile::TempDir::new()?;
    let store = Arc::new(RouteStore::new(snapshot_dir.path().join("routes.json")));
    store.apply_public_snapshot(PublicIngressSnapshot {
        enabled: true,
        edge_cache: true,
        lease_secs: Some(24 * 60 * 60),
        routes: vec![RouteEntry {
            host: HOST.to_string(),
            backends: vec![RouteBackend {
                address: backend.to_string(),
                container_id: None,
                container_name: None,
            }],
            deployment_id: Some(DEPLOYMENT_ID),
            project_id: Some(1),
            environment_id: Some(1),
            gate: None,
            shield: None,
            allowed_callers: Vec::new(),
            allowed_sandboxes: Vec::new(),
        }],
        certificates: Some(PublicIngressCertificates {
            ephemeral_public_key: encryption.ephemeral_public_key().to_string(),
            bundles: vec![PublicIngressCertBundle {
                domain: HOST.to_string(),
                ciphertext: encrypted.ciphertext,
                nonce: encrypted.nonce,
                fingerprint: temps_core::ecies::cert_fingerprint(&pki.leaf_cert_pem),
            }],
        }),
        ..PublicIngressSnapshot::default()
    });
    let shutdown = Arc::new(Notify::new());
    let handle = public_ingress::spawn(
        PublicIngressConfig {
            http_address: "127.0.0.1:0".parse()?,
            https_address: "127.0.0.1:0".parse()?,
            private_key_b64: encode(&secret.to_bytes()),
            control_plane_url: format!("http://{control_plane_address}"),
            control_plane_ca: None,
            node_id: NODE_ID,
            node_token: NODE_TOKEN.to_string(),
            private: false,
            tailnet: None,
        },
        store,
        Arc::clone(&shutdown),
    )
    .await?;
    Ok(Edge {
        https: handle.https_address(),
        _shutdown: shutdown,
        _snapshot_dir: snapshot_dir,
    })
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

/// One way for the client to reach the app.
#[derive(Clone)]
struct Target {
    name: &'static str,
    /// The near link the client dials.
    address: SocketAddr,
    /// The response header that says what the cache did, if it has one.
    cache_header: Option<&'static str>,
}

#[derive(Clone, Copy)]
struct Sample {
    ttfb: Duration,
    total: Duration,
}

struct Client {
    pki_ca: reqwest::Certificate,
    tls: Arc<rustls::ClientConfig>,
}

impl Client {
    fn http(&self, target: &Target) -> Result<reqwest::Client> {
        // What a browser accepts, so the edge looks up the copy it
        // pre-warmed for browsers. HTTP/1.1 towards every target, so the
        // comparison is of the paths and not of the protocol.
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::ACCEPT_ENCODING,
            header::HeaderValue::from_static("gzip, br"),
        );
        Ok(reqwest::Client::builder()
            .use_rustls_tls()
            .http1_only()
            .default_headers(headers)
            .add_root_certificate(self.pki_ca.clone())
            .resolve(HOST, target.address)
            .redirect(reqwest::redirect::Policy::none())
            .build()?)
    }

    /// TCP and TLS handshake on a new connection.
    async fn handshake(&self, target: &Target) -> Result<Sample> {
        let started = Instant::now();
        let tcp = TcpStream::connect(target.address).await?;
        tcp.set_nodelay(true)?;
        let name = rustls::pki_types::ServerName::try_from(HOST)?;
        let stream = tokio_rustls::TlsConnector::from(Arc::clone(&self.tls))
            .connect(name, tcp)
            .await?;
        let elapsed = started.elapsed();
        drop(stream);
        Ok(Sample {
            ttfb: elapsed,
            total: elapsed,
        })
    }
}

/// `GET path` on `http`; `expect` is the cache state the response must
/// report, so a measurement is never taken of the wrong thing.
async fn fetch(
    http: &reqwest::Client,
    target: &Target,
    path: &str,
    expect: Option<&str>,
) -> Result<Sample> {
    let url = format!("https://{HOST}:{}{path}", target.address.port());
    let started = Instant::now();
    let response = http.get(&url).send().await?;
    let ttfb = started.elapsed();
    if response.status() != StatusCode::OK {
        return Err(format!("{} answered {} for {path}", target.name, response.status()).into());
    }
    if let (Some(name), Some(expect)) = (target.cache_header, expect) {
        let got = response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("none")
            .to_string();
        if got != expect {
            return Err(format!(
                "{} answered {path} with {name}: {got}, expected {expect}",
                target.name
            )
            .into());
        }
    }
    let body = response.bytes().await?;
    let total = started.elapsed();
    if body.is_empty() {
        return Err(format!("{} answered {path} with an empty body", target.name).into());
    }
    Ok(Sample { ttfb, total })
}

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Summary {
    ttfb_p50: f64,
    ttfb_p95: f64,
    total_p50: f64,
    total_p95: f64,
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (fraction * (sorted.len() - 1) as f64).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

fn summarise(samples: &[Sample]) -> Summary {
    let millis = |pick: fn(&Sample) -> Duration| {
        let mut values: Vec<f64> = samples
            .iter()
            .map(|sample| pick(sample).as_secs_f64() * 1000.0)
            .collect();
        values.sort_by(f64::total_cmp);
        values
    };
    let ttfb = millis(|sample| sample.ttfb);
    let total = millis(|sample| sample.total);
    Summary {
        ttfb_p50: percentile(&ttfb, 0.5),
        ttfb_p95: percentile(&ttfb, 0.95),
        total_p50: percentile(&total, 0.5),
        total_p95: percentile(&total, 0.95),
    }
}

/// What is measured, in the order it is reported.
const SCENARIOS: [(&str, &str); 5] = [
    ("handshake", "TLS handshake, new connection"),
    ("static-first", "Static asset, first visit after a deploy"),
    ("static-repeat", "Static asset, already at the edge or CDN"),
    ("dynamic-new", "Dynamic request, new connection"),
    ("dynamic-warm", "Dynamic request, connection already open"),
];

/// The paths compared, in column order.
const COLUMNS: [(&str, &str); 5] = [
    ("edge", "Temps edge (pre-warmed)"),
    ("edge-cold", "Temps edge (no pre-warm)"),
    ("cdn-cold", "CDN, new origin connection"),
    ("cdn-warm", "CDN, origin connection reused"),
    ("direct", "Direct to origin"),
];

type Results = HashMap<(&'static str, &'static str), Summary>;

/// One sample, with where it fell in the run.
struct Raw {
    scenario: &'static str,
    round: usize,
    /// Its turn within the round, from zero.
    position: usize,
    column: &'static str,
    sample: Sample,
}

/// The order the targets are sampled in for `round`: each round starts one
/// target further along, so every target is first, second and last equally
/// often.
fn round_order(round: usize, targets: usize) -> impl Iterator<Item = usize> {
    (0..targets).map(move |position| (round + position) % targets)
}

/// Write every sample to `<directory>/edge-bench-<profile>.tsv`, in the
/// order it was taken.
fn write_raw(
    directory: &std::path::Path,
    profile: &str,
    raw: &[Raw],
) -> Result<std::path::PathBuf> {
    use std::fmt::Write as _;

    let mut lines = String::from("scenario\tround\tposition\ttarget\tttfb_ms\ttotal_ms\n");
    for taken in raw {
        writeln!(
            lines,
            "{}\t{}\t{}\t{}\t{:.2}\t{:.2}",
            taken.scenario,
            taken.round,
            taken.position,
            taken.column,
            taken.sample.ttfb.as_secs_f64() * 1000.0,
            taken.sample.total.as_secs_f64() * 1000.0,
        )?;
    }
    std::fs::create_dir_all(directory)?;
    let path = directory.join(format!("edge-bench-{profile}.tsv"));
    std::fs::write(&path, lines)?;
    Ok(path)
}

fn idle(options: &Options) {
    if options.idle_reset {
        IDLE_EPOCH.fetch_add(1, Ordering::Relaxed);
    }
}

async fn wait_for_prewarm(expected: u64) -> Result<Duration> {
    let started = Instant::now();
    loop {
        let stats = public_ingress::edge_cache_stats();
        if stats.is_some_and(|stats| stats.prewarmed >= expected) {
            return Ok(started.elapsed());
        }
        if started.elapsed() > Duration::from_secs(120) {
            return Err(format!(
                "the edge pre-warmed {} of {expected} assets in two minutes",
                stats.map_or(0, |stats| stats.prewarmed)
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let options = Options::parse()?;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let pki = pki()?;
    let link = |rtt: u64| Link {
        rtt: Duration::from_millis(rtt),
        slow_start: options.slow_start,
    };
    let iterations = options.iterations;
    let asset_bytes = options.asset_kb * 1024;

    // The app, plain for the edge (which reaches it over the mesh) and
    // behind TLS for the CDN and for direct visitors.
    let app = App {
        asset: Bytes::from(vec![b'a'; asset_bytes]),
        think: Duration::from_millis(options.think_ms),
    };
    let plain = TcpListener::bind("127.0.0.1:0").await?;
    let app_plain = plain.local_addr()?;
    let plain_router = app_router(app.clone());
    tokio::spawn(async move {
        let _ = axum::serve(plain, plain_router).await;
    });
    let app_tls = serve_tls(app_router(app), server_tls(&pki, None)?).await?;

    // Assets of the deployment: the manifest lists the ones the pre-warmed
    // edge is asked for; the rest are requested cold.
    let warmed: Vec<String> = (0..iterations)
        .map(|index| format!("/assets/warmed-{index}.js"))
        .collect();
    let edge = spawn_edge(
        &pki,
        spawn_link(app_plain, link(options.origin_rtt)).await?,
        warmed.clone(),
        asset_bytes,
    )
    .await?;
    let cdn_cold = spawn_cdn(
        &pki,
        spawn_link(app_tls, link(options.origin_rtt)).await?,
        false,
    )
    .await?;
    let cdn_warm = spawn_cdn(
        &pki,
        spawn_link(app_tls, link(options.origin_rtt)).await?,
        true,
    )
    .await?;

    let edge_target = Target {
        name: "edge",
        address: spawn_link(edge.https, link(options.edge_rtt)).await?,
        cache_header: Some("x-temps-cache"),
    };
    let targets: Vec<(&'static str, Target)> = vec![
        ("edge", edge_target.clone()),
        ("edge-cold", edge_target),
        (
            "cdn-cold",
            Target {
                name: "cdn-cold",
                address: spawn_link(cdn_cold, link(options.cdn_rtt)).await?,
                cache_header: Some("x-cache"),
            },
        ),
        (
            "cdn-warm",
            Target {
                name: "cdn-warm",
                address: spawn_link(cdn_warm, link(options.cdn_rtt)).await?,
                cache_header: Some("x-cache"),
            },
        ),
        (
            "direct",
            Target {
                name: "direct",
                address: spawn_link(app_tls, link(options.direct_rtt)).await?,
                cache_header: None,
            },
        ),
    ];
    let client = Client {
        pki_ca: reqwest::Certificate::from_pem(pki.ca_pem.as_bytes())?,
        tls: client_tls(&pki)?,
    };

    eprintln!("waiting for the edge to pre-warm {iterations} assets...");
    let prewarm_took = wait_for_prewarm(iterations as u64).await?;
    eprintln!("pre-warmed in {:.1} s", prewarm_took.as_secs_f64());

    // Requests that keep the upstream side as it would be for a site with
    // visitors: the edge and the reusing CDN have an open origin
    // connection; the other CDN never keeps one.
    let mut keep_alive = Vec::with_capacity(targets.len());
    for (_, target) in &targets {
        let http = client.http(target)?;
        fetch(&http, target, "/api/data", None).await?;
        keep_alive.push(http);
    }

    // One scenario at a time, so every first visit comes before any
    // repeat. Within a scenario the targets are sampled in turn, and the
    // one that goes first changes every round: whatever else the machine
    // is doing during the run falls on all of them alike, instead of on
    // whichever target was being measured at the time.
    let mut raw: Vec<Raw> = Vec::new();
    for (scenario, _) in SCENARIOS {
        eprintln!("measuring {scenario}...");
        // The edge without pre-warming differs from the edge only on a
        // first visit.
        let measured: Vec<usize> = (0..targets.len())
            .filter(|index| targets[*index].0 != "edge-cold" || scenario == "static-first")
            .collect();
        if scenario == "dynamic-warm" {
            // The connections kept for this scenario were last used before
            // every other one ran, and a listener closes a connection that
            // has been idle for long enough: one unmeasured request each,
            // so the first sample is on an open connection like the rest.
            for index in &measured {
                fetch(&keep_alive[*index], &targets[*index].1, "/api/data", None).await?;
            }
        }
        for (round, warmed_path) in warmed.iter().enumerate().take(iterations) {
            for (position, turn) in round_order(round, measured.len()).enumerate() {
                let index = measured[turn];
                let (column, target) = &targets[index];
                idle(&options);
                let asset = |state: &'static str| match *column {
                    "edge" => (warmed_path.clone(), "HIT"),
                    "edge-cold" => (format!("/assets/cold-{round}.js"), state),
                    _ => (format!("/assets/first-{round}.js"), state),
                };
                let sample = match scenario {
                    "handshake" => client.handshake(target).await?,
                    "static-first" => {
                        let (path, expect) = asset("MISS");
                        fetch(&client.http(target)?, target, &path, Some(expect)).await?
                    }
                    "static-repeat" => {
                        let (path, expect) = asset("HIT");
                        fetch(&client.http(target)?, target, &path, Some(expect)).await?
                    }
                    "dynamic-new" => {
                        fetch(&client.http(target)?, target, "/api/data", None).await?
                    }
                    _ => fetch(&keep_alive[index], target, "/api/data", None).await?,
                };
                raw.push(Raw {
                    scenario,
                    round,
                    position,
                    column,
                    sample,
                });
            }
        }
    }

    let mut results: Results = HashMap::new();
    for (scenario, _) in SCENARIOS {
        for (column, _) in COLUMNS {
            let samples: Vec<Sample> = raw
                .iter()
                .filter(|taken| taken.scenario == scenario && taken.column == column)
                .map(|taken| taken.sample)
                .collect();
            if !samples.is_empty() {
                results.insert((scenario, column), summarise(&samples));
            }
        }
    }
    if let Some(directory) = &options.raw {
        let path = write_raw(directory, &options.profile, &raw)?;
        eprintln!("every sample, in the order taken: {}", path.display());
    }

    report(&options, prewarm_took, &results);
    Ok(())
}

fn cell(results: &Results, scenario: &'static str, column: &'static str) -> String {
    match results.get(&(scenario, column)) {
        Some(summary) if scenario == "handshake" => {
            format!("{:.0} / {:.0}", summary.ttfb_p50, summary.ttfb_p95)
        }
        Some(summary) => format!(
            "{:.0} / {:.0} · {:.0} / {:.0}",
            summary.ttfb_p50, summary.ttfb_p95, summary.total_p50, summary.total_p95
        ),
        None => "n/a".to_string(),
    }
}

fn report(options: &Options, prewarm_took: Duration, results: &Results) {
    println!("## Profile `{}`", options.profile);
    println!();
    println!(
        "Round trips: client↔edge {} ms, client↔CDN {} ms, edge or CDN↔origin {} ms, \
         client↔origin {} ms. Asset {} KiB, app think time {} ms, {} iterations, slow start {}, \
         idle reset {}. The edge pre-warmed {} assets in {:.1} s.",
        options.edge_rtt,
        options.cdn_rtt,
        options.origin_rtt,
        options.direct_rtt,
        options.asset_kb,
        options.think_ms,
        options.iterations,
        if options.slow_start { "on" } else { "off" },
        if options.idle_reset { "on" } else { "off" },
        options.iterations,
        prewarm_took.as_secs_f64(),
    );
    println!();
    println!(
        "Milliseconds, `TTFB p50 / p95 · total p50 / p95` (handshake: `p50 / p95`). The targets \
         were sampled in turn, a different one first each round."
    );
    println!();
    print!("| Request |");
    for (_, title) in COLUMNS {
        print!(" {title} |");
    }
    println!();
    print!("|---|");
    for _ in COLUMNS {
        print!("---|");
    }
    println!();
    for (scenario, title) in SCENARIOS {
        print!("| {title} |");
        for (column, _) in COLUMNS {
            print!(" {} |", cell(results, scenario, column));
        }
        println!();
    }
    println!();

    // The kill criterion of ADR-119, applied to this simulation.
    let get = |scenario: &'static str, column: &'static str| {
        results
            .get(&(scenario, column))
            .copied()
            .unwrap_or_default()
    };
    let lower_by = |edge: f64, other: f64| {
        if other > 0.0 {
            (1.0 - edge / other) * 100.0
        } else {
            0.0
        }
    };
    let verdict = |pass: bool| if pass { "PASS" } else { "FAIL" };
    println!("Kill criterion (ADR-119), on this simulation:");
    println!();
    for (name, cdn) in [
        ("a CDN with a cold origin connection", "cdn-cold"),
        ("a CDN that reuses its origin connection", "cdn-warm"),
    ] {
        let first_p50 = lower_by(
            get("static-first", "edge").ttfb_p50,
            get("static-first", cdn).ttfb_p50,
        );
        let first_p95 = lower_by(
            get("static-first", "edge").ttfb_p95,
            get("static-first", cdn).ttfb_p95,
        );
        let dynamic_p50 = lower_by(
            get("dynamic-new", "edge").ttfb_p50,
            get("dynamic-new", cdn).ttfb_p50,
        );
        let dynamic_p95 = lower_by(
            get("dynamic-new", "edge").ttfb_p95,
            get("dynamic-new", cdn).ttfb_p95,
        );
        let repeat = get("static-repeat", "edge").ttfb_p50 - get("static-repeat", cdn).ttfb_p50;
        let repeat_p95 = get("static-repeat", "edge").ttfb_p95 - get("static-repeat", cdn).ttfb_p95;
        let handshake = get("handshake", "edge").ttfb_p50 - get("handshake", cdn).ttfb_p50;
        let handshake_p95 = get("handshake", "edge").ttfb_p95 - get("handshake", cdn).ttfb_p95;
        println!("Against {name}:");
        println!();
        println!(
            "1. First visit after a deploy, TTFB at least 30 % lower: {first_p50:.0} % (p50), \
             {first_p95:.0} % (p95): **{}**",
            verdict(first_p50 >= 30.0 && first_p95 >= 30.0)
        );
        println!(
            "2. Dynamic request, TTFB at least 15 % lower: {dynamic_p50:.0} % (p50), \
             {dynamic_p95:.0} % (p95): **{}**",
            verdict(dynamic_p50 >= 15.0 && dynamic_p95 >= 15.0)
        );
        println!(
            "3. Repeat static asset and handshake no more than 20 ms slower: repeat \
             {repeat:+.0} ms (p50), {repeat_p95:+.0} ms (p95); handshake {handshake:+.0} ms \
             (p50), {handshake_p95:+.0} ms (p95): **{}**",
            verdict(
                repeat <= 20.0 && repeat_p95 <= 20.0 && handshake <= 20.0 && handshake_p95 <= 20.0
            )
        );
        println!();
    }
}
