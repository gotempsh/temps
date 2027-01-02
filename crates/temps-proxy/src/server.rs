// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::config::*;
use crate::proxy::LoadBalancer;
use crate::service::cert_host_cache::CertHostCache;
use crate::service::connection_filter_service::TcpConnectionFilter;
use crate::service::lb_service::LbService;
use crate::services::*;
use crate::tls_cert_loader::CertificateLoader;
use crate::traits::*;
use anyhow::Result;
use arc_swap::ArcSwapOption;
use axum::http::HeaderName;
use pingora::server::RunArgs;
use pingora_core::apps::HttpServerOptions;
use pingora_core::listeners::tls::TlsSettings;
use pingora_core::listeners::{L4BufferSettings, ListenerConfig, TlsAccept};
use pingora_core::protocols::tls::TlsRef;
use pingora_core::server::configuration::Opt;
use pingora_core::OrErr;
use pingora_openssl::ssl::{NameType, SslContextBuilder};
use pingora_proxy::ProxyServiceBuilder;
use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use temps_config::ServerConfig;
use temps_core::plugin::{ServiceRegistrationContext, TempsPlugin};
use temps_database::DbConnection;
use temps_routes::CachedPeerTable;
use tracing::{debug, info, warn};

use async_trait::async_trait;
use std::future::Future;
use std::pin::Pin;

/// The settings cache has a five-second TTL in proxy processes. Polling every
/// two seconds bounds the delay after an admin save without querying on traffic.
const FORWARDED_IP_TRUST_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// Bytes a downstream connection buffers before writing to the socket.
///
/// Pingora's default is 1,460 (one MSS). The response header goes into that
/// buffer, and a body longer than what is left flushes the header on its
/// own, so every response over about 1.2 KB cost two sends to the client.
/// At 4 KiB the header and a small body leave in one send. A larger body
/// bypasses the buffer exactly as before, and a body written in small
/// pieces is flushed by Pingora at the end of the response, as before.
/// Cost: 2.6 KB more per open connection than Pingora's default.
const DOWNSTREAM_WRITE_BUFFER: usize = 4 * 1024;

/// Bytes a client connection buffers in front of its reads: none.
///
/// Pingora's default gives every connection a 64 KiB read buffer, allocated
/// at accept and held for the connection's life, idle or not: 64 GB for a
/// million keep-alive connections.
///
/// Over plain HTTP it buys little. Pingora reads request headers and bodies
/// into its own buffers, and a read larger than the buffer bypasses it
/// anyway, so without one a read goes straight into Pingora's buffer, one
/// copy fewer.
///
/// Over TLS a buffer saves a `recv`: OpenSSL asks for a record's 5-byte
/// header and then for its body. But OpenSSL has a record-sized buffer of its
/// own, which it frees while the connection has nothing to read, and
/// [`read_records_in_one_recv`] makes it fill that from the socket in one go.
/// That is the saving without a second buffer held on every open connection.
const DOWNSTREAM_READ_BUFFER: usize = 0;

/// Buffering for a client-facing listener.
fn downstream_l4_buffer() -> L4BufferSettings {
    L4BufferSettings::new(DOWNSTREAM_READ_BUFFER, DOWNSTREAM_WRITE_BUFFER)
}

/// Make OpenSSL read whatever the socket has ready, up to its record buffer,
/// instead of exactly the bytes it needs next: one `recv` for a record's
/// header and body, and often for several records, where it otherwise makes
/// two for each. TLS listeners depend on it: they have no read buffer of their
/// own ([`DOWNSTREAM_READ_BUFFER`]).
fn read_records_in_one_recv(context: &mut SslContextBuilder) {
    context.set_read_ahead(true);
}

/// A plain TCP client-facing listener.
fn downstream_tcp_listener(address: &str) -> ListenerConfig {
    ListenerConfig::tcp(address).l4_buffer(downstream_l4_buffer())
}

/// Apply setup's TLS ownership before accepting requests. External proxies
/// reach the origin over HTTP even when the public origin is HTTPS. Reuse the
/// global redirect gate so project overrides and cached certificates cannot
/// send those requests back to the external proxy in a redirect loop.
async fn load_https_redirect_policy(
    config_service: &temps_config::ConfigService,
    explicitly_disabled: bool,
) -> Result<bool> {
    Ok(explicitly_disabled || load_external_tls(config_service).await?)
}

/// Whether TLS ends in front of this proxy. Kept apart from the redirect gate
/// because an explicit `console_force_https` outranks the operator's
/// `--disable-https-redirect` switch, but never this.
async fn load_external_tls(config_service: &temps_config::ConfigService) -> Result<bool> {
    config_service
        .external_tls_enabled()
        .await
        .map_err(|error| {
            anyhow::anyhow!("Cannot start proxy: failed to load external TLS policy: {error}")
        })
}

/// `None` means the settings read failed. Keep the last known value until a
/// successful read, so a transient database outage cannot change IP policy.
/// Returns the new value only when it changed.
fn apply_forwarded_ip_trust_refresh(
    snapshot: &AtomicBool,
    settings_enabled: Option<bool>,
) -> Option<bool> {
    let enabled = settings_enabled?;
    (snapshot.swap(enabled, Ordering::Relaxed) != enabled).then_some(enabled)
}

/// The initial IP policy must be known before Pingora accepts a request. A
/// background refresh alone leaves a window where a persisted admin opt-in is
/// ignored and loopback is used as the client IP for IP-based controls.
async fn load_initial_forwarded_ip_trust(
    config_service: &temps_config::ConfigService,
) -> Result<(bool, Option<Arc<HeaderName>>, bool)> {
    let settings = config_service.get_settings().await.map_err(|error| {
        anyhow::anyhow!("Cannot start proxy: failed to load forwarded-IP trust setting: {error}")
    })?;
    Ok((
        settings.trust_loopback_forwarded_ip(),
        loopback_ja4_header(&settings),
        settings.expose_platform_identity(),
    ))
}

/// What the proxy trusts a loopback peer for, refreshed together from the
/// platform settings.
#[derive(Debug)]
struct LoopbackTrust {
    forwarded_ip: Arc<AtomicBool>,
    expose_platform_identity: Arc<AtomicBool>,
    /// The header such a peer sends the visitor's JA4 in (ADR 066, D4).
    ja4_header: Arc<ArcSwapOption<HeaderName>>,
}

/// The settings handler only stores names its rule accepts, but the row
/// can be written by other means; a name the rule refuses is ignored rather
/// than trusted, so the proxy never strips a header such as `Authorization`
/// from every request.
fn loopback_ja4_header(settings: &temps_config::AppSettings) -> Option<Arc<HeaderName>> {
    let stored = settings.loopback_ja4_header.as_deref()?;
    let name = match temps_config::normalize_loopback_ja4_header(Some(stored)) {
        Ok(name) => name?,
        Err(error) => {
            tracing::warn!(%error, "Ignoring the stored loopback JA4 header");
            return None;
        }
    };
    HeaderName::from_bytes(name.as_bytes()).ok().map(Arc::new)
}

/// Returns whether the header changed.
fn apply_loopback_ja4_header_refresh(
    snapshot: &ArcSwapOption<HeaderName>,
    header: Option<Arc<HeaderName>>,
) -> bool {
    let changed = snapshot.load().as_deref() != header.as_deref();
    if changed {
        snapshot.store(header);
    }
    changed
}

fn start_forwarded_ip_trust_refresh(
    config_service: Arc<temps_config::ConfigService>,
) -> Result<LoopbackTrust> {
    let runtime = security_refresh_runtime()?;
    // `block_on` on `security_refresh_runtime` from within `create_proxy_service`'s
    // own caller runtime is a second nested `block_on` alongside the one
    // `AdminGateService::new` already does at that call site. Both are safe today
    // (the outer runtime is only driving synchronous setup at this point), but this
    // adds to the same "runtime nesting" issue `integration_test.rs` is `#[ignore]`d
    // for — worth knowing before attempting to un-ignore those tests.
    let (initial, initial_ja4_header, initial_identity) =
        runtime.block_on(load_initial_forwarded_ip_trust(&config_service))?;
    info!(
        enabled = initial,
        ja4_header = initial_ja4_header.as_deref().map(HeaderName::as_str),
        "Loaded loopback forwarded-IP trust before proxy startup"
    );
    let trust = LoopbackTrust {
        expose_platform_identity: Arc::new(AtomicBool::new(initial_identity)),
        forwarded_ip: Arc::new(AtomicBool::new(initial)),
        ja4_header: Arc::new(ArcSwapOption::new(initial_ja4_header)),
    };
    let identity = Arc::downgrade(&trust.expose_platform_identity);
    let snapshot = Arc::downgrade(&trust.forwarded_ip);
    let ja4_header = Arc::downgrade(&trust.ja4_header);
    runtime.spawn(async move {
        while let (Some(snapshot), Some(ja4_header)) = (snapshot.upgrade(), ja4_header.upgrade()) {
            let settings = match config_service.get_settings().await {
                Ok(settings) => Some(settings),
                Err(error) => {
                    tracing::warn!(%error, "Could not refresh forwarded-IP trust; retaining the last known value");
                    None
                }
            };
            let settings_enabled = settings
                .as_ref()
                .map(|settings| settings.trust_loopback_forwarded_ip());
            if let Some(enabled) = apply_forwarded_ip_trust_refresh(&snapshot, settings_enabled) {
                info!(enabled, "Updated loopback forwarded-IP trust from platform settings");
            }
            if let Some(settings) = &settings {
                if let Some(identity) = identity.upgrade() {
                    identity.store(settings.expose_platform_identity(), Ordering::Relaxed);
                }
                let header = loopback_ja4_header(settings);
                let name = header.as_deref().map(HeaderName::as_str).map(str::to_owned);
                if apply_loopback_ja4_header_refresh(&ja4_header, header) {
                    info!(ja4_header = name, "Updated loopback JA4 header from platform settings");
                }
            }
            // Release the task's strong references before sleeping. If the
            // LoadBalancer is dropped, the next weak upgrade ends this task.
            drop(snapshot);
            drop(ja4_header);
            tokio::time::sleep(FORWARDED_IP_TRUST_REFRESH_INTERVAL).await;
        }
    });
    Ok(trust)
}

