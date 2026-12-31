// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use temps_config::ServerConfig;
use temps_core::CookieCrypto;
use temps_database::DbConnection;
use temps_deployer::ContainerDeployer;
use temps_proxy::on_demand::{ContainerLifecycle, OnDemandError, OnDemandManager};
use temps_proxy::ProxyShutdownSignal;
use tracing::{info, warn};

use super::shutdown::ServeShutdownSignal;

#[derive(Debug, thiserror::Error)]
enum ProxyDnsBootstrapError {
    #[error("Cannot prepare the app network for proxy DNS: {0}")]
    Network(#[from] temps_deployer::DeployerError),
    #[error("Cannot start proxy DNS: app-network gateway is unavailable")]
    MissingGateway,
    #[error("Proxy DNS resolver failed to start on {0}:53")]
    Resolver(std::net::IpAddr),
    #[error("Cannot discover Docker for proxy DNS: {0}")]
    Docker(#[from] bollard::errors::Error),
    #[error("Cannot publish proxy DNS readiness: shared resolver slot is poisoned")]
    PoisonedSlot,
    #[error("Proxy DNS app-network preparation timed out after 10 seconds")]
    NetworkTimeout,
}

const DNS_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const DNS_MAX_RETRY_INTERVAL: Duration = Duration::from_secs(300);

/// Delay before the next reconciliation after `failures` consecutive
/// failures: the healthy cadence doubled per failure, up to five minutes.
/// It never stops: a resolver that could not bind at boot (port 53 taken, the
/// app network not created yet) must come back once the cause is gone, not
/// stay off until the next restart while cluster DNS reads as enabled.
fn dns_retry_delay(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    DNS_RETRY_INTERVAL
        .saturating_mul(1u32 << doublings)
        .min(DNS_MAX_RETRY_INTERVAL)
}

fn publish_dns_gateway(
    slot: &temps_dns::OverlayDnsSlot,
    gateway: Option<std::net::IpAddr>,
) -> Result<(), ProxyDnsBootstrapError> {
    *slot
        .write()
        .map_err(|_| ProxyDnsBootstrapError::PoisonedSlot)? = gateway;
    Ok(())
}

/// Whether cluster DNS is on, given this pass's settings read and the
/// state the previous pass acted on. A failed read keeps the previous
/// state: a database hiccup must neither start nor tear down the resolver.
fn cluster_dns_wanted(read: Option<bool>, previous: bool) -> bool {
    read.unwrap_or(previous)
}

/// Why no resolver can run on this host, after looking up the app network's
/// gateway: a gateway found is probed, while a failed lookup (Docker briefly
/// unreachable) says nothing about where the gateway lives, so the previous
/// answer stands rather than turning an unsupported host into an outage.
fn unsupported_after_lookup<E>(
    lookup: &Result<std::net::IpAddr, E>,
    previous: Option<&str>,
    probe: impl FnOnce(std::net::IpAddr) -> Option<String>,
) -> Option<String> {
    match lookup {
        Ok(gateway) => probe(*gateway),
        Err(_) => previous.map(str::to_string),
    }
}

/// Whether node 0 may report now. While enabled, not before the first
/// attempt to start the resolver: until then nothing is known, and a report
/// would say "not running" (an outage) on every start, even on a host that
/// cannot run one.
fn cluster_dns_reportable(enabled: bool, attempted: bool) -> bool {
    !enabled || attempted
}

/// What node 0's report may describe on this pass: while cluster DNS is off,
/// nothing it ran, even on the pass that stops it. That report is the one the
/// gate then holds for an interval, so it must already say it stopped.
fn reported_services<R, P>(
    enabled: bool,
    resolver: Option<R>,
    routing: Option<P>,
) -> (Option<R>, Option<P>) {
    if enabled {
        (resolver, routing)
    } else {
        (None, None)
    }
}

/// How long until the next pass. A failing Docker lookup on a host known not
/// to run the resolver still backs off, but never past the report interval:
/// node 0 must keep reporting it unsupported, or its stored report goes stale
/// and the console reads it as not reporting.
fn next_pass_delay(failures: u32, unsupported: bool) -> Duration {
    match failures {
        0 => DNS_RETRY_INTERVAL,
        failures if unsupported => dns_retry_delay(failures).min(temps_dns::CP_REPORT_INTERVAL),
        failures => dns_retry_delay(failures),
    }
}

/// What the control plane needs to serve `*.temps.local` HTTP calls to its
/// own containers next to its resolver (ADR-104): the route table it serves
/// from and where the routes snapshot is kept. `None` in a standalone
/// `temps proxy`, whose console process deploys the containers and so never
/// points them at this process's resolver.
pub(crate) struct LocalRouting {
    pub peer_table: Arc<temps_proxy::CachedPeerTable>,
    pub data_dir: std::path::PathBuf,
    /// Where the deployment DNS publisher points the names when no worker
    /// can serve them: the gateway, only while the internal proxy serves its
    /// port 80 (ADR-104 D3). Never set while it does not, so a call to a
    /// name cannot reach whatever else holds that port.
    pub names_slot: temps_dns::OverlayDnsSlot,
    /// The addresses this process's public proxy listens on (`--address`,
    /// `--tls-address`), so internal routing never takes the gateway's port
    /// 80 from it (issue #2251).
    pub public_addresses: Vec<String>,
}

/// Where this `temps serve` process stands in a self-update socket handoff
/// (ADR-130), as the proxy half needs it.
///
/// One value rather than two parameters because the two halves are only ever
/// correct together: a successor that received the sockets must also be the
/// one that hands them on, and a predecessor must name the same socket the
/// successor is waiting at.
pub struct ProxyHandoff {
    /// Firing it makes Pingora send its listening sockets to the successor
    /// and drain. Stays pending on a process that cannot hand over.
    pub hand_over_public_listeners: temps_core::ReleaseSignal,
    /// Set in both halves of a handoff; `None` on every ordinary start.
    pub graceful_upgrade: Option<temps_proxy::GracefulUpgrade>,
    /// This process's gates, for the listeners the proxy half owns besides
    /// 80/443: container DNS on the bridge and the internal proxy on the same
    /// gateway.
    pub gates: temps_core::HandoffGates,
    /// When this process exits, shared with the console and the updater.
    pub(crate) exit: super::exit_signal::ExitSignal,
}

/// Reload the route table once, so the deployment DNS publisher runs and
/// points the names at the gateway now served, or withdraws them (ADR-104
/// D3). In the background: a reload reads the database and must not delay
/// the resolver loop.
fn republish_names(
    peer_table: &Arc<temps_proxy::CachedPeerTable>,
    served: Option<std::net::IpAddr>,
) {
    let peer_table = peer_table.clone();
    tokio::spawn(async move {
        if let Err(error) = peer_table.load_routes().await {
            warn!(
                error = %error,
                served_gateway = ?served,
                "Could not reload routes after the control plane's DNS gateway changed; internal names follow on the next route reload"
            );
        }
    });
}

/// Runs the control-plane cluster resolver while cluster DNS is enabled.
///
/// The setting is read on every pass, so turning it on or off in the
/// console takes effect within one pass, without restarting `temps serve`.
/// While it is off the resolver is stopped and the slot is empty, and new
/// containers keep Docker's embedded DNS.
#[allow(
    clippy::too_many_arguments,
    reason = "each input is a distinct process-wide handle the loop owns; a struct would only rename them"
)]
pub(crate) fn spawn_control_plane_dns_bootstrap(
    runtime: &tokio::runtime::Handle,
    db: Arc<DbConnection>,
    docker: Arc<bollard::Docker>,
    snapshot_dir: std::path::PathBuf,
    overlay_dns_slot: temps_dns::OverlayDnsSlot,
    dns_policy: Option<temps_dns::DnsPolicySlot>,
    config_service: Arc<temps_config::ConfigService>,
    local_routing: Option<LocalRouting>,
    gates: temps_core::HandoffGates,
) {
    // ADR-130: port 53 on the container bridge and the internal proxy on the
    // same gateway can only be held by one process. A successor waits for its
    // predecessor to give them up; a predecessor gives them up in order, and
    // reports that it has, when an update hands over.
    let release = gates.stop.clone();
    runtime.spawn(super::self_update::handoff::gated(
        &gates,
        "container DNS and internal routing",
        async move {
        let routing_docker = (*docker).clone();
        // ADR-104: the internal proxy that answers the names this resolver
        // gives local containers, on the same gateway, while it serves.
        let mut routing: Option<super::internal_routing::ControlPlaneRouting> = None;
        // The gateway the names were last published for, so they are
        // republished only when it changes.
        let mut published: Option<std::net::IpAddr> = None;
        let docker_runtime = temps_deployer::docker::DockerRuntime::new(
            docker,
            true,
            temps_core::NETWORK_NAME.to_string(),
        );
        let mut active: Option<temps_dns::ControlPlaneResolver> = None;
        let mut reachability = temps_deployer::resolver_reachability::ResolverReachability::new();
        let mut failures = 0u32;
        let mut enabled = false;
        // ADR-095: node 0 reports its resolver through the same store the
        // console reads, from this process, which owns the resolver.
        let mut reporter = {
            let store = temps_proxy::service::metrics_sampler::build_metrics_store(
                &config_service,
                &config_service.get_server_config(),
                db.clone(),
            )
            .await;
            temps_dns::ControlPlaneDnsReporter::new(Arc::new(
                temps_dns::DnsObservabilityService::new(db.clone(), store),
            ))
        };
        let mut last_error: Option<String> = None;
        // Why no resolver can run on this host at all (Docker in a VM, or on
        // another host), reported instead of an outage.
        let mut unsupported: Option<String> = None;
        // Whether the resolver was tried since cluster DNS was last enabled.
        let mut attempted = false;
        loop {
            if release.is_fired() {
                // Give them up in the order a successor can take them: the
                // internal proxy first (its gateway is the resolver's), then
                // the resolver itself, then say nothing is served here.
                if let Some(running) = routing.take() {
                    running.stop().await;
                }
                if let Some(resolver) = active.take() {
                    resolver.shutdown().await;
                }
                let _ = publish_dns_gateway(&overlay_dns_slot, None);
                if published.take().is_some() {
                    if let Some(local) = local_routing.as_ref() {
                        let _ = publish_dns_gateway(&local.names_slot, None);
                    }
                }
                info!(
                    "Released the container DNS resolver and the internal proxy for the new \
                     version"
                );
                return;
            }
            let read = match config_service.get_settings().await {
                Ok(settings) => Some(settings.cluster_dns.enabled),
                Err(error) => {
                    warn!(
                        error = %error,
                        cluster_dns_enabled = enabled,
                        "Could not read the cluster DNS setting; keeping the control-plane resolver as it is"
                    );
                    None
                }
            };
            let wanted = cluster_dns_wanted(read, enabled);
            if wanted != enabled {
                info!(
                    cluster_dns_enabled = wanted,
                    "Cluster DNS setting changed; {} the control-plane resolver",
                    if wanted { "starting" } else { "stopping" }
                );
                enabled = wanted;
                reporter.expire();
            }
            if !enabled {
                last_error = None;
                unsupported = None;
                attempted = false;
            }
            if cluster_dns_reportable(enabled, attempted) {
                let (resolver, routing_report) = reported_services(
                    enabled,
                    active.as_ref(),
                    routing
                        .as_ref()
                        .and_then(|_| super::internal_routing::ControlPlaneRouting::report()),
                );
                reporter
                    .maybe_report(
                        resolver,
                        last_error.as_deref(),
                        unsupported.as_deref(),
                        routing_report,
                    )
                    .await;
            }
            if !enabled {
                if let Err(error) = publish_dns_gateway(&overlay_dns_slot, None) {
                    warn!(error = %error, "Could not clear the cluster DNS slot");
                }
                if let Some(running) = routing.take() {
                    running.stop().await;
                }
                if let Some(resolver) = active.take() {
                    resolver.shutdown().await;
                }
                if published.take().is_some() {
                    if let Some(local) = local_routing.as_ref() {
                        let _ = publish_dns_gateway(&local.names_slot, None);
                        republish_names(&local.peer_table, None);
                    }
                }
                failures = 0;
                tokio::time::sleep(DNS_RETRY_INTERVAL).await;
                continue;
            }
            // Only cancellable Docker operations are timed out. Once DNS has
            // bound port 53, its handle must be explicitly shut down.
            let gateway = tokio::time::timeout(Duration::from_secs(10), async {
                docker_runtime.ensure_network_exists().await?;
                docker_runtime
                    .inspect_app_network_gateway()
                    .await
                    .ok_or(ProxyDnsBootstrapError::MissingGateway)
            })
            .await
            .unwrap_or(Err(ProxyDnsBootstrapError::NetworkTimeout));

            let now_unsupported = unsupported_after_lookup(
                &gateway,
                unsupported.as_deref(),
                temps_dns::control_plane_resolver_unsupported,
            );
            if now_unsupported != unsupported {
                match &now_unsupported {
                    Some(reason) => warn!(
                        reason = %reason,
                        "Cluster DNS cannot run on this control plane; containers here keep Docker's embedded DNS"
                    ),
                    None if unsupported.is_some() => info!(
                        "The app network's gateway is now an address of this machine; starting the control-plane resolver"
                    ),
                    None => {}
                }
                unsupported = now_unsupported;
                reporter.expire();
            }
            let served = gateway
                .as_ref()
                .ok()
                .copied()
                .filter(|_| unsupported.is_none());
            let attempt = match gateway {
                // Not an outage: it fails the same way on every attempt, so
                // nothing is started and nothing is retried as a failure.
                Ok(_) if unsupported.is_some() => {
                    if let Some(resolver) = active.take() {
                        resolver.shutdown().await;
                    }
                    publish_dns_gateway(&overlay_dns_slot, None)
                }
                Ok(gateway) => {
                    let healthy = if active.as_ref().is_some_and(|resolver| resolver.gateway() == gateway) {
                        temps_dns::probe_control_plane_resolver(std::net::SocketAddr::new(gateway, 53)).await
                    } else {
                        false
                    };
                    if healthy {
                        publish_dns_gateway(&overlay_dns_slot, Some(gateway))
                    } else {
                        let cleared = publish_dns_gateway(&overlay_dns_slot, None);
                        if let Some(resolver) = active.take() {
                            resolver.shutdown().await;
                        }
                        match cleared {
                            Err(error) => Err(error),
                            Ok(()) => match temps_dns::start_control_plane_resolver(
                                db.clone(), gateway, snapshot_dir.clone(), dns_policy.clone(),
                                Some(reporter.observer()),
                                // Names point here only while the internal
                                // proxy serves (ADR-104 D3); the feeder
                                // follows that slot on every pass.
                                local_routing.as_ref().map(|local| local.names_slot.clone()),
                            ).await {
                                Some(resolver) => {
                                    active = Some(resolver);
                                    publish_dns_gateway(&overlay_dns_slot, Some(gateway))
                                }
                                None => Err(ProxyDnsBootstrapError::Resolver(gateway)),
                            }
                        }
                    }
                }
                Err(error) => Err(error),
            };
            last_error = attempt.as_ref().err().map(ToString::to_string);
            attempted = true;
            let now_served = attempt.as_ref().ok().and(served);
            // The proxy follows the resolver: same gateway, and only while it
            // answers there (ADR-104 D1). With workers too (D6): the names
            // this resolver gives local containers point here, because a
            // worker's proxy identifies callers through its own Docker and
            // would refuse a container of this host. Its redirect is in a
            // table of its own, so an agent on this host keeps its rule.
            let route_on = now_served;
            let names_on = route_on.filter(|gateway| {
                routing.as_ref().is_some_and(|running| running.gateway() == *gateway)
                    && temps_node_agent::internal_routing::current_status().is_some_and(|status| {
                        status.listening && status.address.ip() == *gateway
                    })
            });
            if routing.as_ref().map(|r| r.gateway()) != route_on {
                if let Some(running) = routing.take() {
                    running.stop().await;
                }
                if let (Some(gateway), Some(local)) = (route_on, local_routing.as_ref()) {
                    routing = Some(super::internal_routing::ControlPlaneRouting::start(
                        gateway,
                        local.peer_table.clone(),
                        db.clone(),
                        routing_docker.clone(),
                        &local.data_dir,
                        super::internal_routing::direct_fallback(gateway, &local.public_addresses),
                    ));
                }
            }
            if published != names_on {
                published = names_on;
                if let Some(local) = local_routing.as_ref() {
                    if let Err(error) = publish_dns_gateway(&local.names_slot, names_on) {
                        warn!(error = %error, "Could not update the control plane's internal names slot");
                    }
                    republish_names(&local.peer_table, names_on);
                }
            }
            match attempt {
                Ok(()) => {
                    failures = 0;
                    // The readiness probe above arrives on loopback; this keeps
                    // the path from the app bridge open through the host
                    // firewall and verifies it from a container, which is what
                    // containers actually depend on.
                    if let Some(gateway) = now_served {
                        reachability.reconcile(&docker_runtime, gateway).await;
                    }
                }
                Err(error) => {
                    let _ = publish_dns_gateway(&overlay_dns_slot, None);
                    if let Some(resolver) = active.take() {
                        resolver.shutdown().await;
                    }
                    failures = failures.saturating_add(1);
                    warn!(
                        error = %error,
                        attempts = failures,
                        retry_in_secs = next_pass_delay(failures, unsupported.is_some()).as_secs(),
                        "Proxy cluster DNS reconciliation failed; containers keep Docker's embedded DNS until it recovers"
                    );
                }
            }
            tokio::select! {
                () = tokio::time::sleep(next_pass_delay(failures, unsupported.is_some())) => {}
                // Woken rather than waited out: a pass can be minutes away,
                // and the handoff is holding the rest of the platform.
                () = release.wait() => {}
            }
        }
        },
    ));
}

