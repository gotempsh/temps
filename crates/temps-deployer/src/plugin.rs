// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use thiserror::Error;
use utoipa::openapi::OpenApi;

use crate::{
    docker::DockerRuntime,
    s3_static_deployer::S3StaticDeployer,
    static_deployer::{FilesystemStaticDeployer, StaticDeployer},
    ContainerDeployer,
};
use temps_file_store::s3_config::StaticStorageBackend;

/// Deployer Plugin for managing container deployment operations
pub struct DeployerPlugin;

const CONTROL_PLANE_OVERLAY_RETRY_INTERVAL: Duration = Duration::from_secs(5);
// Exponential backoff for transient errors caps at this ceiling.
const CONTROL_PLANE_OVERLAY_MAX_BACKOFF: Duration = Duration::from_secs(300); // 5 minutes
const CONTROL_PLANE_DNS_PROBE_INTERVAL: Duration = Duration::from_secs(2);

fn spawn_control_plane_dns_probe(
    docker: Arc<temps_core::DockerHandle>,
    slot: temps_node_dns::OverlayDnsSlot,
) {
    tokio::spawn(async move {
        let runtime =
            DockerRuntime::new_with_handle(docker, true, temps_core::NETWORK_NAME.to_string());
        loop {
            // A recreated app network can have a different gateway. Read its
            // current address on every pass instead of retaining startup's IP.
            let gateway = runtime.inspect_app_network_gateway().await;
            let available = match gateway {
                Some(gateway) => {
                    temps_node_dns::probe::probe_resolver(std::net::SocketAddr::new(gateway, 53))
                        .await
                }
                None => false,
            };
            if let Ok(mut current) = slot.write() {
                *current = gateway.filter(|_| available);
            }
            tokio::time::sleep(CONTROL_PLANE_DNS_PROBE_INTERVAL).await;
        }
    });
}