/// TLS extension data stored in SslDigest via the new Pingora 0.8.0 SslDigestExtension.
///
/// This allows us to capture SNI hostname during the TLS handshake and make it
/// available to the HTTP proxy layer without recomputation.
#[derive(Debug, Clone)]
pub struct TlsExtensionData {
    /// SNI hostname captured during TLS handshake
    pub sni_hostname: String,
    /// The client's JA4, from the ClientHello the pre-TLS hook read
    /// (ADR 066, I6). `None` when it could not be read.
    pub ja4: Option<temps_shield::ja4::Ja4>,
}

/// How the TLS callback treats an SNI hostname.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SniCertPolicy {
    /// Any other hostname: load its certificate; on a miss, ask on-demand TLS.
    Default,
    /// A status page's custom hostname (#1412) whose ownership is proven and
    /// whose page is published: serve its own certificate, never ask
    /// on-demand TLS to mint one.
    StatusPageServing,
    /// A status page's custom hostname that is not verified, or whose page is
    /// unpublished: no certificate at all — no exact match, no wildcard
    /// fallback, no on-demand issuance.
    StatusPageRefused,
}

fn sni_cert_policy(route_table: &CachedPeerTable, sni: &str) -> SniCertPolicy {
    match route_table.status_page_host(sni) {
        None => SniCertPolicy::Default,
        Some(route) if route.slug.is_some() => SniCertPolicy::StatusPageServing,
        Some(_) => SniCertPolicy::StatusPageRefused,
    }
}

/// Hand the connection its certificate chain and key. The objects are
/// reference counted, so this adds references to the cached ones instead of
/// copying or parsing anything.
fn use_identity(
    ssl: &mut pingora_openssl::ssl::SslRef,
    identity: &crate::tls_cert_loader::TlsIdentity,
) -> Result<(), pingora_openssl::error::ErrorStack> {
    use pingora_openssl::ext;
    let mut chain = identity.chain.iter();
    if let Some(leaf) = chain.next() {
        ext::ssl_use_certificate(ssl, leaf)?;
    }
    for cert in chain {
        ext::ssl_add_chain_cert(ssl, cert)?;
    }
    ext::ssl_use_private_key(ssl, &identity.key)
}

/// Dynamic certificate callback for TLS
struct DynamicCertLoader {
    cert_loader: Arc<CertificateLoader>,
    /// Consulted for status-page custom hostnames (#1412) before any
    /// certificate is chosen. Lock-free snapshot read.
    route_table: Arc<CachedPeerTable>,
    /// On-demand HTTP-01 TLS manager (ADR-018). When present and the SNI has no
    /// active cert, the callback asks it to provision one in the background and
    /// still returns `Ok(None)` immediately (Option B: fail-fast, do not block
    /// the handshake). `None` preserves the pre-ADR behavior exactly.
    on_demand_cert_manager: Option<Arc<crate::on_demand_cert::OnDemandCertManager>>,
    /// Holds each connection's JA4 from the pre-TLS hook until the handshake
    /// completes.
    ja4_hook: Arc<crate::shield::Ja4Hook>,
}

#[async_trait]
impl TlsAccept for DynamicCertLoader {
    async fn certificate_callback(&self, ssl_ref: &mut TlsRef) -> () {
        use pingora_openssl::ssl::SslRef;

        // TlsRef is a type alias for SslRef when using OpenSSL
        // We need to cast it to access OpenSSL-specific methods
        let ssl: &mut SslRef = unsafe { std::mem::transmute(ssl_ref) };

        // Get SNI hostname from the SSL context and clone it to avoid borrow conflicts
        let sni = ssl
            .servername(NameType::HOST_NAME)
            .unwrap_or("default")
            .to_string();

        debug!("TLS callback for SNI: {}", sni);

        let policy = sni_cert_policy(&self.route_table, &sni);
        if policy == SniCertPolicy::StatusPageRefused {
            debug!(
                "No certificate for unverified or unpublished status-page hostname {}",
                sni
            );
            return;
        }

        match self.cert_loader.load_cached(&sni).await {
            Ok(Some(cached)) => {
                let identity = match cached.openssl_identity() {
                    Ok(identity) => identity,
                    Err(e) => {
                        debug!("Failed to parse the certificate or key for {}: {}", sni, e);
                        return;
                    }
                };
                debug!(
                    "Loading {} certificate(s) for {}",
                    identity.chain.len(),
                    sni
                );
                if let Err(e) = use_identity(ssl, identity) {
                    debug!("Failed to set the certificate for {}: {}", sni, e);
                    return;
                }

                debug!("Successfully configured TLS for {}", sni);
            }
            Ok(None) => {
                debug!("No certificate found for SNI: {}", sni);
                // ADR-018 on-demand TLS hook (Option B, §1): trigger background
                // issuance for allowlisted, stable, in-zone hostnames, then fall
                // through and return `Ok(None)` immediately. We never block the
                // handshake here — the first request fails fast; the client's
                // retry succeeds once the cert is `active`. The gate (zone +
                // route + one job per host + backoff) is O(1), does no I/O and
                // runs inline. Peer IP isn't readily available in the OpenSSL
                // TLS callback, so the per-IP novelty limiter is passed `None`.
                // The global hourly cap applies to certificate orders, in the
                // issuance job, not to handshakes.
                if policy == SniCertPolicy::Default {
                    if let Some(ref manager) = self.on_demand_cert_manager {
                        let _ = manager.try_enqueue(&sni, None);
                    }
                }
            }
            Err(e) => {
                debug!("Error loading certificate for {}: {}", sni, e);
            }
        }
    }

    /// Store SNI hostname in SslDigestExtension after handshake completes.
    ///
    /// This is a Pingora 0.8.0 feature that allows attaching custom data to the
    /// TLS digest, making it accessible from the HTTP proxy layer via
    /// `session.downstream_session.digest().ssl_digest.extension`.
    async fn handshake_complete_callback(
        &self,
        ssl: &TlsRef,
    ) -> Option<Arc<dyn Any + Send + Sync>> {
        use pingora_openssl::ssl::{NameType as SslNameType, SslRef};

        let ssl_ref: &SslRef = unsafe { std::mem::transmute(ssl) };

        let sni = ssl_ref
            .servername(SslNameType::HOST_NAME)
            .unwrap_or("unknown")
            .to_string();

        debug!("TLS handshake complete for SNI: {}", sni);

        let mut random = [0u8; 32];
        let ja4 = if ssl_ref.client_random(&mut random) == random.len() {
            self.ja4_hook.take(&random).await
        } else {
            None
        };

        Some(Arc::new(TlsExtensionData {
            sni_hostname: sni,
            ja4,
        }))
    }
}

/// Setup plugin system and register all necessary services for the proxy
async fn setup_proxy_plugins(
    db: Arc<DbConnection>,
    config: Arc<ServerConfig>,
) -> Result<ServiceRegistrationContext> {
    // Create registration context - it will create its own registry
    let context = ServiceRegistrationContext::new();

    // Register core services that plugins depend on
    context.register_service(db.clone());

    // Register ConfigPlugin for configuration services
    let config_plugin = Box::new(temps_config_handlers::ConfigPlugin::new(config.clone()));
    config_plugin
        .register_services(&context)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to register ConfigPlugin: {}", e))?;

    // Register GeoPlugin for IP geolocation
    let geo_plugin = temps_geo::GeoPlugin::new();
    geo_plugin
        .register_services(&context)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to register GeoPlugin: {}", e))?;

    debug!("Proxy plugin system initialized");

    Ok(context)
}

/// What a resolved [`ProxyShutdownSignal`] asks Pingora to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyShutdownKind {
    /// Stop now. Pingora closes the listeners and the process goes away.
    Fast,
    /// Hand every listening socket to the process waiting on
    /// [`GracefulUpgrade::socket_path`], then drain in-flight requests
    /// (ADR-130). The ports never close: the successor is already accepting
    /// on the same sockets.
    GracefulUpgrade,
}

/// Custom shutdown signal trait that callers can implement
pub trait ProxyShutdownSignal: Send + Sync {
    /// Wait for the shutdown signal to be triggered, and say what it asks
    /// for. Returning [`ProxyShutdownKind::GracefulUpgrade`] without a
    /// successor listening on the upgrade socket costs the upgrade, not the
    /// process: Pingora logs the failed transfer and shuts down anyway.
    fn wait_for_signal(&self) -> Pin<Box<dyn Future<Output = ProxyShutdownKind> + Send>>;
}

/// Bridge between our custom trait and Pingora's ShutdownSignalWatch
struct ShutdownSignalBridge {
    signal: Box<dyn ProxyShutdownSignal>,
}

impl ShutdownSignalBridge {
    fn new(signal: Box<dyn ProxyShutdownSignal>) -> Self {
        Self { signal }
    }
}

#[async_trait]
impl pingora::server::ShutdownSignalWatch for ShutdownSignalBridge {
    async fn recv(&self) -> pingora::server::ShutdownSignal {
        match self.signal.wait_for_signal().await {
            ProxyShutdownKind::Fast => pingora::server::ShutdownSignal::FastShutdown,
            ProxyShutdownKind::GracefulUpgrade => pingora::server::ShutdownSignal::GracefulUpgrade,
        }
    }
}

/// Process-wide runtime hosting the proxy's periodic control-plane refresh
/// loops (custom-route snapshot, IP block list, cert-host set).
///
/// Each of those loops is the same shape — sleep 60s, run one query, swap an
/// in-memory snapshot — and each used to own an OS thread plus a
/// `current_thread` runtime of its own. Three threads and three runtimes
/// idling on the same timer costs ~430 kB of anonymous RSS on a box where the
/// whole budget is 4 GB, so they share one single-worker runtime instead.
///
/// Deliberately NOT shared with the proxy-log batch writer or the metrics
/// samplers: the batch writer drains a bounded channel fed by the request
/// path and must never queue behind a sampler's disk/`sysinfo` work, so those
/// two keep their own threads. Nothing here runs on the Pingora request path.
static REFRESH_RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();

/// Runtime for the IP block-list refresh, deliberately NOT the one above.
///
/// `LbService::refresh_snapshot` and `CertHostCache::refresh` await their query
/// and then rebuild their collections in a synchronous loop, so on an instance
/// with a large `domains` or `custom_routes` table either can hold a worker
/// without yielding. The block list is the only cross-process propagation path
/// for a new block and starts empty (fail-open), so delaying its refresh has a
/// security consequence the other two loops do not. Giving it its own worker
/// costs one thread and removes that coupling entirely.
static SECURITY_REFRESH_RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> =
    std::sync::OnceLock::new();