#[allow(
    clippy::too_many_arguments,
    reason = "forwards its sibling's arguments unchanged; a struct would only rename them"
)]
pub(crate) fn spawn_control_plane_dns_bootstrap_with_docker_discovery(
    runtime: &tokio::runtime::Handle,
    db: Arc<DbConnection>,
    snapshot_dir: std::path::PathBuf,
    overlay_dns_slot: temps_dns::OverlayDnsSlot,
    dns_policy: Option<temps_dns::DnsPolicySlot>,
    config_service: Arc<temps_config::ConfigService>,
    local_routing: Option<LocalRouting>,
    gates: temps_core::HandoffGates,
) {
    let runtime_handle = runtime.clone();
    runtime.spawn(async move {
        let mut attempt = 0u32;
        loop {
            // A host without Docker must not warn about it while cluster
            // DNS is off and nothing needs the resolver.
            let enabled = config_service
                .get_settings()
                .await
                .is_ok_and(|settings| settings.cluster_dns.enabled);
            if !enabled {
                tokio::time::sleep(DNS_RETRY_INTERVAL).await;
                continue;
            }
            attempt = attempt.saturating_add(1);
            let docker = tokio::time::timeout(Duration::from_secs(5), async {
                let docker = bollard::Docker::connect_with_defaults()?;
                docker.ping().await?;
                Ok::<_, ProxyDnsBootstrapError>(Arc::new(docker))
            })
            .await;
            match docker {
                Ok(Ok(docker)) => {
                    spawn_control_plane_dns_bootstrap(
                        &runtime_handle,
                        db,
                        docker,
                        snapshot_dir,
                        overlay_dns_slot,
                        dns_policy,
                        config_service,
                        local_routing,
                        gates,
                    );
                    return;
                }
                Ok(Err(error)) => warn!(error = %error, attempt, "Proxy cluster DNS Docker discovery failed; retrying"),
                Err(_) => warn!(attempt, "Proxy cluster DNS Docker discovery timed out; retrying"),
            }
            tokio::time::sleep(dns_retry_delay(attempt)).await;
        }
    });
}