#[derive(Debug, Error)]
enum ControlPlaneOverlayReconcileError {
    #[error("could not load the persisted control-plane network allocation: {0}")]
    Allocation(#[from] temps_network::allocator::AllocatorError),
    #[error(transparent)]
    Setup(#[from] temps_network::control_plane::ControlPlaneSetupError),
    #[error("Docker daemon unavailable for control-plane overlay reconciliation: {0}")]
    DockerUnavailable(#[from] temps_core::DockerUnavailable),
}

async fn reconcile_control_plane_overlay(
    db: Arc<sea_orm::DatabaseConnection>,
    docker: Arc<temps_core::DockerHandle>,
    preferred_private_address: Option<&str>,
    advertised_wg_endpoint: Option<&str>,
    underlay_dev: Option<&str>,
    mesh_key_dir: &std::path::Path,
) -> Result<Option<tokio::task::JoinHandle<()>>, ControlPlaneOverlayReconcileError> {
    let persisted = temps_network::allocator::PostgresAllocator::new(db.clone())
        .get_control_plane_alloc()
        .await?;
    let persisted_address = persisted
        .as_ref()
        .map(|allocation| allocation.underlay_address.to_string());
    let private_address = preferred_private_address
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(persisted_address.as_deref());
    // With the mesh on, its address is the underlay: a control plane nobody
    // can dial (no address configured) still joins it.
    if private_address.is_none()
        && temps_network::mesh::load_settings(db.as_ref())
            .await
            .map_err(temps_network::control_plane::ControlPlaneSetupError::from)?
            .is_none()
    {
        // Mesh off: take back what was opened for it in the host firewall.
        temps_network::mesh_host_access::remove(mesh_key_dir).await;
        return Ok(None);
    }

    let raw_docker = docker.require()?;
    let overlay = temps_network::control_plane::setup(
        db.clone(),
        raw_docker.as_ref(),
        private_address,
        advertised_wg_endpoint,
        underlay_dev,
        Some(mesh_key_dir),
    )
    .await?;
    Ok(Some(overlay.spawn_peer_reconciler(db)))
}

/// The control plane's mesh end on a server that runs no workloads (no
/// overlay). `None` while the mesh is off.
async fn reconcile_control_plane_mesh(
    db: Arc<sea_orm::DatabaseConnection>,
    preferred_private_address: Option<&str>,
    advertised_wg_endpoint: Option<&str>,
    mesh_key_dir: &std::path::Path,
) -> Result<Option<tokio::task::JoinHandle<()>>, ControlPlaneOverlayReconcileError> {
    let mesh = temps_network::control_plane::setup_mesh_only(
        db.as_ref(),
        preferred_private_address,
        advertised_wg_endpoint,
        mesh_key_dir,
    )
    .await?;
    Ok(mesh.map(|mesh| mesh.spawn_reconciler(db)))
}

/// Shown for transient setup failures; the detail stays in the server log.
const TRANSIENT_FAILURE_MESSAGE: &str =
    "a temporary error (database, Docker or kernel not ready); retrying automatically, details \
     in the `temps serve` logs";

/// Shown when the host lacks a tool the mesh needs (`nft`). Retrying cannot
/// install it, so this is reported once instead of as a "temporary" error.
const MISSING_HOST_TOOL_MESSAGE: &str =
    "this server cannot set up the WireGuard mesh: the `nft` firewall tool is not installed here. \
     Install nftables on the host (or use an image that includes it), then change the cluster \
     network settings or restart to retry";

/// Shown when the process may not change the firewall or network interfaces.
const MISSING_HOST_PERMISSION_MESSAGE: &str =
    "this server cannot set up the WireGuard mesh: it is not permitted to change firewall rules \
     or network interfaces (CAP_NET_ADMIN is missing). Run it with that capability, or use a \
     host that supports the mesh, then change the cluster network settings or restart to retry";

/// A setup failure that is a property of the environment, not a passing
/// condition: a missing firewall tool, or no permission to configure the
/// network. Retrying with backoff can never fix these, and calling them
/// "temporary" sends the operator to the wrong place. The message names no
/// paths or system text; the detail stays in the server log.
fn host_cannot_run_mesh(error: &ControlPlaneOverlayReconcileError) -> Option<&'static str> {
    use temps_network::control_plane::ControlPlaneSetupError;
    use temps_network::NetworkError;
    let ControlPlaneOverlayReconcileError::Setup(ControlPlaneSetupError::Network(
        NetworkError::Nftables { reason, .. } | NetworkError::Iptables { reason, .. },
    )) = error
    else {
        return None;
    };
    if reason.starts_with("spawn ") && reason.contains("No such file or directory") {
        Some(MISSING_HOST_TOOL_MESSAGE)
    } else if reason.contains("Operation not permitted") || reason.contains("Permission denied") {
        Some(MISSING_HOST_PERMISSION_MESSAGE)
    } else {
        None
    }
}

/// The overlay subnet this server routes (its own or a peer's) collides with
/// a range the host already uses: a Docker network or a host route (ADR 056).
/// The message names the colliding range, its owner and both fixes. It is
/// not waited out like a misconfiguration, because the operator can also fix
/// it on the host (remove the Docker network, move the route) without touching
/// the cluster settings; so the setup is retried with backoff. A VXLAN
/// network ID another overlay on this host holds (ADR 062) is the same kind
/// of failure: its message names the holder and both fixes.
fn overlay_subnet_collision(error: &ControlPlaneOverlayReconcileError) -> Option<String> {
    use temps_network::control_plane::ControlPlaneSetupError;
    use temps_network::NetworkError;
    match error {
        ControlPlaneOverlayReconcileError::Setup(ControlPlaneSetupError::Network(
            collision @ (NetworkError::HostRouteCollision { .. }
            | NetworkError::DockerCidrCollision { .. }
            | NetworkError::VxlanIdInUse { .. }),
        )) => Some(collision.to_string()),
        _ => None,
    }
}

/// Backoff after `consecutive_errors` failures in a row.
fn control_plane_overlay_backoff(consecutive_errors: u32) -> Duration {
    CONTROL_PLANE_OVERLAY_RETRY_INTERVAL
        .saturating_mul(1u32 << consecutive_errors.min(6))
        .min(CONTROL_PLANE_OVERLAY_MAX_BACKOFF)
}

/// What the status API may show for a setup failure the operator must fix.
/// These errors name only the operator's own configuration, except a bad key
/// file, whose error can carry a path and file contents detail.
fn operator_failure_message(error: &ControlPlaneOverlayReconcileError) -> String {
    match error {
        ControlPlaneOverlayReconcileError::Setup(
            temps_network::control_plane::ControlPlaneSetupError::WireGuard(_),
        ) => "the control plane's WireGuard key file is invalid; see the `temps serve` logs"
            .to_string(),
        other => other.to_string(),
    }
}

/// Return once `network_config` changes (or can be read again after it could
/// not), polling at [`CONTROL_PLANE_OVERLAY_RETRY_INTERVAL`].
async fn wait_for_network_config_change(db: &sea_orm::DatabaseConnection) {
    let initial = temps_network::control_plane::network_config_revision(db)
        .await
        .ok()
        .flatten();
    loop {
        tokio::time::sleep(CONTROL_PLANE_OVERLAY_RETRY_INTERVAL).await;
        match temps_network::control_plane::network_config_revision(db).await {
            Ok(current) if current == initial => {}
            Ok(_) => return,
            Err(error) => tracing::warn!(
                error = %error,
                "could not read the cluster network settings while waiting for a fix"
            ),
        }
    }
}

/// Run `reconcile` (the overlay setup, or the mesh-only setup on a server
/// without workloads) until it succeeds, then keep its reconciler running,
/// setting up again whenever the reconciler ends.
fn spawn_control_plane_overlay_setup_watcher<F, Fut>(
    db: Arc<sea_orm::DatabaseConnection>,
    reconcile: F,
) where
    F: Fn() -> Fut + Send + 'static,
    Fut: std::future::Future<
            Output = Result<Option<tokio::task::JoinHandle<()>>, ControlPlaneOverlayReconcileError>,
        > + Send,
{
    tokio::spawn(async move {
        // Count consecutive transient failures to drive exponential backoff.
        let mut consecutive_errors: u32 = 0;
        // The last collision logged, so a persisting one is logged once.
        let mut reported_collision: Option<String> = None;
        loop {
            let sleep_duration = match reconcile().await {
                // The reconciler runs until the cluster's mesh setting stops
                // matching what it was set up for (e.g. `setup-multi-node
                // --wireguard` from the CLI); then set up again.
                Ok(Some(reconciler)) => {
                    consecutive_errors = 0;
                    if reported_collision.take().is_some() {
                        tracing::info!(
                            "control-plane overlay is up; the subnet collision was resolved"
                        );
                    }
                    temps_network::control_plane::record_setup_failure(None);
                    match reconciler.await {
                        Ok(()) => std::time::Duration::ZERO,
                        Err(error) => {
                            tracing::error!(error = %error, "control-plane overlay reconciler stopped unexpectedly; setting it up again");
                            CONTROL_PLANE_OVERLAY_RETRY_INTERVAL
                        }
                    }
                }
                // No private address configured yet — poll at the base interval.
                Ok(None) => {
                    consecutive_errors = 0;
                    CONTROL_PLANE_OVERLAY_RETRY_INTERVAL
                }
                // The host itself cannot run the mesh (no `nft`, no permission
                // to configure the network): not transient, so report it once
                // with the real cause and wait for the operator to act.
                Err(error) if host_cannot_run_mesh(&error).is_some() => {
                    let message = host_cannot_run_mesh(&error).unwrap_or_default();
                    tracing::error!(
                        error = %error,
                        "control-plane overlay cannot run on this host; \
                         retrying once the cluster network settings change"
                    );
                    temps_network::control_plane::record_setup_failure(Some(message.to_string()));
                    wait_for_network_config_change(db.as_ref()).await;
                    consecutive_errors = 0;
                    continue;
                }
                // Operator-actionable misconfigurations can never succeed on
                // retry. Log once at error level and stop burning resources.
                Err(error @ ControlPlaneOverlayReconcileError::Setup(
                    temps_network::control_plane::ControlPlaneSetupError::PublicUnderlayAddress { .. }
                    | temps_network::control_plane::ControlPlaneSetupError::InvalidUnderlayAddress { .. }
                    | temps_network::control_plane::ControlPlaneSetupError::InvalidTransport { .. }
                    | temps_network::control_plane::ControlPlaneSetupError::MeshKeyDirMissing
                    | temps_network::control_plane::ControlPlaneSetupError::Mesh(
                        temps_network::mesh::MeshError::InvalidEndpoint { .. }
                        | temps_network::mesh::MeshError::InvalidCidr { .. }
                        | temps_network::mesh::MeshError::OverlapsComputePool { .. }
                        | temps_network::mesh::MeshError::InvalidPort(_)
                        | temps_network::mesh::MeshError::PortClashesWithVxlan(_),
                    )
                    // A corrupt WireGuard key file is reported, never replaced.
                    | temps_network::control_plane::ControlPlaneSetupError::WireGuard(
                        temps_network::mesh::WireGuardError::InvalidConfig(_),
                    ),
                )) => {
                    tracing::error!(
                        error = %error,
                        repair = "temps network setup-multi-node",
                        "control-plane overlay requires operator action; \
                         retrying once the cluster network settings change"
                    );
                    temps_network::control_plane::record_setup_failure(Some(
                        operator_failure_message(&error),
                    ));
                    // Retrying the same configuration can never succeed, but
                    // the operator can fix it from the console or CLI without
                    // restarting this process: wait for that.
                    wait_for_network_config_change(db.as_ref()).await;
                    consecutive_errors = 0;
                    continue;
                }
                // The overlay subnet collides with a range the host uses:
                // show the real cause and fixes, retry with backoff (the
                // operator may fix it on the host), log once per cause.
                Err(error) if overlay_subnet_collision(&error).is_some() => {
                    let message = overlay_subnet_collision(&error).unwrap_or_default();
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let delay = control_plane_overlay_backoff(consecutive_errors);
                    if reported_collision.as_deref() != Some(message.as_str()) {
                        tracing::error!(
                            error = %message,
                            retry_secs = delay.as_secs(),
                            "control-plane overlay collides with something this host \
                             already uses; local deployments keep working, cross-node \
                             networking stays off until it is fixed"
                        );
                        reported_collision = Some(message.clone());
                    } else {
                        tracing::debug!(
                            attempt = consecutive_errors,
                            retry_secs = delay.as_secs(),
                            "control-plane overlay subnet still collides; retrying"
                        );
                    }
                    temps_network::control_plane::record_setup_failure(Some(message));
                    delay
                }
                // Transient errors (DB hiccup, Docker not yet ready, kernel
                // module loading): retry with exponential backoff capped at
                // CONTROL_PLANE_OVERLAY_MAX_BACKOFF.
                Err(error) => {
                    // Transient errors carry database/Docker detail that
                    // stays in the server log, not the status API.
                    temps_network::control_plane::record_setup_failure(Some(
                        TRANSIENT_FAILURE_MESSAGE.to_string(),
                    ));
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let delay = control_plane_overlay_backoff(consecutive_errors);
                    tracing::warn!(
                        error = %error,
                        attempt = consecutive_errors,
                        retry_secs = delay.as_secs(),
                        repair = "temps network setup-multi-node",
                        "could not reconcile control-plane multi-node networking; \
                         retrying with backoff"
                    );
                    delay
                }
            };
            tokio::time::sleep(sleep_duration).await;
        }
    });
}

impl DeployerPlugin {
    pub fn new() -> Self {
        Self
    }

    /// Detect if Docker BuildKit is available by checking daemon version and capabilities.
    ///
    /// Returns `false` immediately when no Docker client is available in this process;
    /// the caller is expected to gate this behind `local_workloads_enabled`.
    async fn detect_buildkit(handle: &temps_core::DockerHandle) -> bool {
        let docker = match handle.cloned() {
            Some(d) => d,
            None => return false,
        };
        // Check Docker version
        match docker.version().await {
            Ok(version) => {
                // BuildKit is available in Docker Engine 18.09+
                if let Some(version_str) = version.version {
                    tracing::debug!("Docker version: {}", version_str);

                    // Parse version and check if >= 18.09
                    if let Some(major_minor) =
                        version_str.split('.').take(2).collect::<Vec<_>>().get(0..2)
                    {
                        if let (Ok(major), Ok(minor)) =
                            (major_minor[0].parse::<u32>(), major_minor[1].parse::<u32>())
                        {
                            let supports_buildkit = major > 18 || (major == 18 && minor >= 9);

                            if !supports_buildkit {
                                tracing::warn!(
                                    "Docker {}.{} does not support BuildKit (requires 18.09+)",
                                    major,
                                    minor
                                );
                                return false;
                            }

                            tracing::debug!("Docker {}.{} supports BuildKit", major, minor);
                        }
                    }
                }

                // Check Docker info for BuildKit support
                match docker.info().await {
                    Ok(info) => {
                        // Log out all info for debug
                        tracing::debug!(
                            "Docker info arch: {:?} os: {:?}",
                            info.architecture,
                            info.os_type
                        );
                        // Check if BuildKit is explicitly disabled
                        // Note: BuildKit is enabled by default in newer Docker versions
                        tracing::debug!("Docker info retrieved successfully");

                        // Modern Docker (20.10+) has BuildKit enabled by default
                        tracing::debug!("BuildKit available and will be used for builds");
                        true
                    }
                    Err(e) => {
                        tracing::debug!(
                            "Failed to get Docker info: {}, assuming BuildKit available",
                            e
                        );
                        true // Assume available if we can't check
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Failed to get Docker version: {}", e);
                false
            }
        }
    }
}

impl Default for DeployerPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for DeployerPlugin {
    fn name(&self) -> &'static str {
        "deployer"
    }

    fn required_services(&self) -> Vec<temps_core::plugin::RequiredService> {
        use temps_core::plugin::RequiredService;
        vec![
            RequiredService::of::<temps_core::DockerHandle>(),
            RequiredService::of::<temps_config::ConfigService>(),
        ]
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Obtain the process-wide Docker handle (always registered; may be Disabled).
            let docker = context.require_service::<temps_core::DockerHandle>();

            // Whether this process is allowed to build and run containers on
            // its own daemon. Absent from the registry in embeddings that
            // never register one, which keeps the single-binary behaviour.
            let local_workloads = temps_core::policy_or_default(
                context.get_service::<temps_core::LocalWorkloadPolicy>(),
            );
            let local_workloads_enabled = local_workloads.local_workloads_enabled();
            if !local_workloads_enabled {
                tracing::info!(
                    profile = local_workloads.profile(),
                    "local workloads are disabled for this process; the deployer registers its \
                     services for the deployment API but performs no daemon setup (no BuildKit \
                     probe, no app network, no overlay or cluster-DNS reconciliation). \
                     Applications run on worker nodes joined with `temps join`"
                );
            }

            // Check if buildkit is available. Probing means talking to the
            // daemon, which is exactly what a no-local-workloads profile must
            // not do at boot.
            let use_buildkit = if local_workloads_enabled {
                Self::detect_buildkit(&docker).await
            } else {
                false
            };
            tracing::debug!("Using buildkit: {}", use_buildkit);

            // Load build limits and the multi-node addresses. Only the control plane
            // has a ConfigService registered (workers run DockerRuntime through
            // `temps cli agent` which never reaches this plugin), so this is
            // naturally scoped to control-plane builds. On the rare path where
            // settings can't be read (fresh install before first save, DB
            // hiccup), we log a warning and fall back to safe defaults: legacy
            // unbounded build behaviour — builds must keep working.
            let config_service = context.require_service::<temps_config::ConfigService>();
            let (build_limits, control_plane_private_address, control_plane_wg_endpoint) =
                match config_service.get_settings().await {
                    Ok(settings) => (
                        Some(settings.build_limits),
                        settings.multi_node.private_address,
                        // `temps serve --wg-endpoint`, recorded at startup.
                        settings.multi_node.wg_endpoint,
                    ),
                    Err(e) => {
                        tracing::warn!(
                            "Could not read settings ({}). \
                         Builds will run with the legacy unbounded behaviour \
                         until settings are saved.",
                            e
                        );
                        (None, None, None)
                    }
                };

            // Create DockerRuntime service.  Pass the DockerHandle — the runtime
            // defers any actual daemon access to the point of use, so constructing
            // it here is always safe regardless of whether a daemon is present.
            let server_config = config_service.get_server_config();
            // ADR 045: read this host's Docker socket grant exactly once, here,
            // and inject it. Re-reading it per deploy would let a later
            // `set_var` change container privileges at runtime.
            let docker_socket_grant = temps_core::docker_socket_grant::process_grant().clone();
            docker_socket_grant.log_startup("temps serve");

            let docker_runtime = DockerRuntime::new_with_handle(
                docker.clone(),
                use_buildkit,
                temps_core::NETWORK_NAME.to_string(),
            );
            // Set before the extra networks, which leave the overlay out of
            // their list.
            let docker_runtime = node_hosts_for(context, docker_runtime, local_workloads_enabled);
            let mut docker_runtime =
                join_overlay_when_local(docker_runtime, local_workloads_enabled)
                    .with_extra_networks(server_config.docker_extra_networks.clone())
                    .with_docker_socket_grant(docker_socket_grant.clone())
                    .with_scratch_dir(config_service.data_dir().join(crate::SCRATCH_DIR_NAME));
            if let Some(limits) = build_limits {
                docker_runtime = with_build_limits(docker_runtime, &limits);
            }
            // Saving new limits in the console takes effect on the running
            // gate; this also covers settings that could not be read above
            // and a save in another process. The task ends with the config
            // service.
            docker_runtime.spawn_build_limits_watcher(config_service.subscribe_build_limits());

            // Reconcile the app network and its metadata-egress rules during
            // every server start, even when cluster DNS is disabled and no new
            // deployment occurs after a Docker or firewall restart.
            if local_workloads_enabled {
                if let Err(error) = docker_runtime.ensure_network_exists().await {
                    tracing::warn!(
                        error = %error,
                        "Could not reconcile the app network during deployer startup"
                    );
                }
            }

            // A control-plane-hosted managed service must participate in the
            // same overlay as worker applications. Previously only `temps
            // agent` bootstrapped `temps0`, leaving local PostgreSQL/Redis/etc.
            // without a routable address or internal DNS record. Reconcile the
            // control-plane side whenever multi-node has a private address.
            // The same idempotent operation is available at runtime through
            // `temps network setup-multi-node`, so enabling multi-node does not
            // require restarting this process.
            //
            // A process that runs no workloads has no local container to
            // give an overlay address to (and no daemon to build one with),
            // but it still brings up its end of the WireGuard mesh: nodes
            // reach the control plane, and it reaches their published ports,
            // over it.
            if let Some(db) = context.get_service::<sea_orm::DatabaseConnection>() {
                let mesh_key_dir = temps_network::mesh::key_dir(&server_config.data_dir);
                if local_workloads_enabled {
                    let docker = docker.clone();
                    #[allow(
                        clippy::disallowed_methods,
                        reason = "legacy runtime env config; follow-up: move to a DB-backed setting (P0.7 follow-up). TEMPS_UNDERLAY_DEV"
                    )]
                    let underlay_dev = std::env::var("TEMPS_UNDERLAY_DEV").ok();
                    let watcher_db = db.clone();
                    spawn_control_plane_overlay_setup_watcher(db, move || {
                        let db = watcher_db.clone();
                        let docker = docker.clone();
                        let address = control_plane_private_address.clone();
                        let wg_endpoint = control_plane_wg_endpoint.clone();
                        let underlay_dev = underlay_dev.clone();
                        let mesh_key_dir = mesh_key_dir.clone();
                        async move {
                            reconcile_control_plane_overlay(
                                db,
                                docker,
                                address.as_deref(),
                                wg_endpoint.as_deref(),
                                underlay_dev.as_deref(),
                                &mesh_key_dir,
                            )
                            .await
                        }
                    });
                } else {
                    let watcher_db = db.clone();
                    spawn_control_plane_overlay_setup_watcher(db, move || {
                        let db = watcher_db.clone();
                        let address = control_plane_private_address.clone();
                        let wg_endpoint = control_plane_wg_endpoint.clone();
                        let mesh_key_dir = mesh_key_dir.clone();
                        async move {
                            reconcile_control_plane_mesh(
                                db,
                                address.as_deref(),
                                wg_endpoint.as_deref(),
                                &mesh_key_dir,
                            )
                            .await
                        }
                    });
                }
            }

            // Learn the daemon's architecture once, up front: every later
            // `get_native_platform()` call is synchronous (the `ImageBuilder`
            // trait requires it) and would otherwise answer with the binary's
            // architecture, which is wrong whenever `DOCKER_HOST` points at a
            // daemon on another machine. The scheduler and the pre-transfer
            // platform check both depend on this value being the daemon's.
            match if local_workloads_enabled {
                docker_runtime.refresh_daemon_platform().await
            } else {
                // Nothing is built or run here, so the daemon's architecture is
                // not a scheduling input — and asking for it would be the one
                // Docker round-trip this profile exists to avoid.
                None
            } {
                Some(platform) => tracing::info!(
                    platform = %platform,
                    "Control-plane container platform detected"
                ),
                // Not fatal, and deliberately not cached as the binary's
                // architecture: each build retries the lookup, so a daemon
                // that comes up late is picked up without a restart.
                None => tracing::warn!(
                    fallback = %crate::platform::native_platform(),
                    "Could not detect the control-plane container platform; using this binary's architecture until the daemon answers"
                ),
            }

            // ADR-024: the proxy owns the control-plane DNS listener. The
            // deployer only consumes its live address through a shared slot;
            // it must never bind :53 itself because split and combined
            // topologies both have exactly one proxy owner.
            //
            // `AppSettings.cluster_dns.enabled` is not read here: the slot is
            // filled only while the proxy runs the resolver, which it does only
            // while the setting is on, and the probe below clears it as soon as
            // the resolver stops answering. Turning cluster DNS on or off thus
            // reaches new containers without a restart. While the slot is
            // empty, containers get no custom `HostConfig.Dns` and keep
            // Docker's embedded DNS, as before ADR-024. When it is set the
            // resolver is their only nameserver (`dns_with_fallback` adds
            // none): it forwards outside names itself, and another
            // nameserver would bypass internal policy (ADR-096).
            if local_workloads_enabled {
                if let Some(slot) =
                    context.get_service::<std::sync::RwLock<Option<std::net::IpAddr>>>()
                {
                    docker_runtime = docker_runtime.with_overlay_dns_slot(slot.clone());
                    spawn_control_plane_dns_probe(docker.clone(), slot);
                    tracing::debug!(
                        "container DNS injection follows the proxy-owned cluster resolver slot"
                    );
                } else {
                    tracing::warn!(
                        "no proxy resolver slot is registered; containers will keep Docker's \
                         embedded DNS even when cluster DNS is enabled"
                    );
                }
            }

            let docker_runtime = Arc::new(docker_runtime);

            // Register the concrete service
            context.register_service(docker_runtime.clone());

            // Register as ContainerDeployer trait, wrapped so a replica Docker
            // cannot see (a microVM) is read through the workload plane once
            // the deployments plugin attaches its reader. Until then, and for
            // every ordinary container, it is the Docker runtime itself.
            let replica_aware = Arc::new(crate::replica_aware::ReplicaAwareDeployer::new(
                docker_runtime.clone(),
            ));
            context.register_service(replica_aware.clone());
            let container_deployer: Arc<dyn ContainerDeployer> = replica_aware;
            context.register_service(container_deployer);

            // Register as ImageBuilder trait
            let image_builder: Arc<dyn crate::ImageBuilder> = docker_runtime;
            context.register_service(image_builder);

            // Create and register StaticDeployer. `TEMPS_STATIC_STORAGE_BACKEND`
            // is unset for every existing self-hosted install, so this resolves
            // to `StaticStorageBackend::Filesystem` and reproduces today's
            // behavior exactly (local disk under `TEMPS_DATA_DIR/static`).
            let instance_id = config_service
                .stateless_instance_id()
                .await
                .map_err(|error| {
                    PluginError::InitializationFailed(format!(
                        "Could not read persisted installation mode: {error}"
                    ))
                })?;
            let stateless =
                temps_file_store::s3_config::resolve_stateless_storage_for(instance_id.as_deref())
                    .map_err(|error| PluginError::InitializationFailed(error.to_string()))?;
            let static_storage_backend =
                temps_file_store::s3_config::resolve_static_storage_backend_for(&stateless)
                    .map_err(|error| {
                        PluginError::InitializationFailed(format!(
                            "❌ Static-site storage configuration is invalid\n\n{error}"
                        ))
                    })?;
            let static_deployer: Arc<dyn StaticDeployer> = match static_storage_backend {
                StaticStorageBackend::Filesystem => {
                    let static_files_dir =
                        config_service.get_server_config().data_dir.join("static");
                    Arc::new(FilesystemStaticDeployer::new(static_files_dir))
                }
                StaticStorageBackend::S3(s3_config) => {
                    tracing::info!(
                        bucket = %s3_config.bucket,
                        region = %s3_config.region,
                        "Static-site deployments will be stored in S3 (TEMPS_STATIC_STORAGE_BACKEND=s3)"
                    );
                    Arc::new(S3StaticDeployer::new(s3_config))
                }
            };
            context.register_service(static_deployer);

            tracing::debug!("Deployer plugin services registered successfully");
            Ok(())
        })
    }

    fn configure_routes(&self, _context: &PluginContext) -> Option<PluginRoutes> {
        // Note: temps-deployer doesn't currently have HTTP handlers/routes
        // If routes are needed in the future, they can be added here
        None
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        // Note: temps-deployer doesn't currently have HTTP endpoints
        // If API endpoints are added in the future, OpenAPI schema can be returned here
        None
    }
}