/// Handle to [`REFRESH_RUNTIME`], creating it on first use.
fn refresh_runtime() -> Result<tokio::runtime::Handle> {
    shared_runtime(&REFRESH_RUNTIME, "temps-refresh")
}

/// Handle to [`SECURITY_REFRESH_RUNTIME`], creating it on first use.
fn security_refresh_runtime() -> Result<tokio::runtime::Handle> {
    shared_runtime(&SECURITY_REFRESH_RUNTIME, "temps-ipblock")
}

/// Single-worker runtime held in `slot`, built on first use.
fn shared_runtime(
    slot: &'static std::sync::OnceLock<tokio::runtime::Runtime>,
    thread_name: &str,
) -> Result<tokio::runtime::Handle> {
    if let Some(runtime) = slot.get() {
        return Ok(runtime.handle().clone());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name(thread_name)
        .enable_all()
        .build()
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to create the '{}' tokio runtime for proxy refresh loops: {}",
                thread_name,
                e
            )
        })?;
    let handle = runtime.handle().clone();

    // A concurrent first caller may have won the race; its runtime is the one
    // that stays, and the loser's is dropped here without ever having run a
    // task. Both callers end up with a handle to the same runtime.
    match slot.set(runtime) {
        Ok(()) => Ok(handle),
        Err(_) => slot
            .get()
            .map(|runtime| runtime.handle().clone())
            .ok_or_else(|| {
                anyhow::anyhow!("Shared proxy refresh runtime disappeared after being set")
            }),
    }
}

/// Run startup work that may use the shared pool on a runtime that lasts as
/// long as the process.
///
/// A connection stays registered with the runtime that opened it, and goes back
/// into the pool when released. Had this work run on a temporary runtime, a
/// connection it opened would outlive that runtime, and the next acquire to pick
/// it would hang on its health check until the acquire timeout. Whether that
/// happens depends on whether the console has left an idle connection at that
/// moment, so it shows up as an occasional failed startup.
///
/// Anything the work spawns also keeps running, such as the `settings_change`
/// listener `ConfigPlugin` starts, which stops when its `ConfigService` is dropped.
fn block_on_refresh_runtime<F: Future>(future: F) -> Result<F::Output> {
    Ok(refresh_runtime()?.block_on(future))
}

/// Runs `wait`, for a missing location database, only in a process that is
/// taking over from another one.
///
/// Such a process serves nobody yet, and the one it replaces keeps answering
/// until it does, so waiting costs no request. Taking over at once would:
/// requests that an edge rule decides by location are refused while the database
/// is expected. Any other process serves first and loads the database when it
/// arrives.
async fn wait_before_taking_over(
    upgrade: Option<&crate::config::GracefulUpgrade>,
    wait: impl Future<Output = ()>,
) {
    if upgrade.is_some_and(|upgrade| upgrade.receive) {
        wait.await;
    }
}

/// Loads every project's edge rules (ADR-089) and starts the loops that keep
/// them current and record their match counts. The initial load must
/// succeed: serving a project without the rules its operator saved would
/// silently drop its protections.
fn start_edge_rules(
    db: Arc<DbConnection>,
) -> Result<(
    Arc<crate::edge_rules::EdgeRuleGate>,
    Option<Arc<temps_geo::GeoIpService>>,
)> {
    let gate = crate::edge_rules::EdgeRuleGate::start_blocking(db, &security_refresh_runtime()?)
        .map_err(|e| anyhow::anyhow!("Failed to load project edge rules at startup: {e}"))?;
    // The same process-wide database the request log's enrichment uses; a
    // missing one only means geography conditions never match.
    let geo = match temps_geo::GeoIpService::new() {
        Ok(geo) => Some(Arc::new(geo)),
        Err(e) => {
            warn!(
                error = %e,
                "No GeoIP database for edge rules; country, continent, ASN and hosting \
                 network conditions will not match"
            );
            None
        }
    };
    Ok((gate, geo))
}