/// Keep HTTP serving available when optional Docker-backed features cannot be
/// initialized. Both combined and split proxy composition roots use this gate,
/// so an unavailable socket cannot accidentally become a startup failure in
/// one mode only.
pub(crate) fn optional_docker_feature<T>(
    result: anyhow::Result<T>,
    disabled_features: &str,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            warn!(
                "Docker not available — {} will be disabled: {}",
                disabled_features, error
            );
            None
        }
    }
}

/// Adapter bridging `temps_deployer::ContainerDeployer` to `temps_proxy::on_demand::ContainerLifecycle`.
pub(crate) struct ContainerLifecycleAdapter {
    deployer: Arc<dyn ContainerDeployer>,
    runtime_context: Arc<temps_core::RuntimeContext>,
}

impl ContainerLifecycleAdapter {
    pub fn new(
        deployer: Arc<dyn ContainerDeployer>,
        runtime_context: Arc<temps_core::RuntimeContext>,
    ) -> Self {
        Self {
            deployer,
            runtime_context,
        }
    }
}

#[async_trait]
impl ContainerLifecycle for ContainerLifecycleAdapter {
    async fn start_container(&self, container_id: &str) -> Result<(), OnDemandError> {
        self.deployer
            .start_container(container_id)
            .await
            .map_err(|e| OnDemandError::ContainerOperation {
                container_id: container_id.to_string(),
                reason: e.to_string(),
            })
    }