/// Join applications deployed by this process to the overlay, as `temps
/// agent` does on workers.
///
/// Managed services on the control plane already sit on the overlay, and
/// their `*.temps.local` records point at their overlay address, which
/// Docker's bridge isolation makes unreachable from the app network alone.
/// A single-node install has no overlay network, and the runtime skips the
/// attach. A process that runs no workloads has nothing to attach.
fn join_overlay_when_local(runtime: DockerRuntime, local_workloads_enabled: bool) -> DockerRuntime {
    if local_workloads_enabled {
        runtime.with_current_overlay_network()
    } else {
        runtime
    }
}

/// Apply the build limits read from the settings at startup.
fn with_build_limits(
    runtime: DockerRuntime,
    limits: &temps_config::BuildLimitsSettings,
) -> DockerRuntime {
    tracing::info!(
        "DockerRuntime: build concurrency={}, per-build cpu={} cores, mem={} MB \
         (0 = legacy 50%-of-host heuristic)",
        limits.max_concurrent,
        limits.cpu_limit_cores,
        limits.memory_limit_mb
    );
    runtime.with_build_limits(
        limits.max_concurrent,
        crate::docker::BuildResourceLimits::from_settings(limits),
    )
}

/// Give new app containers this node's PostgreSQL HA primary endpoint name,
/// where local workloads run: the providers plugin runs the forwarder and
/// fills the registered slot once it listens, and the workload plane maps
/// the name from the registered source as this runtime does.
fn node_hosts_for(
    context: &ServiceRegistrationContext,
    runtime: crate::docker::DockerRuntime,
    local_workloads_enabled: bool,
) -> crate::docker::DockerRuntime {
    if !local_workloads_enabled {
        return runtime;
    }
    let slot = temps_network::primary_endpoint::NodeEndpointSlot::new();
    let hosts = crate::docker::node_endpoint_hosts(slot.clone());
    context.register_service(Arc::new(slot));
    context.register_service(Arc::new(hosts.clone()));
    runtime.with_node_hosts(hosts)
}