/// Setup and configure the proxy server with all services
#[allow(clippy::too_many_arguments)]
pub fn setup_proxy_server(
    db: Arc<DbConnection>,
    proxy_config: ProxyConfig,
    crypto: Arc<temps_core::CookieCrypto>,
    encryption_service: Arc<temps_core::EncryptionService>,
    route_table: Arc<CachedPeerTable>,
    shutdown_signal: Box<dyn ProxyShutdownSignal>,
    config: Arc<ServerConfig>,
    stateless_storage: temps_file_store::s3_config::StatelessStorage,
    on_demand_manager: Option<Arc<crate::on_demand::OnDemandManager>>,
    admin_gate: Option<temps_core::admin_gate::AdminGateHandle>,
    // Passed in directly rather than looked up via `context.get_service`:
    // `setup_proxy_plugins` below only ever registers ConfigPlugin+GeoPlugin,
    // so a plugin-registered resolver (e.g. from a plugin implementing
    // per-project retention policies) would never be visible through that
    // isolated context. The caller (single-binary `temps serve`) passes the same
    // `RetentionResolverSlot` the console's `ProxyPlugin` uses; the
    // standalone `temps proxy` binary (no console, ever) passes a fixed
    // default.
    retention_resolver: Arc<dyn temps_core::RetentionResolver>,
    // Same reasoning as `retention_resolver` immediately above.
    // Single-binary `temps serve` passes the `ProjectIpGateSlot` its
    // `ProxyPlugin` pre-registered, which a plugin may have claimed by the
    // time this runs; the standalone `temps proxy` binary passes a fresh,
    // never-claimed slot — see the module doc on `temps_core::project_ip_gate`
    // for why that is an accepted limitation rather than a bug.
    project_ip_gate: Arc<dyn temps_core::ProjectIpGate>,
    request_policy_gate: Arc<dyn temps_core::RequestPolicyGate>,
) -> Result<()> {
    // Fail fast and loud if the configured ports are already taken. Without
    // this, a bind conflict is only discovered deep inside Pingora's own
    // listener setup (`Service::start_service` in pingora-core, which does
    // `.expect("Failed to build listeners")` inside a spawned tokio task).
    // Tokio swallows a panicking task silently -- the process keeps running
    // with that one listener simply never up, so e.g. a port-80 conflict
    // doesn't crash the proxy, it just means HTTP-01 challenges start timing
    // out against a host that never answers, with nothing in the logs
    // pointing at "port 80 was already in use at startup". Checking here,
    // before any of the setup below runs, turns that into an ordinary
    // startup error the existing callers already log and exit on.
    // Not in a successor: the process this one is taking over from is still
    // listening on exactly these addresses, which is the point. Checking them
    // would refuse to start precisely when the handoff is working.
    if !proxy_config
        .graceful_upgrade
        .as_ref()
        .is_some_and(|upgrade| upgrade.receive)
    {
        preflight_check_listen_addresses(&proxy_config)?;
    }

    block_on_refresh_runtime(wait_before_taking_over(
        proxy_config.graceful_upgrade.as_ref(),
        temps_geo::refresh::wait_for_city_database(),
    ))?;

    // Setup plugin system (async operation in sync context)
    let context = block_on_refresh_runtime(setup_proxy_plugins(db.clone(), config.clone()))??;

    // Create service implementations
    let lb_service = Arc::new(LbService::new(db.clone()));

    // Keep the custom-route snapshot in memory so `has_custom_route` and
    // `has_route_for_host` never query Postgres on the request hot path (WS6-G).
    // The shared refresh runtime owns the periodic 60-second refresh, which is
    // the sole propagation mechanism for this instance: admin-API writes
    // (create/update/delete) are handled by the separate console-owned
    // LbService and never reach this object directly. Route changes become
    // visible to real traffic within at most 60 seconds via that loop.
    refresh_runtime()?.spawn(lb_service.clone().run_refresh_loop());
    refresh_runtime()?.spawn(route_table.clone().run_active_probes());
    // Pass over replicas on worker nodes that stopped sending heartbeats.
    refresh_runtime()?.spawn(route_table.clone().run_node_liveness_watch());

    let upstream_resolver = Arc::new(UpstreamResolverImpl::new(
        Arc::new(proxy_config.clone()),
        lb_service,
        route_table.clone(),
    )) as Arc<dyn UpstreamResolver>;

    // Get services from plugin registry
    let ip_service = context.require_service::<temps_geo::IpAddressService>();
    let config_service = context.require_service::<temps_config::ConfigService>();

    // Select the proxy-log storage backend (ClickHouse when TEMPS_CLICKHOUSE_*
    // is configured, else TimescaleDB). The batch writer must use the SAME
    // backend the API read handlers use so writes and reads agree. The
    // ClickHouse client lives only in this background task — never the Pingora
    // hot path.
    let proxy_log_storage = crate::storage::build_proxy_log_storage(
        &config,
        db.clone(),
        ip_service.clone(),
        retention_resolver.clone(),
        config_service.clickhouse_compression(),
    );

    // One counter set shared by the batch writer (log write retries/drops) and
    // the load balancer (request counters), so the metrics sampler persists
    // both from a single snapshot.
    let proxy_metrics = Arc::new(crate::metrics::ProxyMetrics::default());

    // Create batch writer for proxy logs and tracking events (bounded channels + background tasks)
    let (proxy_log_handle, tracking_handle, proxy_log_writer) =
        crate::service::proxy_log_batch_writer::ProxyLogBatchWriter::new(
            db.clone(),
            ip_service.clone(),
            proxy_log_storage,
        );
    let proxy_log_writer = proxy_log_writer.with_metrics(proxy_metrics.clone());
    let proxy_log_handle = proxy_log_handle.with_metrics(proxy_metrics.clone());

    // Spawn the batch writer background task. The runtime is built here so a
    // failure stops startup with an error instead of panicking the thread.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to create tokio runtime for proxy log batch writer: {}",
                e
            )
        })?;
    std::thread::spawn(move || {
        rt.block_on(proxy_log_writer.run());
    });

    let ip_access_control_service = Arc::new(
        crate::service::ip_access_control_service::IpAccessControlService::new(db.clone()),
    );

    // Keep the IP block list in memory so `is_blocked` never queries Postgres on
    // the request hot path. The shared refresh runtime owns the periodic refresh.
    security_refresh_runtime()?.spawn(ip_access_control_service.clone().run_refresh_loop());

    let cert_host_cache = Arc::new(CertHostCache::new(db.clone()));

    // Keep the cert-host set in memory so the HTTP→HTTPS redirect check never
    // queries Postgres on the request hot path (WS3). The shared refresh runtime
    // owns the periodic refresh, alongside the IP block-list loop above.
    refresh_runtime()?.spawn(cert_host_cache.clone().run_refresh_loop());

    let challenge_gate = Arc::new(crate::shield::challenge_gate(&encryption_service));

    // ADR 066: the reputation lists, the built-in baseline until the loader
    // finds a compiled snapshot in `shield_snapshots`; the bypass tokens;
    // and the event store, written in batches off the request path.
    let shield_lists = Arc::new(crate::shield::ShieldLists::default());
    shield_lists.spawn_loader(db.clone(), &security_refresh_runtime()?);
    let (edge_rules, edge_geo) = start_edge_rules(db.clone())?;
    let shield_bypass = Arc::new(crate::shield::BypassTokens::default());
    shield_bypass.spawn(db.clone(), &security_refresh_runtime()?);
    let shield_events = spawn_shield_event_store(&config, db.clone(), &config_service)?;

    let project_context_resolver = Arc::new(ProjectContextResolverImpl::new(route_table.clone()))
        as Arc<dyn ProjectContextResolver>;

    // Create the deployment-asset store for CAS blobs and (when configured)
    // object-store-backed static-site files. `TEMPS_STATIC_STORAGE_BACKEND`
    // is unset for every existing self-hosted install, so this resolves to
    // `StaticStorageBackend::Filesystem` and reproduces today's exact
    // behavior: an `FsFileStore` for the CAS fallback path, and no
    // object-store-backed static serving at all (`static_object_store` stays
    // `None`, so `serve_static_file` keeps reading straight off local disk).
    //
    // When `TEMPS_STATIC_STORAGE_BACKEND=s3`, the SAME S3-backed store,
    // wrapped in one byte-level cache (`CachingFileStore`), backs both the
    // CAS fallback path and static-site serving — both are read on every
    // request to a deployed site, so a warm key must never re-hit S3. See
    // `temps_file_store::cache` for why a plain size-bounded LRU with no TTL
    // is safe for this content (immutable once written under a given key).
    let static_storage_backend =
        temps_file_store::s3_config::resolve_static_storage_backend_for(&stateless_storage)
            .map_err(|error| {
                anyhow::anyhow!("❌ Static-site/CAS storage configuration is invalid\n\n{error}")
            })?;
    let (cas_file_store, static_object_store): (
        Arc<dyn temps_file_store::FileStore>,
        Option<Arc<dyn temps_file_store::FileStore>>,
    ) = match static_storage_backend {
        temps_file_store::s3_config::StaticStorageBackend::Filesystem => (
            Arc::new(temps_file_store::fs_store::FsFileStore::new(
                config_service.data_dir().join("cas"),
            )),
            None,
        ),
        temps_file_store::s3_config::StaticStorageBackend::S3(s3_config) => {
            let byte_cache_max_bytes = temps_file_store::cache::byte_cache_max_bytes_from_env();
            info!(
                bucket = %s3_config.bucket,
                region = %s3_config.region,
                byte_cache_max_bytes,
                "Static-site files and CAS assets are read from S3 \
                 (TEMPS_STATIC_STORAGE_BACKEND=s3), through an in-process byte cache"
            );
            let backend: Arc<dyn temps_file_store::FileStore> =
                Arc::new(temps_file_store::cache::CachingFileStore::new(
                    Arc::new(temps_file_store::s3_store::S3FileStore::new(s3_config)),
                    byte_cache_max_bytes,
                ));
            (backend.clone(), Some(backend))
        }
    };

    // Create the main load balancer
    let loopback_trust = start_forwarded_ip_trust_refresh(config_service.clone())?;
    let disable_https_redirect = security_refresh_runtime()?.block_on(
        load_https_redirect_policy(&config_service, proxy_config.disable_https_redirect),
    )?;
    let external_tls = security_refresh_runtime()?.block_on(load_external_tls(&config_service))?;
    let mut lb = LoadBalancer::new(
        upstream_resolver,
        proxy_log_handle,
        tracking_handle,
        project_context_resolver,
        crypto,
        db.clone(),
        config_service.clone(),
        ip_access_control_service,
        project_ip_gate,
        challenge_gate,
        cert_host_cache,
        disable_https_redirect,
    )
    .with_external_tls(external_tls)
    .with_expose_platform_identity(loopback_trust.expose_platform_identity)
    .with_trust_loopback_forwarded_ip(loopback_trust.forwarded_ip)
    .with_loopback_ja4_header(loopback_trust.ja4_header)
    .with_proxy_metrics(proxy_metrics.clone())
    .with_request_policy_gate(request_policy_gate)
    .with_shield_lists(shield_lists)
    .with_edge_rules(edge_rules, edge_geo)
    .with_shield_bypass_tokens(shield_bypass)
    .with_shield_events(shield_events)
    .with_netwatch(spawn_netwatch()?)
    .with_tunnel_origin(proxy_config.tunnel_origin.clone())
    // ADR-115 D3: node 0's private addresses, from their own view of the
    // route table, only on the consented private address.
    .with_private_ingress(proxy_config.private_ingress.clone().map(|runtime| {
        Arc::new(crate::proxy::PrivateIngressPath::new(
            runtime,
            route_table.private_view(),
        ))
    }))
    // Signed-in addresses (ADR 065 D8). The proxy redeems sign-in codes in
    // process, so it needs the database and the gate key's sealing key; in
    // split topology both are available here as they are to the console.
    .with_gate(Arc::new(crate::handler::gate::ProxyGate::new(
        route_table.clone(),
        Arc::new(temps_routes::gate::GateService::new(
            db.clone(),
            encryption_service.clone(),
        )),
    )));
    if let Some(gate) = admin_gate {
        lb = lb.with_admin_gate(gate);
    }
    if let Some(state) = proxy_config.console_startup.clone() {
        lb = lb.with_console_startup_state(
            state,
            &proxy_config.console_address,
            proxy_config.console_ingress_address.as_deref(),
        );
    }

    // Wire up on-demand scale-to-zero if OnDemandManager was created.
    //
    // The sleeping-domain callback is registered by the caller (serve)
    // BEFORE the route listener's initial load runs, so the first load itself
    // populates sleeping domains and on-demand configs — there is no longer a
    // duplicate `load_routes()` here gating the proxy bind. The idle sweep is
    // likewise started by the caller alongside callback registration.
    if let Some(ref on_demand_manager) = on_demand_manager {
        lb = lb.with_on_demand_manager(Arc::clone(on_demand_manager));
        info!("On-demand scale-to-zero enabled");
    }

    // Wire path-keyed file store for static asset serving
    lb = lb.with_file_store(cas_file_store);
    info!("Path-keyed file store enabled");
    if let Some(store) = static_object_store {
        lb = lb.with_static_object_store(store);
    }

    // Proxy hot-path metrics: a background sampler snapshots the lock-free
    // request counters on the monitoring scrape interval and writes deltas to
    // the metrics store as control-plane node points, where the console's
    // `GET /nodes/{id}/metrics` endpoint and the alert evaluator read them.
    // Works identically in single-process and split (ADR-017) topologies —
    // the store is the meeting point, never in-process state. Mirrors the
    // dedicated-thread pattern of the proxy-log batch writer above.
    //
    // The same thread also runs `NodeMetricsSampler`. Its process fd series
    // always come from here — this is the process most likely to be under
    // connection-count stress, so it is the natural place to catch it
    // approaching its descriptor ceiling before it starts refusing new
    // connections. The machine-wide series (cpu/memory/disk/network) are
    // sampled here only when the console shares this process; in split
    // topology the console samples them, so the host is written once.
    {
        let proxy_metrics = lb.proxy_metrics();
        let sampler_config_service = config_service.clone();
        let sampler_config = config.clone();
        let sampler_db = db.clone();
        let node_sampler_config_service = config_service.clone();
        let node_sampler_data_dir = config.data_dir.clone();
        let node_sampler_scope = if proxy_config.host_metrics {
            temps_metrics::NodeMetricsScope::All
        } else {
            temps_metrics::NodeMetricsScope::Process
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to create tokio runtime for proxy metrics sampler: {}",
                    e
                )
            })?;
        std::thread::spawn(move || {
            rt.block_on(async move {
                let store = crate::service::metrics_sampler::build_metrics_store(
                    &sampler_config_service,
                    &sampler_config,
                    sampler_db,
                )
                .await;
                let proxy_sampler = crate::service::metrics_sampler::ProxyMetricsSampler::new(
                    proxy_metrics,
                    store.clone(),
                    sampler_config_service,
                )
                .run();
                let node_sampler = temps_metrics::NodeMetricsSampler::with_scope(
                    store,
                    node_sampler_config_service,
                    node_sampler_data_dir,
                    node_sampler_scope,
                )
                .run();
                tokio::join!(proxy_sampler, node_sampler);
            });
        });
        info!("Proxy and node metrics samplers enabled");
    }

    // Setup Pingora server with explicit configuration.
    //
    // `upgrade` is on only in a successor started by a self-update handoff
    // (ADR-130): bootstrap then takes the listening sockets from the process
    // that already holds them, over `upgrade_sock`, instead of binding its
    // own. Every other start binds, so a failed or absent handoff can never
    // leave the ports to a process that is not there.
    let graceful_upgrade = proxy_config.graceful_upgrade.clone();
    let opt = Opt {
        upgrade: graceful_upgrade
            .as_ref()
            .is_some_and(|upgrade| upgrade.receive),
        daemon: false,    // Don't daemonize (systemd handles this)
        nocapture: false, // Not running under cargo test
        test: false,      // Not in test mode
        conf: None,       // No config file path
    };

    // Pingora's default ServerConf runs each service on a SINGLE worker thread,
    // which caps the whole data plane at one core (~20k req/s) while the rest
    // of the machine idles. Size the work-stealing runtime to the host, capped
    // so the proxy doesn't starve the console/background services on big boxes.
    let default_server_conf = pingora_core::server::configuration::ServerConf::default();
    let conf = pingora_core::server::configuration::ServerConf {
        threads: std::thread::available_parallelism()
            .map(|n| n.get().min(16))
            .unwrap_or(4),
        // Both halves of a handoff must name the same socket: the outgoing
        // process sends its listeners to it, the successor receives them on
        // it. Left at Pingora's default (a path in /tmp) when no handoff is
        // configured, where nothing ever connects to it.
        upgrade_sock: graceful_upgrade
            .as_ref()
            .map(|upgrade| upgrade.socket_path.clone())
            .unwrap_or_else(|| default_server_conf.upgrade_sock.clone()),
        ..default_server_conf
    };
    info!("Proxy data plane worker threads: {}", conf.threads);
    let mut server = pingora_core::server::Server::new_with_opt_and_conf(Some(opt), conf);
    // The successor tells its predecessor it is at the socket from here, and
    // not a moment earlier: `bootstrap` binds the upgrade socket and then
    // waits a bounded number of seconds for the transfer, so a predecessor
    // that started sending while this process was still loading would give
    // up before it arrived.
    if let Some(before_receive) = graceful_upgrade
        .as_ref()
        .filter(|upgrade| upgrade.receive)
        .and_then(|upgrade| upgrade.before_receive.clone())
    {
        before_receive();
    }
    server.bootstrap();

    // Create HTTP proxy service using the builder (Pingora 0.8.0)
    // Limit downstream connection reuse to prevent slow memory leaks from long-lived
    // keep-alive connections. Equivalent to nginx's keepalive_requests directive.
    // 8192 (vs 1024) keeps the leak bound while cutting connection-recycle churn
    // 8x at high req/s (each recycle costs a client reconnect + a TIME_WAIT slot).
    let mut server_options = HttpServerOptions::default();
    server_options.keepalive_request_limit = Some(8192);

    let mut proxy_service = ProxyServiceBuilder::new(&server.configuration, lb)
        .name("Temps HTTP Proxy Service")
        .server_options(server_options)
        .build();

    proxy_service.add_listener(downstream_tcp_listener(&proxy_config.address));
    // ADR-107 D3: the control plane's tunnel origin. Pingora cannot add a
    // listener once it runs, so it is bound now whether or not a tunnel runs
    // here yet.
    let mut held_tunnel_origin = None;
    if let Some(origin) = proxy_config.tunnel_origin.as_deref() {
        // In a successor, the address the predecessor holds — claimed by
        // address, so the inherited socket is the one this process serves on
        // (ADR-130). Otherwise the first candidate that binds, held from here
        // on and handed to the service below.
        let inherited = graceful_upgrade
            .as_ref()
            .filter(|upgrade| upgrade.receive)
            .and_then(|upgrade| upgrade.inherited_tunnel_origin);
        let address = inherited.or_else(|| {
            let (address, listener) = bind_tunnel_origin(tunnel_origin_candidates_for(
                &proxy_config,
                temps_core::tunnel_origin::tunnel_origin_candidates(),
            ))?;
            held_tunnel_origin = Some((address.to_string(), listener));
            Some(address)
        });
        if let Some(address) = address {
            proxy_service.add_listener(downstream_tcp_listener(&address.to_string()));
            origin.mark_bound(address.port());
            info!(%address, "Tunnel origin listener configured for the control plane's tunnels");
        }
    }
    // Add TLS if configured
    if let Some(ref tls_address) = proxy_config.tls_address {
        debug!("Adding TLS service on {}", tls_address);

        // Create certificate loader for dynamic SNI resolution
        let cert_loader = Arc::new(CertificateLoader::new(
            db.clone(),
            encryption_service.clone(),
        ));

        // Create TLS callback handler. The on-demand cert manager (ADR-018) is
        // taken from the proxy config; `None` keeps the legacy fail-fast-only
        // behavior. tls_cert_loader stays a pure DB lookup — the manager lives
        // only in DynamicCertLoader, never in the loader (ADR §7).
        // ADR 066, I6: the JA4 is read from the raw ClientHello before
        // OpenSSL sees it, and handed to the handshake callback.
        let ja4_hook = Arc::new(crate::shield::Ja4Hook::default());
        let tls_callbacks: Box<dyn TlsAccept + Send + Sync> = Box::new(DynamicCertLoader {
            cert_loader,
            route_table: route_table.clone(),
            on_demand_cert_manager: proxy_config.on_demand_cert_manager.clone(),
            ja4_hook: ja4_hook.clone(),
        });

        // Create TLS settings with dynamic certificate callback and HTTP/2 support
        let tls_settings = public_tls_settings(tls_callbacks)
            .map_err(|e| anyhow::anyhow!("Failed to create TLS settings: {}", e))?;

        // HTTP/2 via ALPN and read-ahead are set in `public_tls_settings`.
        proxy_service.add_listener(
            ListenerConfig::tcp(tls_address)
                .tls(tls_settings)
                .l4_buffer(downstream_l4_buffer()),
        );
        // Runs only on TLS endpoints: Pingora calls it before the handshake.
        proxy_service.endpoints().set_pre_tls_callback(ja4_hook);
        debug!(
            "TLS listener configured on {} with HTTP/2 support",
            tls_address
        );
    }

    // ADR-115 D3: what the listeners bound decides whether a private
    // address can be served here; Pingora binds them only now.
    if let Some(private) = proxy_config.private_ingress.as_deref() {
        private.set_proxy_listeners(
            std::iter::once(proxy_config.address.as_str())
                .chain(proxy_config.tls_address.as_deref())
                .filter_map(|address| address.parse().ok())
                .collect(),
        );
    }

    // Set TCP-level connection filter for early IP blocking (Pingora 0.8.0 feature)
    // This rejects blocked IPs at the TCP layer before TLS handshake or HTTP processing,
    // saving significant resources compared to HTTP-layer blocking.
    let tcp_filter = Arc::new(TcpConnectionFilter::new(db.clone()));
    proxy_service.set_connection_filter(tcp_filter);
    debug!("TCP connection filter configured for early IP blocking");

    // A panic in the service (its listeners cannot bind) ends the process
    // instead of one thread, so the service manager sees it (issue #2251).
    let mut proxy_service = crate::fatal_service::ExitOnPanic::new(
        proxy_service,
        proxy_config.listeners_bound.clone().unwrap_or_default(),
    );
    if let Some((address, listener)) = held_tunnel_origin {
        proxy_service = proxy_service.holding(address, listener);
    }
    server.add_service(proxy_service);

    info!("Starting proxy server on {}", proxy_config.address);
    if let Some(ref tls_addr) = proxy_config.tls_address {
        info!("TLS server will listen on {}", tls_addr);
    }

    let run_args = RunArgs {
        shutdown_signal: Box::new(ShutdownSignalBridge::new(shutdown_signal)),
    };
    server.run(run_args);

    Ok(())
}