    async fn stop_container(&self, container_id: &str) -> Result<(), OnDemandError> {
        self.deployer
            .stop_container(container_id)
            .await
            .map_err(|e| OnDemandError::ContainerOperation {
                container_id: container_id.to_string(),
                reason: e.to_string(),
            })
    }

    /// Report a container ready only once its application is actually answering
    /// HTTP — not merely once Docker reports `Running`.
    ///
    /// A `Running` container whose process hasn't yet bound its port would, on a
    /// scale-to-zero wake, get a request proxied to it before it can serve,
    /// producing a spurious upstream-connect 503 on the first request. The
    /// readiness probe lives in `temps_deployer::readiness`; it issues an HTTP
    /// GET (Docker `Running` + a real HTTP response) rather than a bare TCP
    /// connect — a TCP connect is defeated by Docker's userland proxy, which
    /// accepts the connection before the app inside has bound its port (so a
    /// TCP handshake would falsely report "ready"). See that module for details.
    ///
    /// `do_wake` runs its own outer poll loop, so this is a single-shot check:
    /// `Ok(false)` means "not ready yet, keep polling". A container in a
    /// terminal state (`Exited`/`Dead`) is reported not-healthy here too — the
    /// wake loop's own timeout then surfaces the failure.
    async fn is_container_healthy(&self, container_id: &str) -> Result<bool, OnDemandError> {
        use temps_deployer::readiness::{check_accepting_requests, ReadinessCheck};

        // 2s per-request timeout matches the historical inline probe.
        let check = check_accepting_requests(
            &self.deployer,
            container_id,
            Duration::from_secs(2),
            self.runtime_context.as_ref(),
        )
        .await
        .map_err(|e| OnDemandError::ContainerOperation {
            container_id: container_id.to_string(),
            reason: e.to_string(),
        })?;

        Ok(matches!(check, ReadinessCheck::Ready))
    }
}