#[cfg(test)]
mod tests {
    use super::{join_overlay_when_local, DockerRuntime};
    use std::sync::Arc;

    fn runtime_without_daemon() -> DockerRuntime {
        let docker = bollard::Docker::connect_with_local_defaults()
            .expect("bollard client construction (no connection made)");
        DockerRuntime::new(Arc::new(docker), false, "temps-app-network".to_string())
    }

    #[test]
    fn control_plane_applications_join_the_overlay_when_it_runs_workloads() {
        let runtime = join_overlay_when_local(runtime_without_daemon(), true);
        assert_eq!(
            runtime.overlay_network_name(),
            Some(temps_network::overlay_name::current().docker_network)
        );
    }

    #[test]
    fn a_process_without_local_workloads_joins_no_overlay() {
        let runtime = join_overlay_when_local(runtime_without_daemon(), false);
        assert_eq!(runtime.overlay_network_name(), None);
    }

    fn nft_failure(op: &'static str, reason: &str) -> ControlPlaneOverlayReconcileError {
        ControlPlaneOverlayReconcileError::Setup(
            temps_network::control_plane::ControlPlaneSetupError::Network(
                temps_network::NetworkError::Nftables {
                    op,
                    table: "temps_mesh".into(),
                    reason: reason.into(),
                },
            ),
        )
    }

