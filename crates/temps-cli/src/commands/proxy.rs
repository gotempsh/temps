// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use clap::Args;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use temps_config::ServerConfig;
use temps_core::CookieCrypto;
use temps_database::DbConnection;
use temps_proxy::on_demand::{ContainerLifecycle, OnDemandError, OnDemandManager};
use temps_proxy::ProxyShutdownSignal;
use tracing::{debug, error, info, warn};

/// Outcome of comparing the running proxy binary version against the console
/// version recorded in settings (ADR-017 Phase 3). Pure/total — never panics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkewStatus {
    /// Proxy and console report the same version tag.
    Match,
    /// Versions differ — schema-skew risk during a rolling upgrade.
    Skew { proxy: String, console: String },
    /// Console version not recorded (absent/None/empty) — cannot compare.
    Unknown,
}

/// Compare the proxy's binary version against the console's recorded version.
///
/// Total function: `None` (or empty/whitespace-only) console → `Unknown`;
/// equal tags → `Match`; otherwise → `Skew`. Comparison is exact string
/// equality on the already-normalized tags produced by
/// [`crate::commands::upgrade::current_version_tag`] (both processes are the
/// same binary family, so the tag formats are identical). Surrounding
/// whitespace is trimmed defensively. No indexing, no unwrap, no parse —
/// arbitrary/garbage input cannot panic.
pub fn compare_versions(proxy: &str, console: Option<&str>) -> SkewStatus {
    match console {
        None => SkewStatus::Unknown,
        Some(console) => {
            let p = proxy.trim();
            let c = console.trim();
            if c.is_empty() {
                // Treat an empty recorded version as "not recorded" rather than
                // a skew, to avoid a false alarm if some path ever writes `""`.
                SkewStatus::Unknown
            } else if p == c {
                SkewStatus::Match
            } else {
                SkewStatus::Skew {
                    proxy: p.to_string(),
                    console: c.to_string(),
                }
            }
        }
    }
}

/// Shutdown signal implementation for Ctrl+C with resource cleanup and timeout.
///
/// Holds no database handle (ADR-134): this process's cleanup is the
/// temporary directory under its data directory, and the connection pool is
/// closed when the process exits. Every dependency a proxy component keeps is
/// one more place the control plane's credentials are reachable from.
struct CtrlCShutdownSignal {
    cleanup_timeout: Duration,
    data_dir: PathBuf,
}

impl CtrlCShutdownSignal {
    fn new(cleanup_timeout: Duration, data_dir: PathBuf) -> Self {
        Self {
            cleanup_timeout,
            data_dir,
        }
    }

    /// Perform cleanup operations with timeout
    async fn cleanup_resources(&self) {
        info!("Starting resource cleanup...");

        let cleanup_future = async {
            // File system cleanup
            self.cleanup_files().await;

            info!("Resource cleanup completed successfully");
        };

        // Apply timeout to cleanup operations
        match tokio::time::timeout(self.cleanup_timeout, cleanup_future).await {
            Ok(()) => {
                info!("All resources cleaned up within timeout");
            }
            Err(_) => {
                warn!(
                    "Cleanup timeout exceeded ({:?}), forcing shutdown",
                    self.cleanup_timeout
                );
            }
        }
    }

    async fn cleanup_files(&self) {
        debug!("Cleaning up temporary files...");

        // Flush log buffers
        // Note: In a real implementation, you'd have access to the subscriber handle to flush
        debug!("Log buffers flushed");

        // Clean up any temporary files in data directory
        let temp_dir = self.data_dir.join("temp");
        if temp_dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&temp_dir) {
                warn!("Failed to remove temp directory: {}", e);
            } else {
                debug!("Temporary files cleaned up");
            }
        }

        debug!("File cleanup completed");
    }
}

impl ProxyShutdownSignal for CtrlCShutdownSignal {
    fn wait_for_signal(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = temps_proxy::ProxyShutdownKind> + Send>>
    {
        let cleanup_timeout = self.cleanup_timeout;
        let data_dir = self.data_dir.clone();

        Box::pin(async move {
            if let Err(e) = tokio::signal::ctrl_c().await {
                // Without a handler there is no Ctrl+C to wait for. Never
                // resolve, so the proxy keeps serving instead of shutting
                // down; SIGINT then falls back to the default disposition.
                error!(
                    "Failed to listen for ctrl-c signal, graceful Ctrl+C shutdown disabled: {e}"
                );
                std::future::pending::<()>().await;
            }
            info!("Received Ctrl+C, initiating graceful shutdown...");

            // Create a new instance for cleanup since we moved into the async block
            let cleanup_handler = CtrlCShutdownSignal::new(cleanup_timeout, data_dir);
            cleanup_handler.cleanup_resources().await;

            info!("Graceful shutdown completed");
            // The standalone proxy hands nothing over: a self-update handoff
            // belongs to `temps serve --role=all`, which owns both halves of
            // the control plane (ADR-130, ADR-017).
            temps_proxy::ProxyShutdownKind::Fast
        })
    }
}

#[derive(Args)]
pub struct ProxyCommand {
    /// Address to bind the server to
    #[arg(long, default_value = "127.0.0.1:3000", env = "TEMPS_ADDRESS")]
    pub address: String,

    /// TLS address to bind the server to
    #[arg(long, env = "TEMPS_TLS_ADDRESS")]
    pub tls_address: Option<String>,

    /// Database connection URL. Prefer TEMPS_DATABASE_URL (or TEMPS_DATABASE_URL_FILE / the systemd credential temps_database_url): the flag form puts the password in the process command line
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,

    /// Data directory for storing configuration and runtime files
    #[arg(long, env = "TEMPS_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Console/Admin address (defaults to random port on localhost)
    #[arg(long, env = "TEMPS_CONSOLE_ADDRESS")]
    pub console_address: Option<String>,

    /// Address of the console's public-only listener: the value given to
    /// `temps serve --role=console --console-ingress-address`.
    ///
    /// With it, third-party callbacks (email tracking, provider webhooks)
    /// reach the console's public routes even from clients the admin gate
    /// denies, and the public ingress hostname is pinned to that listener.
    /// Without it this proxy keeps answering gate-denied requests with a 404.
    /// It must not be the `--console-address` listener, which serves more
    /// than the public callback routes.
    #[arg(long, env = "TEMPS_CONSOLE_INGRESS_ADDRESS")]
    pub console_ingress_address: Option<String>,