/// Refuse a visitor that offers nothing newer than TLS 1.1. Set here rather
/// than left to the preset Pingora starts from, which a release could change.
fn refuse_tls_before_1_2(tls_settings: &mut TlsSettings) -> pingora::Result<()> {
    use pingora_openssl::ssl::SslVersion;
    tls_settings
        .set_min_proto_version(Some(SslVersion::TLS1_2))
        .or_err(
            pingora_core::ErrorType::InternalError,
            "could not set TLS 1.2 as the oldest version of the public listener",
        )
}

/// The TLS settings of the public HTTPS listener: the certificate is chosen
/// per handshake by `callbacks`, TLS 1.0 and 1.1 are refused
/// ([`refuse_tls_before_1_2`]), HTTP/2 is offered through ALPN, and OpenSSL
/// reads whole records per `recv` ([`read_records_in_one_recv`]).
///
/// No key exchange group list is set, on purpose: the listener then offers
/// what the linked OpenSSL offers by default, which for the vendored OpenSSL
/// 3.6 is the X25519MLKEM768 hybrid first and the classical groups after it
/// (ADR-129). `public_tls_tests` holds both halves of that against a real
/// listener, so setting a group list here, or linking an OpenSSL without the
/// hybrid, fails a test instead of silently dropping it.
fn public_tls_settings(
    callbacks: Box<dyn TlsAccept + Send + Sync>,
) -> pingora::Result<TlsSettings> {
    let mut tls_settings = TlsSettings::with_callbacks(callbacks)?;
    refuse_tls_before_1_2(&mut tls_settings)?;
    // HTTP/2 via ALPN (Application-Layer Protocol Negotiation).
    tls_settings.enable_h2();
    // The listener has no read buffer of its own (`DOWNSTREAM_READ_BUFFER`).
    read_records_in_one_recv(&mut tls_settings);
    Ok(tls_settings)
}

#[cfg(test)]
mod graceful_upgrade_tests;
#[cfg(test)]
mod public_tls_tests;

/// Bind every configured proxy listener address, holding all of them open
/// simultaneously until every check has run, so a port conflict is reported
/// as a normal startup error instead of a silently swallowed panic inside
/// Pingora (see the comment at the top of `setup_proxy_server`).
///
/// Binding must overlap, not just happen -- Pingora opens `TEMPS_ADDRESS` and
/// `TEMPS_TLS_ADDRESS` *concurrently*, so if they're accidentally set to the
/// same address, checking each one in isolation (bind, then immediately
/// release before checking the next) would let both checks pass: the first
/// probe frees the port before the second one binds it. Only the same
/// address held open at once actually reproduces Pingora's real conflict.
///
/// `std::net::TcpListener::bind` sets `SO_REUSEADDR` on Unix, so this only
/// rejects an address something is *actively listening* on -- it does not
/// false-positive on a socket still winding down in `TIME_WAIT`, which is
/// exactly the case Pingora's own bind retries are designed to tolerate.
fn preflight_check_listen_addresses(proxy_config: &ProxyConfig) -> Result<()> {
    let _http_listener = bind_or_report(&proxy_config.address, "TEMPS_ADDRESS")?;
    if let Some(ref tls_address) = proxy_config.tls_address {
        let _tls_listener = bind_or_report(tls_address, "TEMPS_TLS_ADDRESS")?;
    }
    Ok(())
}

/// `candidates` without the ports this process's own listeners use (HTTP,
/// TLS, the console's): they are not bound yet when the tunnel origin is
/// chosen, so it would take them. Compared by port alone, so a
/// wildcard listener (`0.0.0.0:7481`) excludes its loopback form too.
fn tunnel_origin_candidates_for(
    proxy_config: &ProxyConfig,
    candidates: impl IntoIterator<Item = std::net::SocketAddr>,
) -> Vec<std::net::SocketAddr> {
    let own: Vec<u16> = [
        Some(proxy_config.address.as_str()),
        proxy_config.tls_address.as_deref(),
        Some(proxy_config.console_address.as_str()),
        proxy_config.console_ingress_address.as_deref(),
        proxy_config.internal_dns_sync_address.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|address| address.rsplit_once(':')?.1.parse().ok())
    .collect();
    candidates
        .into_iter()
        .filter(|candidate| !own.contains(&candidate.port()))
        .collect()
}