    #[test]
    fn a_missing_nft_binary_is_reported_as_the_hosts_limit_not_a_temporary_error() {
        let error = nft_failure(
            "inspect_mesh_lockdown",
            "spawn nft: No such file or directory (os error 2)",
        );
        assert_eq!(
            host_cannot_run_mesh(&error),
            Some(MISSING_HOST_TOOL_MESSAGE)
        );
    }

    #[test]
    fn a_denied_netlink_or_nft_call_is_reported_as_a_missing_permission() {
        let error = nft_failure("install_baseline", "Error: Operation not permitted");
        assert_eq!(
            host_cannot_run_mesh(&error),
            Some(MISSING_HOST_PERMISSION_MESSAGE)
        );
    }

    #[test]
    fn an_overlay_subnet_collision_is_shown_with_its_cause_and_fix() {
        use temps_network::control_plane::ControlPlaneSetupError;
        use temps_network::NetworkError;
        let route = ControlPlaneOverlayReconcileError::Setup(ControlPlaneSetupError::Network(
            NetworkError::HostRouteCollision {
                subnet: "10.202.255.0/24".parse().unwrap(),
                existing_cidr: "10.0.0.0/8".parse().unwrap(),
                device: "wg-corp".into(),
            },
        ));
        let shown = overlay_subnet_collision(&route).expect("a collision is actionable");
        assert!(shown.contains("10.0.0.0/8"), "{shown}");
        assert!(shown.contains("wg-corp"), "{shown}");
        assert!(shown.contains("--compute-pool-cidr"), "{shown}");
        assert_eq!(host_cannot_run_mesh(&route), None);

        let docker = ControlPlaneOverlayReconcileError::Setup(ControlPlaneSetupError::Network(
            NetworkError::DockerCidrCollision {
                cidr: "172.20.255.0/24".parse().unwrap(),
                existing_cidr: "172.20.0.0/16".parse().unwrap(),
                existing_network: "shop_default".into(),
                desired_network: "temps0".into(),
            },
        ));
        let shown = overlay_subnet_collision(&docker).expect("a collision is actionable");
        assert!(shown.contains("shop_default"), "{shown}");

        let id_in_use = ControlPlaneOverlayReconcileError::Setup(ControlPlaneSetupError::Network(
            NetworkError::VxlanIdInUse {
                device: "vxlan-temps1".into(),
                holder: "vxlan-temps0".into(),
                vni: 42,
                port: 4789,
                diagnosis: temps_network::vxlan_holder::describe(
                    &temps_network::vxlan_holder::HolderFacts::device_only("vxlan-temps0"),
                    "vxlan-temps1",
                    42,
                    4789,
                ),
            },
        ));
        let shown = overlay_subnet_collision(&id_in_use).expect("an ID in use is actionable");
        assert!(shown.contains("vxlan-temps0"), "{shown}");
        assert!(shown.contains("own network ID"), "{shown}");

        let transient = nft_failure("install_baseline", "nft exited with status 1");
        assert_eq!(overlay_subnet_collision(&transient), None);
    }