    /// Disable HTTP-to-HTTPS redirect (useful for local development without TLS)
    #[arg(long, env = "TEMPS_DISABLE_HTTPS_REDIRECT")]
    pub disable_https_redirect: bool,

    #[command(flatten)]
    pub data_keys: crate::key_providers::DataKeyArgs,
}

/// Builds the [`temps_core::ProjectIpGate`] a standalone proxy enforces with.
///
/// Called once at startup with the proxy's own database handle and the
/// runtime handle its background work may use. This exists because the
/// standalone proxy has no plugin registry — the mechanism every other
/// process uses to install a gate — but it *does* have the same database,
/// so there is no structural reason it must under-enforce. A binary that
/// knows how to build a gate (e.g. one with its own policy templates) passes
/// one here; `execute` passes none and gets the built-in per-project /
/// per-environment allow/deny list gate.
///
/// The runtime handle is part of the contract rather than an implementation
/// detail: pingora owns the process runtime once the proxy starts, so a gate
/// that refreshes in the background has to be given somewhere to run before
/// that happens.
pub type ProjectIpGateBuilder = Box<
    dyn FnOnce(Arc<DbConnection>, &tokio::runtime::Handle) -> Arc<dyn temps_core::ProjectIpGate>,
>;

/// Fallible startup factory for a standalone proxy's project IP gate.
///
/// Use this when the gate must hydrate before the proxy may accept traffic.
pub type FallibleProjectIpGateBuilder = Box<
    dyn FnOnce(
        Arc<DbConnection>,
        &tokio::runtime::Handle,
    ) -> anyhow::Result<Arc<dyn temps_core::ProjectIpGate>>,
>;

/// Startup factory for a standalone proxy's request policy snapshot. It may
/// hydrate from the database and start background refresh using the runtime.
pub type RequestPolicyGateBuilder = Box<
    dyn FnOnce(
        Arc<DbConnection>,
        &tokio::runtime::Handle,
    ) -> anyhow::Result<Arc<dyn temps_core::RequestPolicyGate>>,
>;

impl ProxyCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        self.execute_with_ip_gate(None)
    }

    /// `execute`, but with a caller-supplied project IP gate.
    pub fn execute_with_ip_gate(
        self,
        ip_gate_builder: Option<ProjectIpGateBuilder>,
    ) -> anyhow::Result<()> {
        self.execute_with_gates(
            ip_gate_builder.map(|build| {
                Box::new(move |db, handle: &tokio::runtime::Handle| Ok(build(db, handle)))
                    as FallibleProjectIpGateBuilder
            }),
            None,
        )
    }

    /// The configuration this proxy shares with the console. `--data-dir` is
    /// where the encryption key and the auth secret are, and
    /// `ServerConfig::new` looks for them in `TEMPS_DATA_DIR`, so the flag is
    /// bridged into it as `temps serve` does, before anything resolves the
    /// directory. Without that the proxy looked for the keys in `~/.temps`.
    fn server_config(&self, database_url: &str) -> anyhow::Result<ServerConfig> {
        if let Some(dir) = &self.data_dir {
            std::env::set_var("TEMPS_DATA_DIR", dir);
        }
        crate::server_secrets::checking_for_a_missing_key(
            database_url,
            std::time::Duration::ZERO,
            || {
                ServerConfig::new(
                    self.address.clone(),
                    database_url.to_string(),
                    self.tls_address.clone(),
                    self.console_address.clone(),
                )
            },
        )
    }

    pub fn execute_with_gates(
        self,
        ip_gate_builder: Option<FallibleProjectIpGateBuilder>,
        request_policy_gate_builder: Option<RequestPolicyGateBuilder>,
    ) -> anyhow::Result<()> {
        // The public-only listener is where requests the admin gate denies
        // are sent. Pointing it at the console listener would send them to
        // the full console instead (in dual-listener mode: to the
        // authenticated MCP endpoint), which is what the gate must prevent.
        let ingress = self
            .console_ingress_address
            .as_deref()
            .map(str::trim)
            .filter(|address| !address.is_empty());
        if ingress.is_some() && ingress == self.console_address.as_deref().map(str::trim) {
            anyhow::bail!(
                "--console-ingress-address must not be the same address as --console-address.\n\n\
                 It has to be the console's public-only listener: the value given to \
                 `temps serve --role=console --console-ingress-address`. Omit the flag if the \
                 console was started without one."
            );
        }

        // Only this process's own sources, as for `temps serve`.
        let database_url = crate::database_url_source::resolve_database_url(
            self.database_url.as_deref(),
            crate::database_url_source::UrlDiscovery::ThisProcess,
        )?
        .into_url();

        let runtime_context = Arc::new(temps_core::initialize_process_runtime_context()?.clone());
        if runtime_context.source() == temps_core::ExecutionEnvironmentSource::Legacy {
            warn!(
                legacy_variable = temps_core::LEGACY_DEPLOYMENT_MODE_VARIABLE,
                canonical_variable = temps_core::EXECUTION_ENVIRONMENT_VARIABLE,
                execution_environment = %runtime_context.execution_environment(),
                "Using deprecated execution-environment configuration; migrate to TEMPS_EXECUTION_ENV"
            );
        }

        let serve_config = Arc::new(self.server_config(&database_url)?);

        let cookie_crypto = Arc::new(temps_core::CookieCrypto::new(&serve_config.auth_secret)?);
        let mut server_keys = crate::key_providers::ServerKeys::new(
            "temps proxy",
            &serve_config.data_dir,
            self.data_keys,
        )?;
        let encryption_service = Arc::new(temps_core::EncryptionService::new(
            &serve_config.encryption_key,
        )?);

        info!(
            "Starting Temps proxy on {} and {}",
            self.address,
            self.tls_address
                .as_ref()
                .unwrap_or(&"no tls address".to_string())
        );

        debug!("Initializing database connection...");
        // Create tokio runtime for database connection since we need async for this
        let rt = tokio::runtime::Runtime::new()?;
        let db = rt.block_on(temps_schema::establish_connection(&database_url))?;
        // Before anything that refreshes a list or a database starts.
        rt.block_on(temps_config::private_server::publish_stored(&db))?;
        // Certificates and the gate's key can be sealed with a data key.
        let data_keys = temps_config::data_keys::DataKeys::new(
            db.clone(),
            encryption_service.clone(),
            rt.block_on(server_keys.build(&encryption_service))?,
        );
        rt.block_on(server_keys.open(&data_keys))?;
        rt.block_on(server_keys.audit(&crate::commands::recovery::audit_logger(db.clone())));
        rt.spawn(data_keys.keep_open());

        // Services are now available for use
        debug!("Cookie crypto and encryption services initialized");

        // Built before pingora takes over the process, on the runtime whose
        // worker threads keep driving whatever the gate spawns.
        let project_ip_gate = match ip_gate_builder {
            Some(build) => {
                let gate = build(db.clone(), rt.handle())?;
                debug!("proxy: enforcing project IP rules via a caller-supplied gate");
                gate
            }
            // OSS default: the built-in per-project / per-environment allow
            // and deny lists, hydrated before traffic is accepted.
            None => {
                temps_proxy::ip_access::ProjectIpAccessGate::start_blocking(db.clone(), rt.handle())
                    .map_err(|error| {
                        anyhow::anyhow!("Failed to initialize the proxy project IP gate: {error}")
                    })? as Arc<dyn temps_core::ProjectIpGate>
            }
        };
        let request_policy_gate = match request_policy_gate_builder {
            Some(build) => build(db.clone(), rt.handle())?,
            None => Arc::new(temps_core::OpenRequestPolicyGate)
                as Arc<dyn temps_core::RequestPolicyGate>,
        };

        // Start proxy server
        self.start_proxy_server(
            db,
            project_ip_gate,
            request_policy_gate,
            self.address.clone(),
            self.tls_address.clone(),
            self.console_address.clone(),
            cookie_crypto,
            encryption_service,
            serve_config.clone(),
            runtime_context,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_proxy_server(
        &self,
        db: Arc<DbConnection>,
        project_ip_gate: Arc<dyn temps_core::ProjectIpGate>,
        request_policy_gate: Arc<dyn temps_core::RequestPolicyGate>,
        address: String,
        tls_address: Option<String>,
        console_address: Option<String>,
        cookie_crypto: Arc<CookieCrypto>,
        encryption_service: Arc<temps_core::EncryptionService>,
        config: Arc<ServerConfig>,
        runtime_context: Arc<temps_core::RuntimeContext>,
    ) -> anyhow::Result<()> {
        let data_dir = config.data_dir.clone();
        let console_address = console_address
            .ok_or_else(|| anyhow::anyhow!("Console address is required for proxy server"))?;

        // Create tokio runtime to fetch preview_domain from config service
        let rt = tokio::runtime::Runtime::new()?;

        // Fetch settings once: needed for `preview_domain`, ADR-017 version-skew
        // detection, and the ADR-018 on-demand TLS decision.
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(temps_config::ServerConfig::new(
                address.clone(),
                config.database_url.clone(),
                tls_address.clone(),
                Some(console_address.clone()),
            )?),
            db.clone(),
        ));
        // Applies a saved setting that this process reads from process-wide
        // values (the private server setting, TLS verification, the trusted
        // networks) at once instead of at the next poll. `config_service`
        // stays on this stack while Pingora serves, which keeps it running.
        rt.block_on(async { config_service.start_settings_listener() });
        let settings = rt.block_on(async {
            match config_service.get_settings().await {
                Ok(settings) => {
                    // ADR-017 Phase 3: version-skew detection. The console records
                    // its binary version on startup; warn if this proxy's binary
                    // differs (during a rolling upgrade the proxy may read tables a
                    // newer console has already migrated — schema-skew risk).
                    // Best-effort: this only logs and never aborts startup.
                    let proxy_version = crate::commands::upgrade::current_version_tag();
                    match compare_versions(&proxy_version, settings.console_version.as_deref()) {
                        SkewStatus::Match => {
                            info!(
                                proxy_version = %proxy_version,
                                "Version check: proxy and console both on {}",
                                proxy_version
                            );
                        }
                        SkewStatus::Skew { proxy, console } => {
                            warn!(
                                proxy_version = %proxy,
                                console_version = %console,
                                "VERSION SKEW: this proxy ({}) differs from the console ({}). \
                                 During a rolling upgrade the proxy may read tables a newer \
                                 console has already migrated — schema-skew risk. Upgrade the \
                                 proxy to match the console.",
                                proxy, console
                            );
                        }
                        SkewStatus::Unknown => {
                            debug!(
                                proxy_version = %proxy_version,
                                "Version check: console version not recorded yet; \
                                 skipping skew detection (proxy on {})",
                                proxy_version
                            );
                        }
                    }
                    Ok::<Option<temps_config::AppSettings>, anyhow::Error>(Some(settings))
                }
                Err(e) => {
                    warn!("Failed to fetch settings: {}, using defaults (preview_domain 'localhost', on-demand TLS disabled)", e);
                    Ok(None)
                }
            }
        })?;

        let preview_domain = Some(
            settings
                .as_ref()
                .map(|s| s.preview_domain.clone())
                .unwrap_or_else(|| "localhost".to_string()),
        );
        // Started whatever the cluster DNS setting says, so turning it on
        // later needs no restart; the handlers authenticate every node.
        let internal_dns_sync_address = match rt
            .block_on(temps_dns::start_proxy_dns_sync_service(db.clone()))
        {
            Ok(address) => Some(address.to_string()),
            Err(error) => {
                warn!(error = %error, "Proxy DNS sync service is unavailable; HTTP proxy startup will continue");
                None
            }
        };
        // Follows the setting on every pass. Node 0's network policy
        // enforcer runs in the console process, so this resolver has no
        // policy view and answers every source as unrestricted; restricted
        // workloads are still held to their rules by the datapath.
        super::serve::proxy::spawn_control_plane_dns_bootstrap_with_docker_discovery(
            rt.handle(),
            db.clone(),
            data_dir.join("dns"),
            Arc::new(std::sync::RwLock::new(None)),
            None,
            config_service.clone(),
            // ADR-104: split mode is not served. The console process deploys
            // the containers and never points them at this resolver.
            None,
            // The standalone proxy hands nothing over (ADR-130): a handoff
            // belongs to `temps serve --role=all`, which owns both halves.
            temps_core::HandoffGates::standalone(),
        );

        info!(
            "Starting proxy server with preview_domain: {:?}",
            preview_domain
        );

        // Create job queue for route table update notifications
        let (queue, _keep_alive_receiver): (Arc<dyn temps_core::JobQueue>, _) =
            temps_queue::BroadcastQueueService::create_job_queue_arc_with_receiver(1000);

        // Initialize route table with listener (preview_domain loaded from settings)
        let route_table = Arc::new(temps_proxy::CachedPeerTable::new_with_runtime_context(
            db.clone(),
            runtime_context.clone(),
        ));
        // Split topology (ADR-017): `temps serve` answers the workers'
        // route-sync polls and is the only writer of `route_generation`, the
        // generation the deployment completion gate waits for every worker to
        // ACK. This process reloads the same routes but its reload count is
        // unrelated to the one workers see, so it must never write that row.
        route_table.set_route_generation_role(temps_routes::RouteGenerationRole::Local);
        // Report which route changes this process has applied, so a drain or
        // deploy in the console process stops a retired replica only once
        // this proxy no longer routes to it, and a missed route NOTIFY is
        // recovered within seconds. Built before the first route load so
        // that load is counted; started below. Kept alive on the stack: its
        // Drop stops the loop.
        let route_ack = temps_routes::proxy_route_ack::ProxyRouteAck::new(
            route_table.clone(),
            db.clone(),
            gethostname::gethostname().to_string_lossy().into_owned(),
        );

        // Split topology (ADR-017): this process never runs the Traefik label
        // discovery watcher — `temps serve` owns the single writer per Docker
        // daemon — but it IS the reader that serves the adopted routes, so it
        // needs the same network scoping. Reading the same environment as the
        // console process is what keeps "discovery is off" meaning the same
        // thing on both sides; a proxy that ignored this would keep serving
        // rows the console had already stopped maintaining.
        {
            let discovery_config =
                temps_deployer::traefik_discovery::TraefikDiscoveryConfig::from_env("temps");
            route_table.set_traefik_discovery_network(
                discovery_config
                    .enabled
                    .then(|| discovery_config.network.clone()),
            );
        }

        // ADR-018 on-demand TLS: build the certificate manager when enabled in
        // settings. Constructed after the route table exists (the gate's
        // cert-eligible route check reads it). `None` (the default, or when the
        // feature can't be safely enabled) keeps the TLS callback's existing
        // fail-fast behavior with no on-demand issuance — zero behavior change.
        let on_demand_cert_manager = match settings.as_ref() {
            Some(settings) => rt.block_on(
                crate::commands::serve::on_demand_cert::build_on_demand_cert_manager(
                    settings,
                    db.clone(),
                    encryption_service.clone(),
                    route_table.clone(),
                ),
            ),
            None => None,
        };

        let proxy_config = temps_proxy::ProxyConfig {
            address,
            console_address,
            console_ingress_address: self
                .console_ingress_address
                .clone()
                .filter(|address| !address.is_empty()),
            internal_dns_sync_address,
            tls_address,
            preview_domain,
            disable_https_redirect: self.disable_https_redirect,
            on_demand_cert_manager,
            // The console is a separate process in split topology; this
            // proxy cannot observe its startup, so console-bound failures
            // keep the generic unavailable page.
            console_startup: None,
            // The console process samples the host (`temps serve --role=console`).
            host_metrics: false,
            // The console is another process and runs no connector here
            // (ADR-107 D2), so nothing is bound for a tunnel.
            tunnel_origin: None,
            // Private addresses on the control plane are served by the
            // single-process `temps serve` only (ADR-115 D7).
            private_ingress: None,
            // Nothing in this process waits for it: the self-updater runs in
            // the console process.
            listeners_bound: None,
            // The standalone proxy binds its own listeners: the self-update
            // handoff is a `temps serve --role=all` path (ADR-130).
            graceful_upgrade: None,
        };
        let listener = Arc::new(temps_routes::RouteTableListener::new(
            route_table.clone(),
            config.database_url.clone(),
            queue.clone(),
        ));

        // ── On-demand / scale-to-zero (ADR-017 Phase 2) ──
        //
        // In the split topology the proxy process — NOT the console — owns the
        // OnDemandManager: it watches request activity on the hot path, sleeps
        // idle containers, and wakes them on the first request. Containers run on
        // the proxy's host, so it talks to the local Docker socket directly.
        //
        // Best-effort: if Docker is unavailable, on-demand is disabled and the
        // proxy still serves everything else. The manager and the sleeping
        // callback MUST be wired before `start_listening()` below, so the
        // listener's initial load populates sleeping domains and on-demand
        // configs on the very first pass (mirroring `temps serve`).
        //
        // Cross-process wake correctness: `do_wake` publishes ForceRouteReload on
        // this process's queue AND fires raw PG `NOTIFY route_table_changes`. In
        // split mode the deploy/wake state lives in the DB; this proxy's own
        // RouteTableListener (started below) observes the NOTIFY, reloads the
        // table, and the sleeping callback calls `notify_route_reloaded()`. The
        // wake caller's `wait_for_route_reload` then unblocks — and the bounded
        // re-resolve loop is the correctness guarantee if the signal is missed.
        let docker = rt.block_on(async {
            let docker = bollard::Docker::connect_with_defaults()
                .map_err(|e| anyhow::anyhow!("Docker connect failed: {}", e))?;
            docker
                .ping()
                .await
                .map_err(|e| anyhow::anyhow!("Docker ping failed: {}", e))?;
            Ok::<_, anyhow::Error>(docker)
        });
        let containers = crate::commands::serve::proxy::optional_docker_feature(
            docker,
            "on-demand scale-to-zero wake for this proxy",
        )
        .map(|docker| {
            let docker_runtime = temps_deployer::docker::DockerRuntime::new(
                Arc::new(docker),
                true,
                "temps".to_string(),
            );
            Arc::new(
                crate::commands::serve::proxy::ContainerLifecycleAdapter::new(
                    Arc::new(docker_runtime) as Arc<dyn temps_deployer::ContainerDeployer>,
                    runtime_context.clone(),
                ),
            ) as Arc<dyn ContainerLifecycle>
        });
        let on_demand_manager = on_demand_manager_for(
            settings.as_ref(),
            containers,
            db.clone(),
            config_service.clone(),
            queue.clone(),
        );

        // Register the sleeping-domain callback on the route table BEFORE the
        // listener's initial load, so sleeping domains + on-demand configs are
        // populated on the first pass and `notify_route_reloaded()` fires after
        // every subsequent reload (this is what `wait_for_route_reload` waits on
        // after a wake). Mirrors the wiring in `temps serve`.
        if let Some(ref on_demand_manager) = on_demand_manager {
            register_on_demand_sleeping_callback(&route_table, Arc::clone(on_demand_manager));

            // Background idle sweep: stops idle containers via the local Docker
            // socket. Only this process runs it in split mode — the console does
            // not instantiate an OnDemandManager.
            on_demand_manager
                .start_sweep_task(Duration::from_secs(60))
                .map_err(|e| anyhow::anyhow!("Failed to spawn on-demand idle sweep thread: {e}"))?;
        }

        // Start route table listener
        // Keep `listener` itself alive on the stack — only pass a clone into
        // start_listening(). RouteTableListener's Drop aborts its background
        // recv task, so consuming the only Arc reference here would abort the
        // task the instant this block_on call returns: the "Started listening"
        // log would fire, but the loop would never actually process a single
        // NOTIFY. Mirrors the pattern already used for `project_listener` below
        // and for `route_table_listener` in `serve/mod.rs`.
        info!("Starting route table listener...");
        let listener_clone = listener.clone();
        rt.block_on(async move { listener_clone.start_listening().await })?;

        // Start project change listener
        // Keep the listener alive on the stack so its Drop doesn't abort the background task
        info!("Starting project change listener...");
        let project_listener = temps_routes::ProjectChangeListener::new(
            config.database_url.clone(),
            route_table.clone(),
            queue.clone(),
        );
        rt.block_on(async {
            if let Err(e) = project_listener.start_listening().await {
                tracing::error!("Project change listener failed: {}", e);
            }
        });

        // Start the in-process route reload subscriber. Reloads the route table
        // on Job::ForceRouteReload published over the shared queue.
        //
        // NOTE: In this standalone `temps proxy` command the deploy pipeline
        // runs in a *separate* control-plane process with its own queue, so
        // ForceRouteReload events never reach this subscriber — the PG
        // LISTEN/NOTIFY path (ProjectChangeListener / RouteTableListener above)
        // remains the route-reload mechanism here. The deterministic in-process
        // path only applies to the single-binary `temps serve` mode where the
        // control plane and proxy share one queue. We still wire the subscriber
        // for consistency and so it works if this process ever also runs the
        // deploy pipeline. Kept alive on the stack so its Drop doesn't abort the task.
        info!("Starting route reload subscriber...");
        let route_reload_subscriber =
            temps_routes::RouteReloadSubscriber::new(route_table.clone(), queue.clone());
        // start() calls tokio::spawn, so it must run inside the runtime context.
        rt.block_on(async { route_reload_subscriber.start() });
        // start() calls tokio::spawn, so it must run inside the runtime context.
        rt.block_on(async { route_ack.start() });

        // Wire the admin gate from boot-time config (env vars take precedence,
        // else the `settings` DB row). This 404s requests to admin/management
        // routes that fall outside the allowlist before they ever reach the
        // console listener — the same network-layer enforcement `temps serve`
        // gives the in-process proxy. We only need the resolved handle here, not
        // the full `AdminGateService` (which exists to back the console's
        // persist API). `new` fails CLOSED on a DB error, so a broken settings
        // row refuses to boot rather than opening the gate.
        //
        // Live admin-gate edits made through the console's API swap only the
        // console's in-process handle, so this separate process subscribes to
        // the Postgres `settings_change` channel and reloads the allowlist
        // itself. Without that, this proxy would enforce its boot-time config
        // forever: a newly saved allowlist would go unenforced here, and a
        // cleared one would keep 404ing hosts that should now fall through to
        // the console.
        let admin_gate_handle = match rt.block_on(
            crate::commands::serve::admin_gate_service::AdminGateService::new(
                db.clone(),
                &config.admin_allowed_ips,
                &config.admin_allowed_hosts,
                config.admin_trust_forwarded_for,
            ),
        ) {
            Ok((service, handle)) => {
                // `start_settings_listener` calls `tokio::spawn`, so it must run
                // inside the runtime context. `rt` lives on this stack for the
                // duration of the blocking Pingora server below, which is what
                // keeps the task alive (same pattern as the route listeners).
                let service = Arc::new(service);
                let database_url = config.database_url.clone();
                rt.block_on(async { service.start_settings_listener(database_url) });
                Some(handle)
            }
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "Failed to initialize admin gate: {}. Refusing to start the proxy with \
                     an unresolved gate. Fix the `settings` row or set TEMPS_ADMIN_ALLOWED_IPS / \
                     TEMPS_ADMIN_ALLOWED_HOSTS.",
                    e
                ));
            }
        };

        let shutdown_signal = Box::new(CtrlCShutdownSignal::new(
            Duration::from_secs(30),
            data_dir.clone(),
        )) as Box<dyn ProxyShutdownSignal>;
        let stateless_instance_id =
            rt.block_on(temps_config::stateless_instance_id(db.as_ref()))?;
        let stateless_storage = temps_file_store::s3_config::resolve_stateless_storage_for(
            stateless_instance_id.as_deref(),
        )
        .map_err(|error| {
            anyhow::anyhow!("❌ Stateless storage configuration is invalid\n\n{error}")
        })?;

        let settings_retention: Arc<dyn temps_core::RetentionResolver> =
            rt.block_on(temps_config::settings_retention_resolver(Arc::new(
                temps_config::ConfigService::new(config.clone(), db.clone()),
            )));

        match temps_proxy::setup_proxy_server(
            db,
            proxy_config,
            cookie_crypto,
            encryption_service,
            route_table,
            shutdown_signal,
            config.clone(),
            stateless_storage,
            on_demand_manager, // wired in split mode (ADR-017 Phase 2); None if Docker unavailable
            admin_gate_handle,
            // This standalone `temps proxy` process never loads a console or
            // its plugins — there is nothing here to register an alternative
            // resolver, so proxy-log rows follow `observability_retention.
            // proxy_logs_days`, refreshed in the background on `rt`.
            settings_retention,
            // Supplied by the caller when the embedding binary knows how to
            // build one; the built-in per-project / per-environment allow and
            // deny list gate otherwise, which is what the plain `temps proxy`
            // entrypoint gets.
            project_ip_gate,
            request_policy_gate,
        ) {
            Ok(_) => {
                info!("Proxy server exited");
                Ok(())
            }
            Err(e) => {
                error!("Failed to start proxy server: {}", e);
                Err(anyhow::anyhow!("Failed to start proxy server: {}", e))
            }
        }
    }
}