/// Listen on the first of `candidates` that is free, for the control plane's
/// tunnel origin (ADR-107 D3). The first is the default `edge_port`, which a worker
/// agent on the same machine holds for its own connectors; the control
/// plane then takes the next free one. Unlike the main listeners, none being
/// free is not fatal: the proxy serves without it, and a tunnel placed on
/// the control plane reports why it cannot start.
///
/// The socket is returned, not only its address: it stays bound until the
/// service accepts on it. Testing a port, releasing it and leaving Pingora to
/// bind it again would let another Temps process on the machine take it in
/// between, and Pingora's failed bind ends the whole process.
fn bind_tunnel_origin(
    candidates: impl IntoIterator<Item = std::net::SocketAddr>,
) -> Option<(std::net::SocketAddr, std::net::TcpListener)> {
    let mut tried = Vec::new();
    for address in candidates {
        let bound = std::net::TcpListener::bind(address).and_then(|listener| {
            // Pingora's runtime takes over only a socket that does not block.
            listener.set_nonblocking(true)?;
            Ok(listener)
        });
        match bound {
            Ok(listener) => {
                if !tried.is_empty() {
                    tracing::warn!(
                        %address,
                        taken = ?tried,
                        "the control plane's tunnel origin listens on a later port because the \
                         first is taken (often by a worker agent on this machine); tunnels placed \
                         only on the control plane follow it"
                    );
                }
                return Some((address, listener));
            }
            Err(error) => {
                debug!(%address, %error, "tunnel origin port taken; trying the next one");
                tried.push(address);
            }
        }
    }
    tracing::warn!(
        taken = ?tried,
        "the control plane's tunnel origin could not listen on any of its ports, so tunnels \
         cannot run on the control plane until one is free and Temps restarts \
         (`ss -ltnp` shows what holds them)"
    );
    None
}

/// Test-only convenience wrapper around `bind_or_report` for exercising a
/// single address in isolation; production code always goes through
/// `preflight_check_listen_addresses`, which must hold multiple listeners
/// open at once (see its doc comment for why).
#[cfg(test)]
fn check_address_bindable(address: &str, env_var: &str) -> Result<()> {
    bind_or_report(address, env_var).map(|_| ())
}

fn bind_or_report(address: &str, env_var: &str) -> Result<std::net::TcpListener> {
    std::net::TcpListener::bind(address)
        .map_err(|e| anyhow::anyhow!(bind_failure_message(address, env_var, e.kind(), &e)))
}

/// Render an actionable message for a failed bind, distinguishing "something
/// else already has this port" from "we're not allowed to bind this port" --
/// binding to a port below 1024 without root/`CAP_NET_BIND_SERVICE` fails
/// with `PermissionDenied`, not `AddrInUse`, and is common enough (`temps
/// serve` run as a non-root user against the default 80/443) that lumping it
/// into "another process is listening" would send the operator chasing a
/// process that doesn't exist.
fn bind_failure_message(
    address: &str,
    env_var: &str,
    kind: std::io::ErrorKind,
    err: &dyn std::fmt::Display,
) -> String {
    if kind == std::io::ErrorKind::PermissionDenied {
        format!(
            "Cannot start the proxy: not permitted to bind to {address}: {err}. Binding to \
             ports below 1024 usually requires root or `CAP_NET_BIND_SERVICE` (Linux: \
             `sudo setcap 'cap_net_bind_service=+ep' $(which temps)`). Either run Temps with \
             that capability, or set {env_var} to a port >= 1024 and restart."
        )
    } else {
        let port = address.rsplit(':').next().unwrap_or(address);
        format!(
            "Cannot start the proxy: failed to bind to {address}: {err}. Another process on \
             this machine is already listening on that port -- find it with \
             `lsof -iTCP:{port} -sTCP:LISTEN -n -P` (macOS/Linux) or `ss -ltnp | grep :{port}` \
             (Linux), stop it, then restart Temps. To use a different port instead, set \
             {env_var} and restart."
        )
    }
}

/// The node's netwatch exchange (ADR 066 D12), on the shared refresh
/// runtime. Off unless `TEMPS_NETWATCH` turns it on.
fn spawn_netwatch() -> Result<temps_shield::netwatch::Netwatch> {
    let config = temps_shield::netwatch::NetwatchConfig::from_env();
    if config.enabled {
        tracing::info!(
            ?config,
            "Shield: reading netwatch bans and reporting requests to it"
        );
    }
    let runtime = security_refresh_runtime()?;
    let _entered = runtime.enter();
    Ok(temps_shield::netwatch::spawn(config))
}

/// The proxy's Shield event store (ADR 066, I8), writing on the shared
/// refresh runtime: events arrive in batches and a slow write only drops
/// events, never delays a request.
fn spawn_shield_event_store(
    config: &ServerConfig,
    db: Arc<DbConnection>,
    config_service: &temps_config::ConfigService,
) -> Result<Arc<dyn temps_shield::EventSink>> {
    let (store, writer) =
        crate::shield::ShieldEventStore::new(crate::shield::EventBackend::from_config(
            Some(config),
            db,
            config_service.clickhouse_compression(),
        ));
    refresh_runtime()?.spawn(writer.run());
    Ok(store)
}

/// Create a proxy service with the given configuration
pub fn create_proxy_service(
    db: Arc<DbConnection>,
    proxy_config: ProxyConfig,
    crypto: Arc<temps_core::CookieCrypto>,
    route_table: Arc<CachedPeerTable>,
    config: Arc<ServerConfig>,
    retention_resolver: Arc<dyn temps_core::RetentionResolver>,
    project_ip_gate: Arc<dyn temps_core::ProjectIpGate>,
) -> Result<LoadBalancer> {
    // Setup plugin system (async operation in sync context)
    let context = block_on_refresh_runtime(setup_proxy_plugins(db.clone(), config.clone()))??;

    // Create service implementations
    let lb_service = Arc::new(LbService::new(db.clone()));

    // Keep the custom-route snapshot in memory so `has_custom_route` and
    // `has_route_for_host` never query Postgres on the request hot path (WS6-G).
    refresh_runtime()?.spawn(lb_service.clone().run_refresh_loop());
    refresh_runtime()?.spawn(route_table.clone().run_active_probes());
    // Pass over replicas on worker nodes that stopped sending heartbeats.
    refresh_runtime()?.spawn(route_table.clone().run_node_liveness_watch());

    let upstream_resolver = Arc::new(UpstreamResolverImpl::new(
        Arc::new(proxy_config.clone()),
        lb_service,
        route_table.clone(),
    )) as Arc<dyn UpstreamResolver>;

    // Get services from plugin registry
    let ip_service = context.require_service::<temps_geo::IpAddressService>();
    let config_service = context.require_service::<temps_config::ConfigService>();

    // Select the proxy-log storage backend (ClickHouse when TEMPS_CLICKHOUSE_*
    // is configured, else TimescaleDB). The batch writer must use the SAME
    // backend the API read handlers use so writes and reads agree. The
    // ClickHouse client lives only in this background task — never the Pingora
    // hot path.
    let proxy_log_storage = crate::storage::build_proxy_log_storage(
        &config,
        db.clone(),
        ip_service.clone(),
        retention_resolver.clone(),
        config_service.clickhouse_compression(),
    );

    // One counter set shared by the batch writer (log write retries/drops) and
    // the load balancer (request counters), so the metrics sampler persists
    // both from a single snapshot.
    let proxy_metrics = Arc::new(crate::metrics::ProxyMetrics::default());

    // Create batch writer for proxy logs and tracking events (bounded channels + background tasks)
    let (proxy_log_handle, tracking_handle, proxy_log_writer) =
        crate::service::proxy_log_batch_writer::ProxyLogBatchWriter::new(
            db.clone(),
            ip_service.clone(),
            proxy_log_storage,
        );
    let proxy_log_writer = proxy_log_writer.with_metrics(proxy_metrics.clone());
    let proxy_log_handle = proxy_log_handle.with_metrics(proxy_metrics.clone());

    // Spawn the batch writer background task. The runtime is built here so a
    // failure stops startup with an error instead of panicking the thread.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to create tokio runtime for proxy log batch writer: {}",
                e
            )
        })?;
    std::thread::spawn(move || {
        rt.block_on(proxy_log_writer.run());
    });

    let ip_access_control_service = Arc::new(
        crate::service::ip_access_control_service::IpAccessControlService::new(db.clone()),
    );

    // Keep the IP block list in memory so `is_blocked` never queries Postgres on
    // the request hot path. The shared refresh runtime owns the periodic refresh.
    security_refresh_runtime()?.spawn(ip_access_control_service.clone().run_refresh_loop());

    let cert_host_cache = Arc::new(CertHostCache::new(db.clone()));

    // Keep the cert-host set in memory so the HTTP→HTTPS redirect check never
    // queries Postgres on the request hot path (WS3). The shared refresh runtime
    // owns the periodic refresh, alongside the IP block-list loop above.
    refresh_runtime()?.spawn(cert_host_cache.clone().run_refresh_loop());

    let challenge_gate = Arc::new(crate::shield::challenge_gate(
        &temps_core::EncryptionService::new(&config.encryption_key)?,
    ));
    let shield_lists = Arc::new(crate::shield::ShieldLists::default());
    shield_lists.spawn_loader(db.clone(), &security_refresh_runtime()?);
    let (edge_rules, edge_geo) = start_edge_rules(db.clone())?;
    let shield_bypass = Arc::new(crate::shield::BypassTokens::default());
    shield_bypass.spawn(db.clone(), &security_refresh_runtime()?);
    let shield_events = spawn_shield_event_store(&config, db.clone(), &config_service)?;

    let project_context_resolver = Arc::new(ProjectContextResolverImpl::new(route_table.clone()))
        as Arc<dyn ProjectContextResolver>;

    // Create the main load balancer
    let loopback_trust = start_forwarded_ip_trust_refresh(config_service.clone())?;
    let disable_https_redirect = security_refresh_runtime()?.block_on(
        load_https_redirect_policy(&config_service, proxy_config.disable_https_redirect),
    )?;
    let external_tls = security_refresh_runtime()?.block_on(load_external_tls(&config_service))?;
    let lb = LoadBalancer::new(
        upstream_resolver,
        proxy_log_handle,
        tracking_handle,
        project_context_resolver,
        crypto,
        db,
        config_service,
        ip_access_control_service,
        project_ip_gate,
        challenge_gate,
        cert_host_cache,
        disable_https_redirect,
    )
    .with_external_tls(external_tls)
    .with_expose_platform_identity(loopback_trust.expose_platform_identity)
    .with_trust_loopback_forwarded_ip(loopback_trust.forwarded_ip)
    .with_loopback_ja4_header(loopback_trust.ja4_header)
    .with_proxy_metrics(proxy_metrics)
    .with_shield_lists(shield_lists)
    .with_edge_rules(edge_rules, edge_geo)
    .with_shield_bypass_tokens(shield_bypass)
    .with_shield_events(shield_events)
    .with_netwatch(spawn_netwatch()?);

    Ok(lb)
}