    #[test]
    fn collision_retries_back_off_to_the_cap() {
        assert_eq!(control_plane_overlay_backoff(1), Duration::from_secs(10));
        assert_eq!(control_plane_overlay_backoff(3), Duration::from_secs(40));
        assert_eq!(
            control_plane_overlay_backoff(50),
            CONTROL_PLANE_OVERLAY_MAX_BACKOFF
        );
    }

    #[test]
    fn other_nft_failures_stay_transient() {
        let error = nft_failure("install_baseline", "nft exited with status 1: syntax error");
        assert_eq!(host_cannot_run_mesh(&error), None);
    }
    #[test]
    fn setup_failures_shown_to_readers_carry_no_internal_detail() {
        use super::{operator_failure_message, ControlPlaneOverlayReconcileError};
        use temps_network::control_plane::ControlPlaneSetupError;
        let endpoint = ControlPlaneOverlayReconcileError::Setup(ControlPlaneSetupError::Mesh(
            temps_network::mesh::MeshError::PortClashesWithVxlan(8472),
        ));
        assert!(operator_failure_message(&endpoint).contains("8472"));
        let key = ControlPlaneOverlayReconcileError::Setup(ControlPlaneSetupError::WireGuard(
            temps_network::mesh::WireGuardError::InvalidConfig(
                "/var/lib/temps/wireguard/private.key: bad base64".into(),
            ),
        ));
        let shown = operator_failure_message(&key);
        assert!(!shown.contains("/var/lib"), "{shown}");
        assert!(!super::TRANSIENT_FAILURE_MESSAGE.contains("error:"));
    }

    use super::*;

    #[tokio::test]
    async fn test_deployer_plugin_name() {
        let deployer_plugin = DeployerPlugin::new();
        assert_eq!(deployer_plugin.name(), "deployer");
    }

    #[tokio::test]
    async fn test_deployer_plugin_default() {
        let deployer_plugin = DeployerPlugin;
        assert_eq!(deployer_plugin.name(), "deployer");
    }
}