/// The on-demand manager of a standalone proxy, or `None` when it has no Docker
/// to reach `containers` through.
///
/// The console's profile decides whether this machine runs application
/// containers at all (ADR-134). It is asked before every wake and sleep
/// ([`ProfileGatedLifecycle`]): the console may restart with another one while
/// this process keeps running. The manager is built under `control-plane` too,
/// because a static site has no container and still has to wake.
fn on_demand_manager_for(
    settings: Option<&temps_config::AppSettings>,
    containers: Option<Arc<dyn ContainerLifecycle>>,
    db: Arc<DbConnection>,
    config_service: Arc<temps_config::ConfigService>,
    queue: Arc<dyn temps_core::JobQueue>,
) -> Option<Arc<OnDemandManager>> {
    if let Some(settings) = settings {
        match settings.serve_profile.as_deref() {
            None => warn!(
                "The console has not recorded its serve profile, so this proxy wakes and sleeps \
                 application containers on this machine as before. Restart `temps serve` on this \
                 version to record it"
            ),
            Some(temps_core::PROFILE_CONTROL_PLANE) => info!(
                "The console runs with --profile control-plane: this proxy starts and stops no \
                 application container here"
            ),
            Some(_) => {}
        }
    }
    let inner = containers?;
    Some(Arc::new(OnDemandManager::new(
        db,
        Arc::new(ProfileGatedLifecycle {
            inner,
            config_service,
        }) as Arc<dyn ContainerLifecycle>,
        queue,
        // Standalone proxy on the control-plane host: locally deployed
        // containers carry node_id=NULL (treated as local); remote-worker
        // containers are skipped. Same semantics as `temps serve`. See issue
        // #126.
        None,
    )))
}