#[cfg(test)]
mod plugin_setup_runtime_tests {
    use super::*;

    /// Only the process that takes over waits for a missing location database:
    /// any other one is the only one that can answer.
    #[tokio::test]
    async fn only_a_process_that_takes_over_waits_before_serving() {
        let waits = |receive: Option<bool>| async move {
            let upgrade = receive.map(|receive| crate::config::GracefulUpgrade {
                receive,
                socket_path: "/nonexistent/upgrade.sock".to_string(),
                before_receive: None,
                inherited_tunnel_origin: None,
            });
            let mut waited = false;
            wait_before_taking_over(upgrade.as_ref(), async { waited = true }).await;
            waited
        };
        assert!(waits(Some(true)).await);
        assert!(!waits(Some(false)).await, "the process being replaced");
        assert!(!waits(None).await, "an ordinary start");
    }

    #[test]
    fn a_connection_opened_during_setup_stays_usable_afterwards() {
        let other_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _context = other_runtime.enter();
        let database = match other_runtime.block_on(temps_test_utils::TestDatabase::new()) {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping plugin setup runtime test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("plugin setup runtime test database failed: {error}"),
        };
        // One connection, so the acquire below must get the one setup opened.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(3))
            .connect_lazy(&database.database_url)
            .unwrap();

        let setup_pool = pool.clone();
        block_on_refresh_runtime(async move {
            drop(setup_pool.acquire().await.unwrap());
            // Gives the connection time to go back into the pool.
            tokio::time::sleep(Duration::from_millis(300)).await;
        })
        .unwrap();

        other_runtime
            .block_on(pool.acquire())
            .expect("a connection opened during setup must stay usable");
    }
}

#[cfg(test)]
mod preflight_bind_tests {
    use super::*;
    use chrono::Utc;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
    use temps_config::AppSettings;
    use temps_entities::settings;