/// Initialize and start the proxy server
#[allow(clippy::too_many_arguments)]
pub fn start_proxy_server(
    db: Arc<DbConnection>,
    address: String,
    tls_address: Option<String>,
    cookie_crypto: Arc<CookieCrypto>,
    encryption_service: Arc<temps_core::EncryptionService>,
    database_url: String,
    route_table: Arc<temps_proxy::CachedPeerTable>,
    config: Arc<ServerConfig>,
    disable_https_redirect: bool,
    on_demand_manager: Option<Arc<OnDemandManager>>,
    admin_gate: Option<temps_core::admin_gate::AdminGateHandle>,
    retention_resolver: Arc<dyn temps_core::RetentionResolver>,
    project_ip_gate: Arc<dyn temps_core::ProjectIpGate>,
    request_policy_gate: Arc<dyn temps_core::RequestPolicyGate>,
    overlay_dns_slot: temps_dns::OverlayDnsSlot,
    internal_names_slot: temps_dns::OverlayDnsSlot,
    dns_policy: Option<temps_dns::DnsPolicySlot>,
    docker: Option<Arc<bollard::Docker>>,
    local_workloads_enabled: bool,
    console_startup: Arc<temps_core::console_startup::ConsoleStartupState>,
    tunnel_origin: Option<Arc<temps_core::tunnel_origin::ControlPlaneTunnelOrigin>>,
    private_ingress: Option<Arc<temps_core::private_ingress::ControlPlanePrivateIngress>>,
    listeners_bound: temps_proxy::fatal_service::ListenersBound,
    handoff: ProxyHandoff,
) -> anyhow::Result<()> {
    let handoff_gates = handoff.gates.clone();
    let console_address = config.console_address.clone();
    let console_ingress_address = config.public_surface_address().map(str::to_string);
    // Runtime for the startup settings fetch AND, when ADR-018 on-demand TLS is
    // enabled, the long-lived home of `OnDemandCertManager`'s issuance consumer
    // (`OnDemandCertManager::new` calls `tokio::spawn` on whatever runtime is
    // current). It therefore has to outlive this fetch and it has to stay
    // multi-threaded: on a `current_thread` runtime, a thread parked by Pingora
    // would leave the consumer unpolled and silently break issuance.
    //
    // `Runtime::new()` sizes itself to the host (one worker per core), which on
    // a big box means ~24 idle worker threads costing ~100 kB of anonymous RSS
    // each for a runtime whose entire steady-state workload is one consumer
    // task draining a bounded channel. Two workers keep the "a blocked thread
    // can't stall the consumer" property at a fixed cost.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("temps-proxy-ctl")
        .enable_all()
        .build()?;

    // Fetch settings once: we need `preview_domain` for routing AND the full
    // `AppSettings` to decide whether to wire ADR-018 on-demand TLS.
    let (settings, config_service) = rt.block_on(async {
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(temps_config::ServerConfig::new(
                address.clone(),
                database_url.clone(),
                tls_address.clone(),
                Some(console_address.clone()),
            )?),
            db.clone(),
        ));

        let settings = match config_service.get_settings().await {
            Ok(settings) => Some(settings),
            Err(e) => {
                warn!(
                    "Failed to fetch settings: {}, using defaults (preview_domain 'localhost', \
                     on-demand TLS disabled)",
                    e
                );
                None
            }
        };
        Ok::<_, anyhow::Error>((settings, config_service))
    })?;

    let preview_domain = Some(
        settings
            .as_ref()
            .map(|s| s.preview_domain.clone())
            .unwrap_or_else(|| "localhost".to_string()),
    );
    // Started whatever the cluster DNS setting says, so turning it on later
    // needs no restart: the relay only forwards the two node DNS paths, and
    // their handlers authenticate the node before reading anything.
    let internal_dns_sync_address = match rt
        .block_on(temps_dns::start_proxy_dns_sync_service(db.clone()))
    {
        Ok(address) => Some(address.to_string()),
        Err(error) => {
            warn!(error = %error, "Proxy DNS sync service is unavailable; HTTP proxy startup will continue");
            None
        }
    };
    // The resolver loop follows the setting itself; see
    // `spawn_control_plane_dns_bootstrap`.
    // ADR-104: this process deploys the local containers and owns the route
    // table, so it also answers their `*.temps.local` calls.
    let local_routing = || LocalRouting {
        peer_table: route_table.clone(),
        data_dir: config.data_dir.clone(),
        names_slot: internal_names_slot.clone(),
        public_addresses: std::iter::once(address.clone())
            .chain(tls_address.clone())
            .collect(),
    };
    if let Some(docker) = docker {
        spawn_control_plane_dns_bootstrap(
            rt.handle(),
            db.clone(),
            docker,
            config.data_dir.join("dns"),
            overlay_dns_slot.clone(),
            dns_policy.clone(),
            config_service.clone(),
            Some(local_routing()),
            handoff_gates.clone(),
        );
    } else if local_workloads_enabled {
        spawn_control_plane_dns_bootstrap_with_docker_discovery(
            rt.handle(),
            db.clone(),
            config.data_dir.join("dns"),
            overlay_dns_slot.clone(),
            dns_policy.clone(),
            config_service.clone(),
            Some(local_routing()),
            handoff_gates,
        );
    }

    // ADR-018 on-demand TLS: build the certificate manager when enabled in
    // settings. `None` (the default, or when the feature can't be safely
    // enabled) keeps the TLS callback's existing fail-fast behavior with no
    // on-demand issuance — zero behavior change.
    let on_demand_cert_manager = match settings.as_ref() {
        Some(settings) => rt.block_on(super::on_demand_cert::build_on_demand_cert_manager(
            settings,
            db.clone(),
            encryption_service.clone(),
            route_table.clone(),
        )),
        None => None,
    };

    // ADR-018 eager cert pre-provisioning: wire the on-demand cert manager into
    // the route table so every `load_routes()` call — triggered by new
    // deployments — immediately enqueues TLS issuance for each cert-eligible
    // hostname. The existing gate checks (dedup, backoff, rate-limit, zone) inside
    // `try_enqueue` make this idempotent: only genuinely new or retryable hosts
    // produce issuance jobs. This eliminates the `ERR_TLS_HANDSHAKE` on the first
    // request to a freshly-deployed app.
    if let Some(ref cert_manager) = on_demand_cert_manager {
        let cert_manager_for_callback = cert_manager.clone();
        route_table.set_on_cert_eligible_callback(std::sync::Arc::new(
            move |hostnames: Vec<String>| {
                let cert_manager = cert_manager_for_callback.clone();
                Box::pin(async move {
                    log_pre_provision(
                        &cert_manager.pre_provision(&hostnames).await,
                        "for new/updated routes",
                    );
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            },
        ));

        // One-time immediate pass for cert-eligible routes already in the table
        // (populated by the initial load that runs before this code executes).
        let initial_hosts = route_table.cert_eligible_hosts();
        let summary = rt.block_on(cert_manager.pre_provision(&initial_hosts));
        log_pre_provision(&summary, "for existing routes at startup");
    }

    let proxy_config = temps_proxy::ProxyConfig {
        address,
        console_address,
        console_ingress_address,
        internal_dns_sync_address,
        tls_address,
        preview_domain,
        disable_https_redirect,
        on_demand_cert_manager,
        console_startup: Some(console_startup),
        // Console and proxy share this process, so it samples the host too.
        host_metrics: true,
        // ADR-107 D3: the loopback listener connectors on node 0 forward to.
        tunnel_origin,
        // ADR-115 D3: node 0's private addresses, once consented.
        private_ingress,
        // Read by the self-updater (issue #2251).
        listeners_bound: Some(listeners_bound),
        // ADR-130: set only in a successor, which takes these listeners from
        // the process that still holds them instead of binding its own.
        graceful_upgrade: handoff.graceful_upgrade,
    };

    info!(
        "Starting proxy server with preview_domain: {:?}",
        proxy_config.preview_domain
    );

    if disable_https_redirect {
        warn!("HTTPS redirect is disabled - HTTP requests will NOT be redirected to HTTPS");
    }

    let shutdown_signal = Box::new(ServeShutdownSignal::new(
        Duration::from_secs(30),
        db.clone(),
        config.data_dir.clone(),
        handoff.hand_over_public_listeners,
        handoff.gates.drain.clone(),
        handoff.exit,
    )) as Box<dyn ProxyShutdownSignal>;
    let stateless_instance_id = rt.block_on(temps_config::stateless_instance_id(db.as_ref()))?;
    let stateless_storage = temps_file_store::s3_config::resolve_stateless_storage_for(
        stateless_instance_id.as_deref(),
    )
    .map_err(|error| anyhow::anyhow!("❌ Stateless storage configuration is invalid\n\n{error}"))?;

    match temps_proxy::setup_proxy_server(
        db,
        proxy_config,
        cookie_crypto,
        encryption_service,
        route_table,
        shutdown_signal,
        config.clone(),
        stateless_storage,
        on_demand_manager,
        admin_gate,
        retention_resolver,
        project_ip_gate,
        request_policy_gate,
    ) {
        Ok(_) => {
            info!("Proxy server exited");
            Ok(())
        }
        Err(e) => {
            tracing::error!("Failed to start proxy server: {}", e);
            Err(anyhow::anyhow!("Failed to start proxy server: {}", e))
        }
    }
}

/// Log the outcome of an eager on-demand pre-provisioning pass. Quiet when
/// nothing was enqueued; covered hosts are reported at debug so a wildcard
/// install does not log on every reload.
fn log_pre_provision(summary: &temps_proxy::on_demand_cert::PreProvisionSummary, context: &str) {
    if summary.covered > 0 {
        tracing::debug!(
            covered = summary.covered,
            total = summary.total,
            "on-demand TLS: {} hostname(s) already covered by a certificate, no order needed",
            summary.covered
        );
    }
    if summary.enqueued > 0 {
        tracing::info!(
            enqueued = summary.enqueued,
            total = summary.total,
            "on-demand TLS: eagerly pre-provisioning {} cert(s) {}",
            summary.enqueued,
            context
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_resolver_follows_the_setting_and_a_failed_read_changes_nothing() {
        // Turning it on or off in the console reaches the loop.
        assert!(cluster_dns_wanted(Some(true), false));
        assert!(!cluster_dns_wanted(Some(false), true));
        // A failed read keeps whatever the previous pass acted on.
        assert!(cluster_dns_wanted(None, true));
        assert!(!cluster_dns_wanted(None, false));
    }

    #[test]
    fn a_failed_gateway_lookup_keeps_an_unsupported_host_unsupported() {
        let gateway: std::net::IpAddr = [172, 20, 0, 1].into();
        let not_here = |_| Some("not an address of this machine".to_string());
        let local = |_| None;
        let failed: Result<std::net::IpAddr, ()> = Err(());

        // Docker unreachable: nothing is learnt, the classification stands.
        assert_eq!(
            unsupported_after_lookup(&failed, Some("VM gateway"), local).as_deref(),
            Some("VM gateway")
        );
        assert_eq!(unsupported_after_lookup(&failed, None, not_here), None);
        // A gateway found is probed, either way.
        assert_eq!(
            unsupported_after_lookup(&Ok::<_, ()>(gateway), None, not_here).as_deref(),
            Some("not an address of this machine")
        );
        assert_eq!(
            unsupported_after_lookup(&Ok::<_, ()>(gateway), Some("VM gateway"), local),
            None
        );
    }

    #[test]
    fn an_enabled_resolver_is_not_reported_down_before_it_was_tried() {
        // Enabled, not tried yet: nothing is known, so nothing is reported.
        assert!(!cluster_dns_reportable(true, false));
        assert!(cluster_dns_reportable(true, true));
        // Off is known without trying.
        assert!(cluster_dns_reportable(false, false));
    }

    #[test]
    fn the_pass_that_turns_cluster_dns_off_reports_nothing_running() {
        assert_eq!(
            reported_services(false, Some("resolver"), Some("routing")),
            (None, None)
        );
        assert_eq!(
            reported_services(true, Some("resolver"), Some("routing")),
            (Some("resolver"), Some("routing"))
        );
    }

    #[test]
    fn an_unsupported_host_keeps_reporting_while_docker_lookups_fail() {
        assert_eq!(next_pass_delay(0, true), DNS_RETRY_INTERVAL);
        assert_eq!(next_pass_delay(2, true), Duration::from_secs(10));
        // Backs off, but reports again within the interval.
        assert_eq!(next_pass_delay(7, true), temps_dns::CP_REPORT_INTERVAL);
        assert_eq!(
            next_pass_delay(u32::MAX, true),
            temps_dns::CP_REPORT_INTERVAL
        );
        // A resolver that fails to start keeps the long backoff.
        assert_eq!(next_pass_delay(7, false), Duration::from_secs(300));
    }

    #[test]
    fn dns_reconciliation_backs_off_but_never_gives_up() {
        assert_eq!(dns_retry_delay(1), Duration::from_secs(5));
        assert_eq!(dns_retry_delay(2), Duration::from_secs(10));
        assert_eq!(dns_retry_delay(4), Duration::from_secs(40));
        assert_eq!(dns_retry_delay(7), Duration::from_secs(300));
        // Far past the old 12-failure cut-off it still retries, capped.
        assert_eq!(dns_retry_delay(13), Duration::from_secs(300));
        assert_eq!(dns_retry_delay(u32::MAX), Duration::from_secs(300));
    }

    #[test]
    fn unavailable_docker_disables_optional_features_without_failing_startup() {
        let result = optional_docker_feature::<()>(
            Err(anyhow::anyhow!("Docker socket is unavailable")),
            "on-demand test features",
        );

        assert!(result.is_none());
    }
    use std::collections::HashMap;
    use temps_deployer::{
        ContainerInfo, ContainerStats, ContainerStatus, DeployRequest, DeployResult, DeployerError,
        PortMapping, Protocol,
    };

    /// Minimal `ContainerDeployer` that returns a canned `ContainerInfo` from
    /// `get_container_info`. Every other method is unreachable in these tests —
    /// `is_container_healthy` only calls `get_container_info`.
    struct MockDeployer {
        info: ContainerInfo,
    }

    /// Build a `ContainerInfo` pointed at a test listener. The injected Host
    /// runtime context resolves it to `("127.0.0.1", host_port)`. Using
    /// `container_name = "127.0.0.1"` and
    /// `container_port == host_port` makes both modes resolve to
    /// `http://127.0.0.1:{port}/`.
    fn container_info(status: ContainerStatus, ports: Vec<u16>) -> ContainerInfo {
        ContainerInfo {
            container_id: "c1".to_string(),
            container_name: "127.0.0.1".to_string(),
            image_name: "app:latest".to_string(),
            status,
            created_at: chrono::Utc::now(),
            ports: ports
                .into_iter()
                .map(|host_port| PortMapping {
                    host_port,
                    container_port: host_port,
                    protocol: Protocol::Tcp,
                    host_ip: None,
                })
                .collect(),
            environment_vars: HashMap::new(),
            restart_count: None,
            labels: HashMap::new(),
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: None,
            cpu_limit_cores: None,
        }
    }

    #[async_trait]
    impl ContainerDeployer for MockDeployer {
        async fn exec_in_container(
            &self,
            container_id: &str,
            _command: Vec<String>,
            _timeout: std::time::Duration,
        ) -> Result<temps_deployer::ExecResult, temps_deployer::DeployerError> {
            Err(temps_deployer::DeployerError::ExecFailed {
                container_id: container_id.to_string(),
                reason: "exec is not scripted by this test deployer".to_string(),
            })
        }

        async fn deploy_container(
            &self,
            _request: DeployRequest,
        ) -> Result<DeployResult, DeployerError> {
            unimplemented!("not used by is_container_healthy tests")
        }
        async fn start_container(&self, _container_id: &str) -> Result<(), DeployerError> {
            unimplemented!()
        }
        async fn stop_container(&self, _container_id: &str) -> Result<(), DeployerError> {
            unimplemented!()
        }
        async fn pause_container(&self, _container_id: &str) -> Result<(), DeployerError> {
            unimplemented!()
        }
        async fn resume_container(&self, _container_id: &str) -> Result<(), DeployerError> {
            unimplemented!()
        }
        async fn remove_container(&self, _container_id: &str) -> Result<(), DeployerError> {
            unimplemented!()
        }
        async fn get_container_info(
            &self,
            _container_id: &str,
        ) -> Result<ContainerInfo, DeployerError> {
            Ok(self.info.clone())
        }
        async fn get_container_stats(
            &self,
            _container_id: &str,
        ) -> Result<ContainerStats, DeployerError> {
            unimplemented!()
        }
        async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DeployerError> {
            unimplemented!()
        }
        async fn get_container_logs(&self, _container_id: &str) -> Result<String, DeployerError> {
            unimplemented!()
        }
        async fn stream_container_logs(
            &self,
            _container_id: &str,
        ) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, DeployerError> {
            unimplemented!()
        }
    }

    fn adapter_for(info: ContainerInfo) -> ContainerLifecycleAdapter {
        ContainerLifecycleAdapter::new(
            Arc::new(MockDeployer { info }),
            Arc::new(temps_core::RuntimeContext::host()),
        )
    }

    /// Spawn a minimal HTTP/1.1 server on a loopback port that answers `200 OK`
    /// to any request, returning the bound port. The readiness probe issues a
    /// real HTTP GET (a bare TCP listener would be reported not-ready, which is
    /// the whole point of the HTTP probe), so tests that need a "ready" port
    /// must actually speak HTTP.
    async fn spawn_http_ok() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                    let _ = sock.flush().await;
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn test_not_running_is_not_healthy() {
        let adapter = adapter_for(container_info(ContainerStatus::Created, vec![12345]));
        assert!(!adapter.is_container_healthy("c1").await.unwrap());
    }

    #[tokio::test]
    async fn test_running_no_ports_falls_back_to_running() {
        // Nothing to probe → trust the Running status.
        let adapter = adapter_for(container_info(ContainerStatus::Running, vec![]));
        assert!(adapter.is_container_healthy("c1").await.unwrap());
    }

    #[tokio::test]
    async fn test_running_port_serving_http_is_healthy() {
        // An HTTP server on the mapped port → the probe gets a 200 → healthy.
        let port = spawn_http_ok().await;
        let adapter = adapter_for(container_info(ContainerStatus::Running, vec![port]));
        assert!(
            adapter.is_container_healthy("c1").await.unwrap(),
            "Running container that answers HTTP must be healthy"
        );
    }

    #[tokio::test]
    async fn test_running_port_closed_is_not_healthy() {
        // Bind then drop the listener so the port is closed → connect refused →
        // the app isn't ready yet, so the container must NOT be reported healthy.
        let port = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };

        let adapter = adapter_for(container_info(ContainerStatus::Running, vec![port]));
        assert!(
            !adapter.is_container_healthy("c1").await.unwrap(),
            "Running container whose port refuses connections must not be healthy"
        );
    }

    #[tokio::test]
    async fn test_running_tcp_open_but_no_http_is_not_healthy() {
        // The docker-proxy false-positive: a raw TCP listener that never speaks
        // HTTP. A TCP-only probe would call this "ready"; the HTTP probe must
        // not (the connect succeeds but no HTTP response arrives within the
        // per-request timeout).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Accept connections but never respond, holding the socket open.
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    drop(sock);
                });
            }
        });

        let adapter = adapter_for(container_info(ContainerStatus::Running, vec![port]));
        assert!(
            !adapter.is_container_healthy("c1").await.unwrap(),
            "TCP-open-but-silent container must NOT be reported healthy (docker-proxy false-positive)"
        );
    }

    #[tokio::test]
    async fn test_probes_lowest_port_deterministically() {
        // Serve HTTP only on the LOWER-numbered port; the higher is closed. The
        // probe must target the lowest published port, so the container is
        // healthy iff the lowest port is the serving one — proving selection is
        // by value, not by the (unordered) report order.
        let lo_port = spawn_http_ok().await;
        let hi_port = {
            // A bound-then-dropped higher port: pick something above lo_port and
            // ensure it's closed. Bind to 0 until we get a port > lo_port.
            let mut p;
            loop {
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                p = l.local_addr().unwrap().port();
                if p > lo_port {
                    break; // dropped here → closed
                }
            }
            p
        };

        // Report ports high-then-low to prove order-independence.
        let adapter = adapter_for(container_info(
            ContainerStatus::Running,
            vec![hi_port, lo_port],
        ));
        assert!(
            adapter.is_container_healthy("c1").await.unwrap(),
            "probe must target the lowest published port (the HTTP-serving one)"
        );
    }
}