/// The local containers of a standalone proxy, left alone while the console's
/// stored profile takes no workloads (ADR-134). A profile that cannot be read
/// refuses too: it may be `control-plane`. A profile that was never recorded
/// does not: no console that records one has started, so waking and sleeping
/// go on as they did before it.
struct ProfileGatedLifecycle {
    inner: Arc<dyn ContainerLifecycle>,
    config_service: Arc<temps_config::ConfigService>,
}

#[async_trait]
impl ContainerLifecycle for ProfileGatedLifecycle {
    async fn ensure_local_workloads(&self) -> Result<(), OnDemandError> {
        // Uncached: a wake or a sleep is rare, and a profile change must hold
        // from the next one.
        let reason = match self.config_service.get_settings_uncached().await {
            Ok(settings) => match settings.serve_profile.as_deref() {
                // No console of this version has started yet: wake and sleep
                // as before it. Startup warned once.
                None | Some(temps_core::PROFILE_FULL) => {
                    return self.inner.ensure_local_workloads().await
                }
                Some(profile) => format!("the console runs with --profile {profile}"),
            },
            Err(error) => format!("the console's profile could not be read: {error}"),
        };
        Err(OnDemandError::LocalWorkloadsRefused { reason })
    }

    async fn start_container(&self, container_id: &str) -> Result<(), OnDemandError> {
        self.inner.start_container(container_id).await
    }