    fn test_config() -> Arc<ServerConfig> {
        Arc::new(
            ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgresql://test".to_string(),
                None,
                Some("127.0.0.1:8000".to_string()),
            )
            .expect("create test server config"),
        )
    }

    #[tokio::test]
    async fn external_tls_disables_origin_redirects_even_with_a_public_https_url() {
        for (external_tls, explicit_disable, expected) in [
            (true, false, true),
            (true, true, true),
            (false, false, false),
            (false, true, true),
        ] {
            let row = settings::Model {
                id: 1,
                data: serde_json::json!({
                    "external_url": "https://console.apps.example.com",
                    "external_tls": external_tls,
                }),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[row]])
                .into_connection();
            let service = temps_config::ConfigService::new(test_config(), Arc::new(db));
            assert_eq!(
                load_https_redirect_policy(&service, explicit_disable)
                    .await
                    .unwrap(),
                expected
            );
        }
    }

    /// The startup read that feeds `LoadBalancer::with_external_tls` is the
    /// settings value alone: the operator's `--disable-https-redirect` flag
    /// must not leak into it, or `console_force_https` could never tell "TLS
    /// ends in front" apart from "redirect switched off".
    #[tokio::test]
    async fn startup_external_tls_is_the_setting_and_not_the_kill_switch() {
        for stored in [true, false] {
            let row = settings::Model {
                id: 1,
                data: serde_json::json!({ "external_tls": stored }),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[row]])
                .into_connection();
            let service = temps_config::ConfigService::new(test_config(), Arc::new(db));
            assert_eq!(load_external_tls(&service).await.unwrap(), stored);
        }
    }

    #[tokio::test]
    async fn external_tls_policy_must_be_loaded_before_the_proxy_starts() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("settings unavailable".to_string())])
            .into_connection();
        let service = temps_config::ConfigService::new(test_config(), Arc::new(db));
        let error = load_https_redirect_policy(&service, false)
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("Cannot start proxy: failed to load external TLS policy"));

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("settings unavailable".to_string())])
            .into_connection();
        let service = temps_config::ConfigService::new(test_config(), Arc::new(db));
        assert!(load_external_tls(&service)
            .await
            .unwrap_err()
            .to_string()
            .contains("Cannot start proxy: failed to load external TLS policy"));
    }

    #[test]
    fn initial_forwarded_ip_trust_loads_saved_admin_choice() {
        let settings = AppSettings {
            trust_loopback_forwarded_ip: Some(true),
            expose_platform_identity: Some(true),
            ..AppSettings::default()
        };
        let row = settings::Model {
            id: 1,
            data: settings.to_json(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[row]])
            .into_connection();
        let service = Arc::new(temps_config::ConfigService::new(
            test_config(),
            Arc::new(db),
        ));

        let trust = start_forwarded_ip_trust_refresh(service)
            .expect("saved admin opt-in must apply at startup");
        assert!(trust.forwarded_ip.load(Ordering::Relaxed));
        assert!(trust.expose_platform_identity.load(Ordering::Relaxed));
        assert!(
            trust.ja4_header.load().is_none(),
            "no JA4 header configured"
        );
    }

    #[test]
    fn initial_loopback_ja4_header_loads_saved_admin_choice() {
        let settings = AppSettings {
            trust_loopback_forwarded_ip: Some(true),
            loopback_ja4_header: Some("x-ja4".into()),
            ..AppSettings::default()
        };
        let row = settings::Model {
            id: 1,
            data: settings.to_json(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[row]])
            .into_connection();
        let service = Arc::new(temps_config::ConfigService::new(
            test_config(),
            Arc::new(db),
        ));

        let trust = start_forwarded_ip_trust_refresh(service)
            .expect("saved JA4 header must apply at startup");
        assert_eq!(
            trust.ja4_header.load().as_deref().map(HeaderName::as_str),
            Some("x-ja4")
        );
    }

    #[test]
    fn loopback_ja4_header_refresh_reports_changes_only() {
        let snapshot = ArcSwapOption::empty();
        let header = || Some(Arc::new(HeaderName::from_static("x-ja4")));

        assert!(apply_loopback_ja4_header_refresh(&snapshot, header()));
        assert!(!apply_loopback_ja4_header_refresh(&snapshot, header()));
        assert_eq!(
            snapshot.load().as_deref().map(HeaderName::as_str),
            Some("x-ja4")
        );
        assert!(apply_loopback_ja4_header_refresh(&snapshot, None));
        assert!(snapshot.load().is_none());
    }

    /// A stored name the handler would refuse is ignored, never trusted:
    /// the proxy strips the header it trusts from every request.
    #[test]
    fn invalid_stored_loopback_ja4_header_is_ignored() {
        for stored in ["x ja4", "authorization", "cookie"] {
            let settings = AppSettings {
                loopback_ja4_header: Some(stored.into()),
                ..AppSettings::default()
            };
            assert!(loopback_ja4_header(&settings).is_none(), "{stored}");
        }
        let settings = AppSettings {
            loopback_ja4_header: Some(" X-JA4 ".into()),
            ..AppSettings::default()
        };
        assert_eq!(
            loopback_ja4_header(&settings)
                .as_deref()
                .map(HeaderName::as_str),
            Some("x-ja4")
        );
    }

    #[test]
    fn initial_forwarded_ip_trust_fails_closed_on_settings_read_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("settings unavailable".to_string())])
            .into_connection();
        let service = Arc::new(temps_config::ConfigService::new(
            test_config(),
            Arc::new(db),
        ));

        let error = start_forwarded_ip_trust_refresh(service)
            .expect_err("proxy must not accept traffic before IP policy is known");
        assert!(error
            .to_string()
            .contains("failed to load forwarded-IP trust setting"));
        assert!(error.to_string().contains("settings unavailable"));
    }

    #[test]
    fn failed_forwarded_ip_trust_refresh_keeps_last_known_admin_choice() {
        let snapshot = AtomicBool::new(false);

        assert_eq!(
            apply_forwarded_ip_trust_refresh(&snapshot, Some(true)),
            Some(true)
        );
        assert_eq!(apply_forwarded_ip_trust_refresh(&snapshot, None), None);
        assert!(snapshot.load(Ordering::Relaxed));

        assert_eq!(
            apply_forwarded_ip_trust_refresh(&snapshot, Some(false)),
            Some(false)
        );
        assert!(!snapshot.load(Ordering::Relaxed));
    }

    #[test]
    fn forwarded_ip_trust_refresh_task_stops_once_load_balancer_is_dropped() {
        // The refresh loop's exit condition is `weak.upgrade()` returning `None`
        // once every strong `Arc<AtomicBool>` (held by the `LoadBalancer`) is
        // dropped. Exercising the real spawned task would require sleeping past
        // `FORWARDED_IP_TRUST_REFRESH_INTERVAL` in a test; asserting the upgrade
        // behavior directly proves the precondition the loop relies on to end,
        // without a real-time wait.
        let settings = AppSettings {
            trust_loopback_forwarded_ip: Some(false),
            ..AppSettings::default()
        };
        let row = settings::Model {
            id: 1,
            data: settings.to_json(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[row]])
            .into_connection();
        let service = Arc::new(temps_config::ConfigService::new(
            test_config(),
            Arc::new(db),
        ));

        let trust =
            start_forwarded_ip_trust_refresh(service).expect("initial settings load succeeds");
        let weak = Arc::downgrade(&trust.forwarded_ip);
        assert!(weak.upgrade().is_some(), "still held by this test's Arc");

        drop(trust);
        assert!(
            weak.upgrade().is_none(),
            "once the LoadBalancer's Arc is dropped, the next loop iteration's \
             weak upgrade must fail so the background task exits"
        );
    }

    /// A response header plus a small body must fit the write buffer, so
    /// they reach the client in one send rather than two.
    #[test]
    fn a_header_and_a_small_body_fit_one_downstream_write() {
        let header = 400;
        let small_body = 2_500;
        assert!(downstream_l4_buffer().write_capacity() >= header + small_body);
    }

    /// An idle connection holds no read buffer, over plain HTTP or TLS,
    /// instead of Pingora's 64 KiB on every one.
    #[test]
    fn idle_connections_hold_no_read_buffer() {
        assert_eq!(downstream_l4_buffer().read_capacity(), 0);
        assert!(L4BufferSettings::default().read_capacity() > 0);
    }

    /// Pingora allocates the future that serves a request when the
    /// connection is accepted, and holds it while the connection sits idle.
    /// The proxy context lives inside that future unless it is boxed, which
    /// doubled what every idle connection held.
    #[tokio::test]
    async fn an_idle_connection_holds_no_request_context() {
        use pingora_core::apps::HttpServerApp;
        use pingora_core::protocols::http::ServerSession;
        use pingora_core::upstreams::peer::HttpPeer;
        use pingora_proxy::{ProxyHttp, Session};

        struct SameContext;
        #[async_trait]
        impl ProxyHttp for SameContext {
            type CTX = <crate::proxy::LoadBalancer as ProxyHttp>::CTX;
            fn new_ctx(&self) -> Self::CTX {
                unreachable!("the request future is measured, never polled")
            }
            async fn upstream_peer(
                &self,
                _: &mut Session,
                _: &mut Self::CTX,
            ) -> pingora_core::Result<Box<HttpPeer>> {
                unreachable!("the request future is measured, never polled")
            }
        }

        let conf = Arc::new(pingora_core::server::configuration::ServerConf::default());
        let proxy = Arc::new(pingora_proxy::http_proxy(&conf, SameContext));
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let session = ServerSession::new_http1(Box::new(std::io::Cursor::new(Vec::<u8>::new())));
        let request = proxy.process_new_http(session, &shutdown);

        let held = std::mem::size_of_val(&*request);
        assert!(
            held <= 8 * 1024,
            "an idle connection holds a {held}-byte request future; \
             a {}-byte context inline would add to it",
            std::mem::size_of::<crate::proxy::ProxyContext>()
        );
    }

    #[test]
    fn check_address_bindable_succeeds_on_free_port() {
        // Bind to an OS-assigned ephemeral port, then release it immediately so
        // the address is free again for the check itself to bind.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);

        let result = check_address_bindable(&addr, "TEMPS_ADDRESS");
        assert!(result.is_ok(), "expected free port to bind, got {result:?}");
    }

    #[test]
    fn bind_failure_message_explains_permission_denied_separately_from_port_taken() {
        // Can't reliably trigger a real EACCES portably (CI may run as root),
        // so exercise the pure message-selection logic directly instead of
        // going through an actual privileged bind.
        let message = bind_failure_message(
            "0.0.0.0:80",
            "TEMPS_ADDRESS",
            std::io::ErrorKind::PermissionDenied,
            &"permission denied (os error 13)",
        );
        assert!(
            message.contains("CAP_NET_BIND_SERVICE"),
            "permission-denied message should explain the capability fix: {message}"
        );
        assert!(
            message.contains("TEMPS_ADDRESS"),
            "permission-denied message should name the env var to reconfigure: {message}"
        );
        assert!(
            !message.contains("lsof"),
            "permission-denied message should not send the operator hunting for a process \
             that doesn't exist: {message}"
        );
    }

    #[test]
    fn check_address_bindable_fails_with_actionable_message_when_port_taken() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = held.local_addr().unwrap().to_string();
        let port = held.local_addr().unwrap().port();

        let result = check_address_bindable(&addr, "TEMPS_TLS_ADDRESS");

        let err = result.expect_err("expected bind conflict to be reported as an error");
        let message = err.to_string();
        assert!(
            message.contains(&addr),
            "error should name the conflicting address: {message}"
        );
        assert!(
            message.contains(&format!("lsof -iTCP:{port}")),
            "error should give an actionable command to find the offending process: {message}"
        );
        assert!(
            message.contains("TEMPS_TLS_ADDRESS"),
            "error should name the env var to reconfigure: {message}"
        );

        drop(held);
    }

    /// ADR-107 D3: a taken tunnel origin port (a worker agent on the same
    /// machine holds the default) moves the origin to the next free one;
    /// none free does not stop the proxy, the origin stays unbound.
    #[test]
    fn a_taken_tunnel_origin_port_moves_to_the_next_free_one() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = held.local_addr().unwrap();
        let free = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap()
        };
        let chosen = |candidates: &[std::net::SocketAddr]| {
            bind_tunnel_origin(candidates.iter().copied()).map(|(address, _)| address)
        };
        assert_eq!(chosen(&[taken, free]), Some(free));
        assert_eq!(chosen(&[taken]), None);
        drop(held);
        assert_eq!(chosen(&[taken, free]), Some(taken));
    }

    /// Two servers on one machine that start at the same moment: each holds
    /// the port it chose from then on, so no two choose the same one, however
    /// close together they are.
    #[test]
    fn proxies_that_start_at_the_same_moment_choose_different_ports() {
        const PROXIES: usize = 8;
        for _ in 0..50 {
            // More ports than proxies: another program may take one meanwhile.
            let candidates: Vec<std::net::SocketAddr> = {
                let free: Vec<_> = (0..2 * PROXIES)
                    .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
                    .collect();
                free.iter().map(|l| l.local_addr().unwrap()).collect()
            };
            let together = std::sync::Barrier::new(PROXIES);
            let held: Vec<_> = std::thread::scope(|scope| {
                let starting: Vec<_> = (0..PROXIES)
                    .map(|_| {
                        scope.spawn(|| {
                            together.wait();
                            bind_tunnel_origin(candidates.iter().copied())
                        })
                    })
                    .collect();
                starting
                    .into_iter()
                    .map(|proxy| proxy.join().unwrap().expect("a free port"))
                    .collect()
            });
            let ports: std::collections::HashSet<u16> =
                held.iter().map(|(address, _)| address.port()).collect();
            assert_eq!(ports.len(), PROXIES, "{held:?}");
        }
    }

    /// ADR-107 D3: the fallback never takes a port the proxy's own HTTP or
    /// TLS listener (or the console's) is configured on, wildcard included:
    /// they are bound after the choice, so they still look free.
    #[test]
    fn the_tunnel_origin_never_takes_the_proxy_listener_ports() {
        let candidates: Vec<std::net::SocketAddr> = (7480..=7485)
            .map(|port| std::net::SocketAddr::from(([127, 0, 0, 1], port)))
            .collect();
        let proxy_config = ProxyConfig {
            address: "0.0.0.0:7481".to_string(),
            tls_address: Some("127.0.0.1:7482".to_string()),
            console_address: "[::]:7483".to_string(),
            ..Default::default()
        };
        let ports: Vec<u16> = tunnel_origin_candidates_for(&proxy_config, candidates)
            .iter()
            .map(|address| address.port())
            .collect();
        assert_eq!(ports, vec![7480, 7484, 7485]);

        // The case reported: a worker agent holds the first port and the TLS
        // listener is configured on the next, still unbound. The origin skips
        // both.
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = held.local_addr().unwrap();
        let (tls, next) = {
            let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            (first.local_addr().unwrap(), second.local_addr().unwrap())
        };
        let proxy_config = ProxyConfig {
            tls_address: Some(tls.to_string()),
            ..Default::default()
        };
        assert_eq!(
            bind_tunnel_origin(tunnel_origin_candidates_for(
                &proxy_config,
                [taken, tls, next]
            ))
            .map(|(address, _)| address),
            Some(next)
        );
        drop(held);
    }

    #[test]
    fn preflight_check_listen_addresses_reports_tls_port_conflict() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let held_addr = held.local_addr().unwrap().to_string();

        let free_probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free_addr = free_probe.local_addr().unwrap().to_string();
        drop(free_probe);

        let proxy_config = ProxyConfig {
            address: free_addr,
            tls_address: Some(held_addr.clone()),
            ..Default::default()
        };

        let result = preflight_check_listen_addresses(&proxy_config);

        let message = result
            .expect_err("expected TLS address conflict to fail preflight")
            .to_string();
        assert!(message.contains(&held_addr));

        drop(held);
    }

    #[test]
    fn preflight_check_listen_addresses_rejects_identical_http_and_tls_addresses() {
        // Reproduces TEMPS_ADDRESS and TEMPS_TLS_ADDRESS accidentally set to
        // the same value. Pingora binds both listeners concurrently, so this
        // must fail even though each address is individually free -- a naive
        // "bind, then release, then bind the next one" check would let both
        // probes pass since neither overlaps with the other in time.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);

        let proxy_config = ProxyConfig {
            address: addr.clone(),
            tls_address: Some(addr.clone()),
            ..Default::default()
        };

        let result = preflight_check_listen_addresses(&proxy_config);

        let message = result
            .expect_err("expected identical HTTP/TLS addresses to be reported as a conflict")
            .to_string();
        assert!(
            message.contains(&addr),
            "error should name the conflicting address: {message}"
        );
    }
}

#[cfg(test)]
mod sni_cert_policy_tests {
    use super::*;

    fn table() -> CachedPeerTable {
        CachedPeerTable::new(Arc::new(sea_orm::DatabaseConnection::Disconnected))
    }

    #[test]
    fn status_page_hosts_never_get_on_demand_or_unverified_certificates() {
        let table = table();
        table.insert_status_page_host_for_test("status.example.com", Some("abc"));
        table.insert_status_page_host_for_test("pending.example.com", None);
        assert_eq!(
            sni_cert_policy(&table, "status.example.com"),
            SniCertPolicy::StatusPageServing
        );
        assert_eq!(
            sni_cert_policy(&table, "PENDING.example.com."),
            SniCertPolicy::StatusPageRefused
        );
        assert_eq!(
            sni_cert_policy(&table, "app.example.com"),
            SniCertPolicy::Default
        );
    }
}

#[cfg(test)]
mod tls_identity_tests;
#[cfg(test)]
mod tls_read_tests;