    async fn stop_container(&self, container_id: &str) -> Result<(), OnDemandError> {
        self.inner.stop_container(container_id).await
    }

    async fn is_container_healthy(&self, container_id: &str) -> Result<bool, OnDemandError> {
        self.inner.is_container_healthy(container_id).await
    }
}

/// Build the on-demand sleeping-domain callback for the standalone proxy's
/// [`OnDemandManager`].
///
/// On every route-table load the callback rebuilds the manager's sleeping-domain
/// index and on-demand config set from the freshly loaded routes, then fires
/// `notify_route_reloaded()` to release any request parked in the wake path
/// (`wait_for_route_reload`). This is the split-mode equivalent of the wiring in
/// `temps serve`. Split out from registration so the closure can be unit-tested
/// directly, without standing up a Pingora server or firing it through a real
/// route-table load.
fn build_on_demand_sleeping_callback(
    manager: Arc<OnDemandManager>,
) -> temps_routes::route_table::OnSleepingCallback {
    Arc::new(move |entries, on_demand_configs| {
        manager.replace_sleeping_domains(entries.into_iter().map(|entry| {
            (
                entry.domain,
                temps_proxy::on_demand::SleepingEnvironmentInfo {
                    environment_id: entry.environment_id,
                    project_id: entry.project_id,
                    deployment_id: entry.deployment_id,
                    wake_timeout_seconds: entry.wake_timeout_seconds,
                },
            )
        }));
        for config in on_demand_configs {
            manager.register_on_demand_environment(
                config.environment_id,
                config.idle_timeout_seconds,
                config.wake_timeout_seconds,
            );
        }
        manager.notify_route_reloaded();
    })
}

/// Install the on-demand sleeping-domain callback on `route_table`. Must be
/// registered BEFORE the route-table listener's first load so the initial load
/// populates on-demand state.
fn register_on_demand_sleeping_callback(
    route_table: &Arc<temps_proxy::CachedPeerTable>,
    manager: Arc<OnDemandManager>,
) {
    route_table.set_on_sleeping_callback(build_on_demand_sleeping_callback(manager));
}

#[cfg(test)]
mod on_demand_callback_tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_routes::route_table::{OnDemandConfigEntry, SleepingEnvironmentEntry};

    /// A `ContainerLifecycle` that does nothing — these tests exercise the
    /// callback's bookkeeping (registering sleeping domains + configs), not
    /// container I/O, so the lifecycle is never actually called.
    struct NoopLifecycle;

    #[async_trait]
    impl ContainerLifecycle for NoopLifecycle {
        async fn start_container(&self, _id: &str) -> Result<(), OnDemandError> {
            Ok(())
        }
        async fn stop_container(&self, _id: &str) -> Result<(), OnDemandError> {
            Ok(())
        }
        async fn is_container_healthy(&self, _id: &str) -> Result<bool, OnDemandError> {
            Ok(true)
        }
    }

    fn test_manager() -> Arc<OnDemandManager> {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let (queue, _rx): (Arc<dyn temps_core::JobQueue>, _) =
            temps_queue::BroadcastQueueService::create_job_queue_arc_with_receiver(16);
        Arc::new(OnDemandManager::new(
            db,
            Arc::new(NoopLifecycle) as Arc<dyn ContainerLifecycle>,
            queue,
            None,
        ))
    }

    fn config_service(db: MockDatabase) -> Arc<temps_config::ConfigService> {
        let config = temps_config::ServerConfig::new(
            "127.0.0.1:0".to_string(),
            "postgres://temps@localhost/temps".to_string(),
            None,
            Some("127.0.0.1:0".to_string()),
        )
        .expect("server config");
        Arc::new(temps_config::ConfigService::new(
            Arc::new(config),
            Arc::new(db.into_connection()),
        ))
    }

    fn gated(db: MockDatabase) -> ProfileGatedLifecycle {
        ProfileGatedLifecycle {
            inner: Arc::new(NoopLifecycle),
            config_service: config_service(db),
        }
    }

    fn settings_row(serve_profile: Option<&str>) -> temps_entities::settings::Model {
        temps_entities::settings::Model {
            id: 1,
            data: serde_json::json!({ "serve_profile": serve_profile }),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// The console may restart with another profile while this proxy runs, so
    /// each wake and sleep follows the stored one.
    #[tokio::test]
    async fn local_containers_follow_the_profile_the_console_stored_last() {
        let gate = gated(
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results(vec![
                vec![settings_row(Some("full"))],
                vec![settings_row(Some("control-plane"))],
                vec![settings_row(Some("something-newer"))],
            ]),
        );
        gate.ensure_local_workloads()
            .await
            .expect("full runs workloads here");
        for expected in ["control-plane", "something-newer"] {
            match gate.ensure_local_workloads().await {
                Err(OnDemandError::LocalWorkloadsRefused { reason }) => {
                    assert!(reason.contains(expected), "{reason}");
                }
                other => panic!("expected a refusal naming '{expected}', got {other:?}"),
            }
        }
    }

    /// Upgrading the proxy before the console must not cost an install its
    /// on-demand wake: no console has recorded a profile yet.
    #[tokio::test]
    async fn a_profile_never_recorded_keeps_waking_local_containers() {
        let gate = gated(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![settings_row(None)]]),
        );
        gate.ensure_local_workloads()
            .await
            .expect("wakes and sleeps as before the profile was recorded");
    }

    #[tokio::test]
    async fn an_unreadable_profile_refuses_local_containers() {
        let gate = gated(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors(vec![sea_orm::DbErr::Custom("connection reset".to_string())]),
        );
        assert!(matches!(
            gate.ensure_local_workloads().await,
            Err(OnDemandError::LocalWorkloadsRefused { .. })
        ));
    }

    fn sleeping_static_site() -> temps_entities::environments::Model {
        temps_entities::environments::Model {
            id: 1,
            name: "production".to_string(),
            slug: "production".to_string(),
            subdomain: "site".to_string(),
            last_deployment: None,
            host: String::new(),
            upstreams: temps_entities::upstream_config::UpstreamList::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            project_id: 7,
            current_deployment_id: Some(100),
            branch: None,
            deleted_at: None,
            deployment_config: None,
            is_preview: false,
            protected: false,
            sleeping: true,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: Default::default(),
            force_https: None,
            last_activity_at: None,
            ingress_mode: Default::default(),
            egress_recording: false,
            credential_delivery: Default::default(),
            workload_mode: Default::default(),
        }
    }

    /// A proxy that starts while the console already records `control-plane`
    /// still builds its on-demand manager: nothing else clears the sleeping
    /// flag of a static site, which has no container to start.
    #[tokio::test]
    async fn a_proxy_started_under_control_plane_still_wakes_a_static_site() {
        let no_containers = Vec::<temps_entities::deployment_containers::Model>::new;
        let changed = sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Read once to see that no container is involved, once to wake.
                .append_query_results(vec![vec![sleeping_static_site()]])
                .append_query_results(vec![no_containers()])
                .append_query_results(vec![vec![sleeping_static_site()]])
                .append_query_results(vec![no_containers()])
                .append_exec_results(vec![changed.clone(), changed])
                .into_connection(),
        );
        let (queue, _rx): (Arc<dyn temps_core::JobQueue>, _) =
            temps_queue::BroadcastQueueService::create_job_queue_arc_with_receiver(16);
        let settings = temps_config::AppSettings {
            serve_profile: Some(temps_core::PROFILE_CONTROL_PLANE.to_string()),
            ..Default::default()
        };

        let manager = on_demand_manager_for(
            Some(&settings),
            Some(Arc::new(NoopLifecycle)),
            db.clone(),
            config_service(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(vec![vec![settings_row(Some("control-plane"))]]),
            ),
            queue,
        )
        .expect("a proxy with Docker has an on-demand manager under every profile");
        manager
            .wake_environment(1, 1)
            .await
            .expect("a static site wakes without a container");

        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("manager dropped, leaving one DB reference")
            .into_transaction_log();
        assert!(
            format!("{log:?}").contains("SET sleeping = false"),
            "{log:?}"
        );
    }

    fn sleeping_entry(domain: &str, env_id: i32) -> SleepingEnvironmentEntry {
        SleepingEnvironmentEntry {
            domain: domain.to_string(),
            environment_id: env_id,
            project_id: 7,
            deployment_id: 100 + env_id,
            wake_timeout_seconds: 45,
        }
    }

    #[test]
    fn callback_registers_sleeping_domains_for_wake_lookup() {
        // This is the heart of split-mode wake-on-request: after a route load,
        // the proxy must be able to map an incoming hostname to a sleeping
        // environment so the request hot path can wake it.
        let manager = test_manager();
        let callback = build_on_demand_sleeping_callback(manager.clone());

        callback(
            vec![sleeping_entry("app.example.com", 1)],
            vec![OnDemandConfigEntry {
                environment_id: 1,
                idle_timeout_seconds: 300,
                wake_timeout_seconds: 45,
            }],
        );

        let found = manager
            .get_sleeping_environment("app.example.com")
            .expect("registered sleeping domain must be resolvable");
        assert_eq!(found.environment_id, 1);
        assert_eq!(found.project_id, 7);
        assert_eq!(found.deployment_id, 101);
        assert_eq!(found.wake_timeout_seconds, 45);

        // A domain that was never registered must not resolve.
        assert!(manager
            .get_sleeping_environment("unknown.example.com")
            .is_none());
    }

    #[test]
    fn callback_clears_stale_sleeping_domains_on_reload() {
        // Each load rebuilds the index from scratch: an environment that woke up
        // (and so is absent from the next load's sleeping set) must no longer be
        // resolvable as sleeping, or the proxy would try to wake an already-awake
        // env on the next request.
        let manager = test_manager();
        let callback = build_on_demand_sleeping_callback(manager.clone());

        // First load: two sleeping envs.
        callback(
            vec![
                sleeping_entry("a.example.com", 1),
                sleeping_entry("b.example.com", 2),
            ],
            vec![],
        );
        assert!(manager.get_sleeping_environment("a.example.com").is_some());
        assert!(manager.get_sleeping_environment("b.example.com").is_some());

        // Second load: only `b` is still sleeping (`a` woke up). `a` must be gone.
        callback(vec![sleeping_entry("b.example.com", 2)], vec![]);
        assert!(
            manager.get_sleeping_environment("a.example.com").is_none(),
            "a domain absent from the latest load must be cleared"
        );
        assert!(manager.get_sleeping_environment("b.example.com").is_some());
    }
}

#[cfg(test)]
mod data_dir_tests {
    /// Set in the re-executed test binary: the `--data-dir` to pass.
    const CHILD_DATA_DIR: &str = "TEMPS_TEST_PROXY_DATA_DIR";

    /// Not a test of its own: the process
    /// [`the_encryption_key_is_read_from_the_data_dir_flag`] starts, because
    /// resolving the data directory changes the process environment.
    #[test]
    fn data_dir_flag_process() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            proxy: super::ProxyCommand,
        }

        let Ok(data_dir) = std::env::var(CHILD_DATA_DIR) else {
            return;
        };
        let cli = TestCli::parse_from(["temps", "--data-dir", &data_dir]);
        let config = cli
            .proxy
            .server_config("postgres://127.0.0.1:1/temps")
            .expect("server config");
        println!("data_dir={}", config.data_dir.display());
        println!("encryption_key={}", config.encryption_key);
    }

    #[test]
    fn the_encryption_key_is_read_from_the_data_dir_flag() {
        let data_dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        std::fs::write(data_dir.path().join("encryption_key"), key).unwrap();
        std::fs::write(data_dir.path().join("auth_secret"), key).unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::proxy::data_dir_tests::data_dir_flag_process",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", home.path())
            .env(CHILD_DATA_DIR, data_dir.path())
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);

        assert!(output.status.success(), "{output:?}");
        assert!(
            printed.contains(&format!("data_dir={}", data_dir.path().display())),
            "{printed}"
        );
        assert!(
            printed.contains(&format!("encryption_key={key}")),
            "{printed}"
        );
        assert_eq!(
            std::fs::read_dir(home.path()).unwrap().count(),
            0,
            "no keys may be created in the home directory"
        );
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    /// The standalone proxy's shutdown path is built from the data directory
    /// alone: it takes and keeps no database handle (ADR-134), and its
    /// cleanup removes its own temporary directory and nothing beside it.
    #[tokio::test]
    async fn shutdown_cleanup_is_built_from_the_data_directory_alone() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let temp = dir.path().join("temp");
        std::fs::create_dir_all(temp.join("upload")).expect("create temp");
        std::fs::write(temp.join("upload").join("part"), b"partial").expect("write temp file");
        let kept = dir.path().join("dns");
        std::fs::create_dir_all(&kept).expect("create a sibling directory");
        std::fs::write(kept.join("snapshot.json"), b"{}").expect("write a sibling file");

        let signal = CtrlCShutdownSignal::new(Duration::from_secs(5), dir.path().to_path_buf());
        signal.cleanup_resources().await;

        assert!(!temp.exists(), "the temporary directory is removed");
        assert!(
            kept.join("snapshot.json").exists(),
            "nothing else in the data directory is touched"
        );
    }

    #[tokio::test]
    async fn shutdown_cleanup_without_a_temporary_directory_does_nothing() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let signal = CtrlCShutdownSignal::new(Duration::from_secs(5), dir.path().to_path_buf());
        signal.cleanup_resources().await;
        assert!(dir.path().exists());
    }
}

#[cfg(test)]
mod skew_tests {
    use super::{compare_versions, SkewStatus};

    #[test]
    fn test_compare_versions_match() {
        assert_eq!(
            compare_versions("v0.1.0", Some("v0.1.0")),
            SkewStatus::Match
        );
    }

    #[test]
    fn test_compare_versions_skew() {
        assert_eq!(
            compare_versions("v0.1.0", Some("v0.2.0")),
            SkewStatus::Skew {
                proxy: "v0.1.0".into(),
                console: "v0.2.0".into()
            }
        );
    }

    #[test]
    fn test_compare_versions_absent_is_unknown() {
        assert_eq!(compare_versions("v0.1.0", None), SkewStatus::Unknown);
    }

    #[test]
    fn test_compare_versions_empty_console_is_unknown() {
        assert_eq!(compare_versions("v0.1.0", Some("")), SkewStatus::Unknown);
        assert_eq!(compare_versions("v0.1.0", Some("   ")), SkewStatus::Unknown);
    }

    #[test]
    fn test_compare_versions_trims_whitespace_match() {
        assert_eq!(
            compare_versions("v0.1.0", Some(" v0.1.0 ")),
            SkewStatus::Match
        );
    }

    #[test]
    fn test_compare_versions_garbage_does_not_panic() {
        // Total: arbitrary bytes must not panic, must classify as Skew/Match.
        assert_eq!(
            compare_versions("????", Some("v0.1.0")),
            SkewStatus::Skew {
                proxy: "????".into(),
                console: "v0.1.0".into()
            }
        );
        assert_eq!(compare_versions("", Some("")), SkewStatus::Unknown);
    }
}

#[cfg(test)]
mod gate_builder_contract_tests {
    use super::{FallibleProjectIpGateBuilder, ProjectIpGateBuilder, ProxyCommand};
    use std::sync::Arc;

    #[test]
    fn legacy_ip_gate_entrypoint_remains_infallible() {
        let _: fn(ProxyCommand, Option<ProjectIpGateBuilder>) -> anyhow::Result<()> =
            ProxyCommand::execute_with_ip_gate;
        let _: ProjectIpGateBuilder =
            Box::new(|_, _| Arc::new(temps_core::OpenIpGate) as Arc<dyn temps_core::ProjectIpGate>);
    }

    #[test]
    fn hydrated_ip_gate_builder_accepts_startup_failure() {
        let _: FallibleProjectIpGateBuilder =
            Box::new(|_, _| Err(anyhow::anyhow!("snapshot hydration failed")));
    }
}
