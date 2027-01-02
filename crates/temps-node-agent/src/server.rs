// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Agent HTTP server setup and routing.

use axum::{
    middleware,
    routing::{delete, get, post},
    Extension, Router,
};
use std::sync::Arc;
use std::time::Duration;
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::auth::{require_agent_auth, AgentAuth};
use crate::handlers::{self, AgentApiDoc, AgentState};
use crate::sandbox_handlers::{self, SandboxHost, SandboxHostState, SANDBOX_UPLOAD_BODY_LIMIT};
use crate::sealed_requests::{open_sealed_requests, open_sealed_uploads, SealedRequestState};
use crate::service_handlers;
use crate::AgentConfig;
use temps_deployer::docker_socket_grant::DockerSocketGrant;
use temps_deployer::{ContainerDeployer, ImageBuilder};

/// The node's container platform once discovered, shared between the HTTP
/// handlers and the heartbeat loop.
///
/// `None` means "not discovered yet" — the heartbeat loop keeps retrying and
/// fills it in. A plain `Mutex` is right here: it's read once per request and
/// written at most once, so there is no contention to design around.
pub type SharedPlatform = Arc<std::sync::Mutex<Option<String>>>;

/// Read the discovered platform, treating a poisoned lock as "unknown" rather
/// than panicking a request handler.
pub fn read_platform(platform: &SharedPlatform) -> Option<String> {
    platform.lock().ok().and_then(|p| p.clone())
}

/// Record a discovered platform. A poisoned lock is ignored — the next
/// heartbeat retries anyway.
fn store_platform(platform: &SharedPlatform, value: String) {
    if let Ok(mut slot) = platform.lock() {
        *slot = Some(value);
    }
}

/// Network state the sync loop keeps current and request handlers read.
#[derive(Clone)]
pub struct SharedNetwork {
    pub overlay_bridge_address: Arc<std::sync::RwLock<Option<std::net::IpAddr>>>,
    pub overlay_peers: crate::network_sync::SharedPeers,
    pub host_bind_address: crate::network_sync::SharedBindAddress,
    /// The network policy enforcer's DNS view, which the node resolver
    /// answers restricted workloads from. The same slot must be given to
    /// [`crate::network_policy::spawn_worker_enforcer`].
    pub dns_policy: temps_node_dns::DnsPolicySlot,
    /// Where this node's PostgreSQL HA primary endpoints listen, once they
    /// do: the app runtimes map their name from it. The same slot must be
    /// given to the legacy deployer ([`temps_deployer::docker::DockerRuntime::with_node_hosts`]).
    pub node_endpoint: temps_network::primary_endpoint::NodeEndpointSlot,
}

/// Every route that runs a command inside a container, behind this worker's
/// own `container_exec` decision (ADR-135), whatever the control plane asks.
///
/// The deployment probe route is one of them: it runs whatever command it is
/// sent, so a worker that denies exec refuses exec health checks too, and a
/// deployment on it needs an HTTP, TCP or process check instead. Grouping the
/// routes under one `route_layer` keeps a new exec route from being added
/// without the gate. The managed-service exec route is in the group because it
/// runs the command line it is sent; maintenance goes through
/// [`service_handlers::operation::service_operation`].
fn container_exec_routes(
    exec_gate: crate::host_policy_gate::HostPolicyGate,
) -> Router<Arc<AgentState>> {
    Router::new()
        .route(
            "/agent/containers/{id}/exec",
            post(handlers::exec_container),
        )
        .route(
            "/agent/containers/{id}/health-exec",
            post(handlers::exec_health_probe),
        )
        .route(
            "/agent/containers/{id}/terminal",
            get(handlers::terminal_container),
        )
        .route("/agent/services/exec", post(service_handlers::service_exec))
        .route_layer(axum::middleware::from_fn_with_state(
            exec_gate,
            crate::host_policy_gate::refuse_when_denied,
        ))
}

/// What the control plane asks of a worker's images when it frees disk space:
/// which it owns, which names an upload left, and the removal of either.
fn image_cleanup_routes() -> Router<Arc<AgentState>> {
    Router::new()
        .route(
            temps_deployer::remote::REMOVE_IMAGES_PATH,
            post(handlers::remove_images),
        )
        .route(
            temps_deployer::remote::LIST_OWNED_IMAGES_PATH,
            post(handlers::list_owned_images),
        )
        .route(
            temps_deployer::remote::UPLOADED_IMAGE_NAMES_PATH,
            post(handlers::uploaded_image_names),
        )
        .route(
            temps_deployer::remote::REMOVE_IMAGE_NAMES_PATH,
            post(handlers::remove_image_names),
        )
}

/// Removing a service container: whatever one has the name, or only the one with
/// the ID the control plane knows it by.
fn service_removal_routes() -> Router<Arc<AgentState>> {
    Router::new()
        .route(
            "/agent/services/{name}",
            delete(service_handlers::remove_service),
        )
        .route(
            temps_service_protocol::removal::SERVICE_CONTAINER_ROUTE,
            delete(service_handlers::identified_removal::remove_service_container),
        )
}

/// Build the agent Axum router with authentication middleware.
#[allow(
    clippy::too_many_arguments,
    reason = "each argument is a distinct dependency the router's handlers share; the host policy is the eighth and has nothing to be grouped with"
)]
pub fn build_router(
    container_deployer: Arc<dyn ContainerDeployer>,
    image_builder: Arc<dyn ImageBuilder>,
    docker: Option<bollard::Docker>,
    config: &AgentConfig,
    network: SharedNetwork,
    platform: SharedPlatform,
    engines: AgentEngines,
    host_policy: temps_host_policy::LocalHostPolicy,
) -> Router {
    // ADR-048: the worker hosts sandboxes with the same Docker provider the
    // control plane uses for local ones.
    let sandbox_host = docker.clone().map(|docker| {
        let docker = Arc::new(docker);
        let provider = temps_sandbox_providers::docker::DockerSandboxProvider::new(
            docker.clone(),
            temps_sandbox_providers::docker::DockerSandboxConfig {
                control_plane_url: config.control_plane_url.clone(),
                // Bound exec output while Docker streams it, not after: the
                // exec response is cut to this size anyway.
                exec_output_limit: Some(temps_sandbox_providers::remote::WORKER_EXEC_OUTPUT_LIMIT),
                ..Default::default()
            },
        );
        #[cfg(target_os = "linux")]
        let provider = provider
            .with_service_access_root(config.compose_data_dir().join("service-access-mounts"));
        // Drives this node's sandboxes attach are mounted under its data
        // directory, with files owned by the sandbox user.
        let provider =
            provider.with_drives(Arc::new(temps_sandbox_providers::drives::DriveHost::new(
                &config.compose_data_dir(),
                temps_sandbox_providers::drives::DriveOwner {
                    uid: temps_agent_core::sandbox_user::SANDBOX_UID,
                    gid: temps_agent_core::sandbox_user::SANDBOX_GID,
                },
            )));
        let provider = Arc::new(provider);
        spawn_sandbox_quarantine(provider.clone(), config.node_name.clone());
        SandboxHost {
            provider,
            containers: docker,
        }
    });
    let sandbox_state = Arc::new(SandboxHostState::new(
        sandbox_host,
        config.sandbox_work_root(),
    ));
    let runtime_docker = docker.clone();
    let compose_state = Arc::new(
        crate::compose_handlers::ComposeHostState::new(
            docker.clone(),
            config.compose_data_dir(),
            network.host_bind_address.clone(),
            host_policy.clone(),
        )
        .with_node_hosts(temps_deployer::docker::node_endpoint_hosts(
            network.node_endpoint.clone(),
        )),
    );
    // Tests build the router outside a runtime.
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let compose_state = compose_state.clone();
        runtime.spawn(async move { compose_state.warn_about_removed_checkouts().await });
    }
    let state = Arc::new(AgentState {
        lifecycle_fence: Default::default(),
        container_deployer,
        service_runtime: engines.service_runtime,
        plugin_builder: engines.plugin_builder,
        image_builder,
        docker,
        overlay_bridge_address: network.overlay_bridge_address,
        overlay_peers: network.overlay_peers,
        platform,
        host_bind_address: network.host_bind_address,
    });
    let resource_limits = Arc::new(handlers::AgentResourceLimits::new());

    let auth = Arc::new(AgentAuth::new(&config.token));
    let sealed_requests = SealedRequestState::from_config(config);

    let runtime_health_routes = crate::runtime_health::router(runtime_docker, config, auth.clone());
    let worker_metrics_routes = crate::worker_metrics::router(config, auth.clone());
    let uptime_probe_routes = crate::uptime_probe::router(auth.clone(), sealed_requests.clone());

    let exec_gate = crate::host_policy_gate::HostPolicyGate::new(
        host_policy.clone(),
        temps_host_policy::HostCapability::ContainerExec,
    );
    // API routes — all protected by bearer token auth
    let api_routes = Router::new()
        // Container management routes
        .route("/agent/containers/deploy", post(handlers::deploy_container))
        .route(
            "/agent/v2/containers/deploy",
            post(handlers::deploy_container_v2),
        )
        .route(
            "/agent/v3/containers/deploy",
            post(handlers::deploy_container_v3),
        )
        .route(
            "/agent/containers/{id}/stop",
            post(handlers::stop_container),
        )
        .route(
            "/agent/containers/{id}/start",
            post(handlers::start_container),
        )
        .merge(container_exec_routes(exec_gate.clone()))
        .route("/agent/containers/{id}", delete(handlers::remove_container))
        .route(
            "/agent/containers/{id}/logs",
            get(handlers::get_container_logs),
        )
        .route(
            "/agent/containers/{id}/logs/stream",
            get(handlers::stream_container_logs),
        )
        .route(
            temps_deployer::remote::FILE_CAPABILITIES_PATH,
            get(handlers::get_file_capabilities),
        )
        .route(
            "/agent/containers/{id}/stats",
            get(handlers::get_container_stats),
        )
        .route(
            "/agent/containers/{id}/info",
            get(handlers::get_container_info),
        )
        .route("/agent/containers", get(handlers::list_containers))
        .route("/agent/images/import", post(handlers::import_image))
        .route("/agent/images/pull", post(handlers::pull_image))
        .route(
            "/agent/images/inspect",
            get(crate::build_handler::inspect_image),
        )
        .route(
            "/agent/images/build",
            post(crate::build_handler::build_image)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route(
            "/agent/plugins/build",
            post(crate::plugin_build_handler::build_plugin)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route(
            "/agent/images/export",
            get(crate::build_handler::export_image),
        )
        .route(
            "/agent/images/extract",
            get(crate::build_handler::extract_image_path),
        )
        .route(
            "/agent/images/fetch",
            post(crate::build_handler::fetch_registry_image),
        )
        .route("/agent/images/scan", post(crate::build_handler::scan_image))
        .route("/agent/images/{name}/exists", get(handlers::image_exists))
        .merge(image_cleanup_routes())
        .route("/agent/health", get(handlers::health_check))
        // Service management routes
        .route("/agent/services", post(service_handlers::create_service))
        .route("/agent/services", get(service_handlers::list_services))
        .route(
            "/agent/services/{name}/stop",
            post(service_handlers::stop_service),
        )
        .route(
            "/agent/services/{name}/start",
            post(service_handlers::start_service),
        )
        .merge(service_removal_routes())
        .route(
            "/agent/services/{name}/status",
            get(service_handlers::service_status),
        )
        // Not behind the container_exec gate as a whole: the agent builds
        // the command of each operation itself, and the handler checks the
        // container when the policy denies the capability (ADR-135 §5).
        .route(
            temps_service_protocol::SERVICE_OPERATION_PATH,
            post(service_handlers::operation::service_operation)
                .layer(axum::Extension(exec_gate.clone()))
                // This path is also `/agent/services/{name}` of a service whose
                // container is called `operation`, which has to stay removable.
                .delete(|state| {
                    service_handlers::remove_service(
                        state,
                        axum::extract::Path("operation".to_string()),
                    )
                }),
        )
        // ADR-055 Phase 4: databases created from their workload spec.
        .route(
            "/agent/services/workload",
            post(service_handlers::create_service_workload),
        )
        .route(
            "/agent/services/{name}/snapshot",
            get(service_handlers::service_snapshot),
        )
        // Read-only observation for the service page: runtime state,
        // resource samples and the Postgres WAL probe.
        .route(
            "/agent/services/{name}/runtime",
            get(crate::service_observe_handlers::service_runtime),
        )
        .route(
            "/agent/services/{name}/stats",
            get(crate::service_observe_handlers::service_stats),
        )
        .route(
            "/agent/services/wal-health",
            post(crate::service_observe_handlers::wal_health),
        )
        .route(
            "/agent/services/runtime-env",
            post(service_handlers::runtime_env),
        )
        .route(
            "/agent/services/runtime-env-preview",
            post(service_handlers::runtime_env_preview),
        )
        .route(
            "/agent/services/revoke-s3-access",
            post(service_handlers::revoke_s3_access),
        )
        .route(
            "/agent/services/health-probe",
            post(service_handlers::health_probe),
        );
    let api_routes = service_data_routes(api_routes)
        .route(
            "/agent/services/backup",
            post(service_handlers::backup_service),
        )
        .route(
            "/agent/services/restore",
            post(service_handlers::restore_service),
        )
        // Docker Compose stacks (see `compose_handlers`)
        .route(
            "/agent/compose/prepare",
            post(crate::compose_handlers::prepare)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route(
            "/agent/compose/deploy",
            post(crate::compose_handlers::deploy),
        )
        .route(
            "/agent/compose/teardown",
            post(crate::compose_handlers::teardown),
        )
        .route("/agent/compose/stop", post(crate::compose_handlers::stop))
        .route(
            "/agent/compose/discard",
            post(crate::compose_handlers::discard),
        )
        .route(
            "/agent/compose/prune-secrets",
            post(crate::compose_handlers::prune_secrets),
        )
        .route(
            "/agent/compose/remove-verified",
            post(crate::compose_handlers::remove_verified),
        )
        // Layers run outermost-last: authentication comes first, so only an
        // authenticated caller can make the agent decrypt anything.
        .layer(middleware::from_fn(open_sealed_requests))
        .layer(middleware::from_fn(require_agent_auth))
        .layer(Extension(auth.clone()))
        .layer(Extension(resource_limits))
        .layer(Extension(compose_state))
        .layer(Extension(sealed_requests.clone()))
        .with_state(state);

    let sandbox_routes = sandbox_router(sandbox_state, auth, sealed_requests);

    // Swagger UI — no auth required so it's accessible for documentation
    let mut api = AgentApiDoc::openapi();
    api.merge(crate::runtime_health::RuntimeHealthApiDoc::openapi());
    api.merge(crate::worker_metrics::WorkerMetricsApiDoc::openapi());
    api.merge(crate::uptime_probe::UptimeProbeApiDoc::openapi());
    let swagger_ui = SwaggerUi::new("/swagger-ui").url("/api-docs/openapi.json", api);

    api_routes
        .merge(sandbox_routes)
        .merge(runtime_health_routes)
        .merge(worker_metrics_routes)
        .merge(uptime_probe_routes)
        .merge(swagger_ui)
}

/// The agent's backup and in-place restore routes of a worker's services:
/// the control plane's own engines run on this node (ADR-099). Every body is
/// sealed, because it carries a credential (one scoped to the job, ADR-102).
fn service_data_routes(router: Router<Arc<AgentState>>) -> Router<Arc<AgentState>> {
    router
        .route(
            "/agent/services/data-backup",
            post(crate::service_data_handlers::data_backup),
        )
        .route(
            "/agent/services/data-restore",
            post(crate::service_data_handlers::data_restore),
        )
        .route(
            "/agent/services/postgres/walg-backup",
            post(crate::service_data_handlers::postgres_walg_backup),
        )
        .route(
            "/agent/services/postgres/walg-backup/outcome",
            post(crate::service_data_handlers::postgres_walg_backup_outcome),
        )
        .route(
            "/agent/services/postgres/walg-backup/cancel",
            post(crate::service_data_handlers::postgres_walg_backup_cancel),
        )
        .route(
            "/agent/services/postgres/cluster-walg-backup",
            post(crate::service_data_handlers::postgres_cluster_walg_backup),
        )
        .route(
            "/agent/services/postgres/walg-restore",
            post(crate::service_data_handlers::postgres_walg_restore),
        )
        .route(
            "/agent/services/restore/outcome",
            post(crate::service_data_handlers::worker_restore_outcome),
        )
        .route(
            "/agent/services/postgres/walg-archive",
            post(crate::service_data_handlers::postgres_walg_archive),
        )
        // The control plane's MariaDB engines, run on this node (ADR-099).
        .route(
            "/agent/services/mariadb/physical-backup",
            post(crate::service_mariadb_handlers::mariadb_physical_backup),
        )
        .route(
            "/agent/services/mariadb/dump-backup",
            post(crate::service_mariadb_handlers::mariadb_dump_backup),
        )
        .route(
            "/agent/services/mariadb/restore",
            post(crate::service_mariadb_handlers::mariadb_restore),
        )
        .route(
            "/agent/services/mariadb/binlog-archive",
            post(crate::service_mariadb_handlers::mariadb_binlog_archive),
        )
        .route(
            "/agent/services/postgres/walg-credentials",
            post(crate::service_data_handlers::postgres_walg_credentials),
        )
        .route(
            "/agent/services/mongodb/backup",
            post(crate::service_data_handlers::mongodb_backup),
        )
        .route(
            "/agent/services/mongodb/restore",
            post(crate::service_data_handlers::mongodb_restore),
        )
        .route(
            "/agent/services/redis/walg-backup",
            post(crate::service_data_handlers::redis_walg_backup),
        )
        .route(
            "/agent/services/redis/rdb-backup",
            post(crate::service_data_handlers::redis_rdb_backup),
        )
        .route(
            "/agent/services/redis/restore",
            post(crate::service_data_handlers::redis_restore),
        )
}

/// ADR-048 sandbox host API — same auth as every other agent route. File
/// and directory uploads travel base64-encoded in JSON and use upload slots.
/// Signed service-access policies have a separate eight MiB/two-slot budget;
/// other routes keep axum's two MiB default.
pub(crate) fn sandbox_router(
    sandbox_state: Arc<SandboxHostState>,
    auth: Arc<AgentAuth>,
    sealed_requests: Arc<SealedRequestState>,
) -> Router {
    let upload_slot =
        || middleware::from_fn_with_state(sandbox_state.clone(), sandbox_handlers::limit_uploads);
    Router::new()
        .route("/agent/sandboxes", post(sandbox_handlers::create_sandbox))
        .route(
            sandbox_handlers::service_access::PATH,
            post(sandbox_handlers::service_access::command).layer(
                axum::extract::DefaultBodyLimit::max(sandbox_handlers::service_access::BODY_LIMIT),
            ),
        )
        .route(
            "/agent/sandboxes/exec",
            post(sandbox_handlers::exec_sandbox),
        )
        .route(
            "/agent/sandboxes/exec-stream",
            post(sandbox_handlers::exec_sandbox_stream),
        )
        .route(
            "/agent/sandboxes/alive",
            post(sandbox_handlers::sandbox_alive),
        )
        .route(
            "/agent/sandboxes/read-file",
            post(sandbox_handlers::read_sandbox_file),
        )
        .route(
            "/agent/sandboxes/write-file",
            post(sandbox_handlers::write_sandbox_file)
                .layer(axum::extract::DefaultBodyLimit::max(
                    SANDBOX_UPLOAD_BODY_LIMIT,
                ))
                .layer(middleware::from_fn(open_sealed_uploads))
                .layer(upload_slot()),
        )
        .route(
            "/agent/sandboxes/write-directory",
            post(sandbox_handlers::write_sandbox_directory)
                .layer(axum::extract::DefaultBodyLimit::max(
                    SANDBOX_UPLOAD_BODY_LIMIT,
                ))
                .layer(middleware::from_fn(open_sealed_uploads))
                .layer(upload_slot()),
        )
        .route(
            "/agent/sandboxes/kill-processes",
            post(sandbox_handlers::kill_sandbox_processes),
        )
        .route(
            "/agent/sandboxes/destroy",
            post(sandbox_handlers::destroy_sandbox),
        )
        .route(
            "/agent/sandboxes/stop",
            post(sandbox_handlers::stop_sandbox),
        )
        .route(
            "/agent/sandboxes/start",
            post(sandbox_handlers::start_sandbox),
        )
        .route(
            "/agent/sandboxes/recover",
            post(sandbox_handlers::recover_sandbox),
        )
        .route(
            "/agent/sandboxes/release-orphaned",
            post(sandbox_handlers::release_orphaned_sandbox_resources),
        )
        .route(
            "/agent/sandboxes/status",
            post(sandbox_handlers::sandbox_status),
        )
        // ADR-055 phase 6: driver operations the control plane forwards.
        .route(
            "/agent/sandboxes/resize-disk",
            post(sandbox_handlers::resize_sandbox_disk),
        )
        .route(
            "/agent/sandboxes/egress-policy",
            post(sandbox_handlers::set_sandbox_egress_policy),
        )
        .route(
            "/agent/sandboxes/image-identity",
            post(sandbox_handlers::sandbox_image_identity),
        )
        .route(
            "/agent/sandboxes/image-prepare",
            post(sandbox_handlers::prepare_sandbox_image),
        )
        .route(
            "/agent/sandboxes/image-prepare-status",
            post(sandbox_handlers::sandbox_image_prepare_status),
        )
        .route(
            "/agent/sandboxes/image-remove",
            post(sandbox_handlers::remove_sandbox_image),
        )
        .route("/agent/drives/sync", post(sandbox_handlers::sync_drives))
        .route(
            "/agent/drives/capability",
            post(sandbox_handlers::drive_capability),
        )
        .route(
            "/agent/sandboxes/agent-runtime-check",
            post(sandbox_handlers::check_sandbox_agent_runtime),
        )
        .route(
            "/agent/sandboxes/recover-agent-harness",
            post(sandbox_handlers::recover_sandbox_agent_harness),
        )
        .route(
            "/agent/sandboxes/byte-channel",
            get(sandbox_handlers::open_sandbox_byte_channel),
        )
        .layer(middleware::from_fn_with_state(
            sandbox_state.clone(),
            sandbox_handlers::redact_host_paths,
        ))
        .layer(middleware::from_fn(open_sealed_requests))
        .layer(middleware::from_fn_with_state(
            sandbox_state.clone(),
            sandbox_handlers::service_access::limit,
        ))
        .layer(middleware::from_fn(require_agent_auth))
        .layer(Extension(auth))
        .layer(Extension(sealed_requests))
        .with_state(sandbox_state)
}

/// Stop sandboxes on this node whose network isolation predates the current
/// policy, as the control plane does for its own sandboxes at startup. They
/// are recreated (keeping their volumes) the next time they are used.
/// Off the critical path: the agent serves while this runs, and a failure
/// is logged, not fatal — the node still refuses to recover a stale sandbox
/// when it is next accessed. Then the data networks of sandboxes that no
/// longer exist are released, as best effort.
fn spawn_sandbox_quarantine(
    provider: Arc<temps_sandbox_providers::docker::DockerSandboxProvider>,
    node_name: String,
) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        tracing::warn!(
            node = %node_name,
            "No async runtime while building the agent router; skipping stale sandbox quarantine"
        );
        return;
    };
    runtime.spawn(async move {
        match provider.quarantine_stale_sandboxes().await {
            Ok(()) => tracing::info!(
                node = %node_name,
                "Validated the isolation policy of existing sandboxes on this node"
            ),
            Err(error) => tracing::warn!(
                node = %node_name,
                error = %error,
                "Could not validate the isolation policy of existing sandboxes on this node; \
                 stale sandboxes are still refused when they are next recovered"
            ),
        }
        // Data networks of sandboxes that no longer exist on this node.
        provider.release_orphaned_data_networks().await;
    });
}

/// Maximum number of consecutive heartbeat failures before escalating to error-level logging.
const HEARTBEAT_MAX_RETRIES: u32 = 3;
/// Beats (30s each) after which unchanged overlay addresses are sent again,
/// in case the control plane could not apply them the last time.
const OVERLAY_ADDRESSES_RESEND_BEATS: u32 = 20;
/// The shortest gap between a heartbeat and an early one sent because an
/// instance report changed (ADR-055 §7).
const EARLY_BEAT_MIN_GAP: Duration = Duration::from_secs(2);

/// Base delay for exponential backoff between heartbeat retries (doubled each attempt).
const HEARTBEAT_RETRY_BASE_DELAY: Duration = Duration::from_secs(2);

/// Maximum backoff delay between heartbeat retries.
const HEARTBEAT_RETRY_MAX_DELAY: Duration = Duration::from_secs(15);

/// The part of the control plane's heartbeat response the agent acts on.
#[derive(serde::Deserialize)]
struct HeartbeatAck {
    /// Absent from servers that predate it: read as "not recorded", so a
    /// report is resent rather than silently dropped.
    #[serde(default)]
    instances_accepted: bool,
    /// The labels sent are not the node's own until an operator approves them
    /// (ADR-124). Absent from servers that apply what a heartbeat reports.
    #[serde(default)]
    labels_pending: bool,
    /// Why the labels sent are not kept for approval either.
    #[serde(default)]
    labels_refused: Option<String>,
    /// The control plane's private server setting. Absent from servers that
    /// predate it, which have nothing to stop.
    #[serde(default)]
    private_server: bool,
}

/// Put the overlay addresses just listed into heartbeat `body`, with the
/// stamp of their listing ([`crate::observation::observe_all`]). The
/// heartbeat's retries resend this body, so a resent report carries the
/// stamp of its listing and the control plane can tell it from a newer one.
fn add_overlay_addresses(
    body: &mut serde_json::Value,
    addresses: &[crate::overlay_addresses::OverlayAddress],
    listed: &temps_service_protocol::ObservationStamp,
) {
    body["overlay_addresses"] = serde_json::json!(addresses);
    body["overlay_addresses_observed"] = serde_json::json!(listed);
}

/// What a successful heartbeat's response says, or `None` for one that cannot
/// be read: nothing it carried counts as recorded then.
fn heartbeat_ack(body: &[u8]) -> Option<HeartbeatAck> {
    serde_json::from_slice(body).ok()
}

/// Heartbeats between re-checks of an already-known container platform.
///
/// At the 30s heartbeat interval this is ~10 minutes. The daemon behind
/// `DOCKER_HOST` can be repointed or replaced while the agent runs, and a node
/// advertising a stale architecture gets images it cannot execute.
const PLATFORM_RECHECK_BEATS: u32 = 20;

/// Spawn a background task that sends heartbeats to the control plane every 30 seconds.
///
/// On transient failures, retries up to `HEARTBEAT_MAX_RETRIES` times with exponential
/// backoff before giving up for this interval. This prevents a brief network blip from
/// causing the control plane to mark the node as offline (90s stale threshold).
///
/// The first successful heartbeat includes a full container inventory so the control
/// plane can reconcile stale DB records against actual Docker state (e.g., after a crash).
#[allow(clippy::too_many_arguments)]
fn spawn_heartbeat_loop(
    config: &AgentConfig,
    container_deployer: Arc<dyn temps_deployer::ContainerDeployer>,
    platform: SharedPlatform,
    docker: Option<bollard::Docker>,
    health: crate::network_sync::HealthSlots,
    docker_socket_grant: DockerSocketGrant,
    wakers: HeartbeatWakers,
    resolver_address: Arc<std::sync::RwLock<Option<std::net::IpAddr>>>,
    labels_settings: crate::labels::LabelsSettings,
    host_policy_advertisement: temps_host_policy::HostPolicyAdvertisement,
) {
    let HeartbeatWakers {
        mesh_listener,
        node_runtime,
        node_removed,
    } = wakers;
    // Where the agent records that its node was removed (F-node-7).
    let marker_dir = labels_settings.data_dir.clone();
    let control_plane_url = config.control_plane_url.clone();
    let heartbeat_client = crate::control_plane_client_builder(config);
    let node_id = config.node_id;
    let token = config.token.clone();
    // ADR-091: labels saved in agent.json are reloaded while the agent runs
    // (`temps agent labels set`); a change wakes the heartbeat. `kept_sender`
    // holds the channel open when nothing reloads.
    let enrollment = crate::labels::Enrollment {
        node_id: config.node_id,
        control_plane_url: config.control_plane_url.clone(),
    };
    let (mut labels_rx, kept_sender) =
        crate::labels::watch_labels(&labels_settings, config.labels.clone(), enrollment.clone());
    let mut accepted_labels = crate::labels::AcceptedLabels::new(labels_settings, enrollment);
    // ADR 045: advertise this host's own grant so the control plane can gate
    // placement up front instead of discovering mid-deploy that the node would
    // have deployed the project without the socket. Snapshotted once at
    // startup, like the grant itself — the list cannot change without a
    // restart, so recomputing it per beat would only invite drift.
    let docker_socket_projects = docker_socket_grant.to_vec();

    tokio::spawn(async move {
        let _kept_sender = kept_sender;
        // Strict TLS — the worker→control-plane heartbeat carries the
        // node's auth token. A MitM with a self-signed cert here would
        // capture the token and impersonate this worker. There is no
        // opt-in: `AppSettings.insecure_tls` is server-side only.
        let client = match heartbeat_client.timeout(Duration::from_secs(10)).build() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("Failed to build heartbeat HTTP client: {}", e);
                return;
            }
        };

        let heartbeat_url = format!(
            "{}/api/internal/nodes/{}/heartbeat",
            control_plane_url, node_id
        );

        // Software RAID + drive SMART health (#1618). The control plane
        // stores it as this node's `node.raid_*` / `node.drive_*` metrics and
        // evaluates the same disk-health alert rules it seeds for itself.
        // `smartctl` runs in the cache's own background task, never inline.
        let drive_health =
            temps_metrics::collector::disk_health::DriveHealthCache::new("/sys/block");

        let mut interval = tokio::time::interval(Duration::from_secs(30));
        let mut consecutive_failures: u32 = 0;
        let mut removal_watch = crate::node_removed::RemovalWatch::default();
        let mut inventory_sent = false;
        let mut beats_since_platform_check: u32 = 0;
        // Occupied ranges the control plane acknowledged last (ADR 056):
        // they are sent only when they differ.
        let mut occupied_sent: Option<Vec<temps_network::occupied::OccupiedRange>> = None;
        // Overlay addresses the control plane accepted last: sent when they
        // change, and again every `OVERLAY_ADDRESSES_RESEND_BEATS` beats so a
        // write the control plane failed to apply is retried.
        let mut addresses_sent: Option<Vec<crate::overlay_addresses::OverlayAddress>> = None;
        let mut beats_since_addresses_sent: u32 = 0;
        let mut capacity_sampler = CapacitySampler::new();
        let mut resolver_coverage =
            temps_deployer::resolver_coverage::ResolverCoverage::for_node(node_id);

        let mut last_beat: Option<tokio::time::Instant> = None;

        loop {
            tokio::select! {
                _ = interval.tick() => {}
                // Report a new mesh listener at once: a control plane that
                // reaches this node only through the mesh dials the
                // registered address until it hears of it.
                _ = mesh_listener.changed() => {
                    tracing::info!(
                        node_id,
                        mesh_listener = ?mesh_listener.get(),
                        "the agent API's mesh listener changed; sending a heartbeat now"
                    );
                }
                // ADR-091: labels changed in agent.json are reported at
                // once, so `temps agent labels set` can confirm them.
                Ok(()) = labels_rx.changed() => {
                    tracing::info!(node_id, "labels changed; sending a heartbeat now");
                    if let Some(last) = last_beat {
                        let gap = last.elapsed();
                        if gap < EARLY_BEAT_MIN_GAP {
                            tokio::time::sleep(EARLY_BEAT_MIN_GAP - gap).await;
                        }
                    }
                }
                // ADR-055 §7: a changed instance report is sent early rather
                // than up to 30 s late, but never more often than once per
                // `EARLY_BEAT_MIN_GAP`.
                _ = instance_reports_changed(node_runtime.as_deref()) => {
                    if let Some(last) = last_beat {
                        let gap = last.elapsed();
                        if gap < EARLY_BEAT_MIN_GAP {
                            tokio::time::sleep(EARLY_BEAT_MIN_GAP - gap).await;
                        }
                    }
                }
            }
            last_beat = Some(tokio::time::Instant::now());

            let mut capacity = capacity_sampler.sample().await;
            // ADR-135: this worker's effective denials, for the control
            // plane's views. Information only: this agent enforces its own
            // file whatever the control plane believes about it.
            host_policy_advertisement.write_to(&mut capacity);
            // ADR-119 D3: an edge's cache counters ride in `capacity`, like
            // every other agent-derived figure the console shows.
            if let Some(stats) = crate::public_ingress::edge_cache_stats() {
                if let (Some(fields), Ok(stats)) =
                    (capacity.as_object_mut(), serde_json::to_value(stats))
                {
                    fields.insert("edge_cache".to_string(), stats);
                }
            }
            // Where the agent API is served on the WireGuard mesh: what lets
            // the control plane call this node through the mesh (an agent
            // that never reports it keeps being called at its registered
            // address).
            if let (Some(value), Some(fields)) = (
                mesh_listener.get().heartbeat_value(),
                capacity.as_object_mut(),
            ) {
                fields.insert(
                    temps_core::node_address::AGENT_MESH_LISTENER_KEY.to_string(),
                    value,
                );
            }
            // A Mac worker says so (ADR 090): the console labels it and shows
            // it asleep rather than broken while the Mac sleeps.
            if let (Some(host), Some(fields)) = (
                crate::mac_worker::heartbeat_host(),
                capacity.as_object_mut(),
            ) {
                fields.insert(temps_core::node_address::AGENT_HOST_KEY.to_string(), host);
            }
            // Whether `<env>.<project>.temps.local` names, which resolve to
            // this node's bridge, are actually served here, and why not.
            if let (Some(proxy), Some(fields)) = (
                crate::internal_routing::heartbeat_value(),
                capacity.as_object_mut(),
            ) {
                fields.insert(crate::internal_routing::HEARTBEAT_KEY.to_string(), proxy);
            }
            // The node runtime's reports: only those that changed since the
            // last accepted beat.
            let instance_reports = match &node_runtime {
                Some(runtime) => {
                    capacity["node_capabilities"] = serde_json::json!([
                        crate::node_runtime::STATE_STREAM_CAPABILITY,
                        temps_workload::stream::READ_ONLY_ROOT_CAPABILITY,
                    ]);
                    runtime.pending_reports().await
                }
                None => Vec::new(),
            };

            // Platform discovery can fail at startup — the agent often boots
            // alongside the Docker daemon — so retry here until it answers.
            // Reporting the agent binary's architecture instead would be a
            // confident wrong answer whenever the daemon differs, and the
            // control plane would schedule on it.
            //
            // A known platform is also re-checked periodically: `DOCKER_HOST`
            // can be repointed, or the daemon replaced, under a running agent.
            // Without this the node would keep advertising its old
            // architecture indefinitely and receive images it can no longer
            // run. One `docker info` every ~10 minutes is negligible next to
            // that failure mode.
            let known_platform = read_platform(&platform);
            let due_for_recheck = beats_since_platform_check >= PLATFORM_RECHECK_BEATS;
            let reported_platform = if known_platform.is_none() || due_for_recheck {
                beats_since_platform_check = 0;
                match detect_agent_platform(docker.as_ref()).await {
                    Some(discovered) => {
                        match known_platform.as_deref() {
                            None => tracing::info!(
                                node_id,
                                platform = %discovered,
                                "Container platform resolved on retry"
                            ),
                            Some(previous) if previous != discovered => tracing::warn!(
                                node_id,
                                previous,
                                platform = %discovered,
                                "Docker daemon architecture changed under a running agent; \
                                 reporting the new platform"
                            ),
                            Some(_) => {}
                        }
                        store_platform(&platform, discovered.clone());
                        Some(discovered)
                    }
                    // The daemon stopped answering. Keep reporting the last
                    // confirmed value rather than dropping to unknown: it was
                    // true as of the last successful check, and a node whose
                    // daemon is down fails its health checks anyway.
                    None => known_platform,
                }
            } else {
                beats_since_platform_check += 1;
                known_platform
            };

            let current = labels_rx.borrow_and_update().clone();
            accepted_labels.sending(&current);
            let labels = current.labels;
            let mut body = serde_json::json!({
                "capacity": capacity,
                "labels": labels,
                // Sent on EVERY beat, including as an empty array: "this node
                // grants nothing" is a fact the scheduler must be able to act
                // on, and an operator who *removes* a grant and restarts the
                // agent needs the control plane to stop placing that project
                // here on the next beat rather than at the next re-join.
                "docker_socket_projects": docker_socket_projects,
            });
            // `architecture` goes out on EVERY beat once known, not just at
            // registration: it's how a node upgraded from a pre-multi-arch
            // agent (which left the column NULL) becomes schedulable with
            // confidence, and how a re-pointed DOCKER_HOST is picked up
            // without re-joining. While unknown the field is omitted, and the
            // control plane leaves the stored value untouched.
            if let Some(platform) = reported_platform {
                body["architecture"] = serde_json::json!(platform);
            }
            if let Some(ingress) = crate::public_ingress::health() {
                body["public_ingress"] = serde_json::to_value(ingress).unwrap_or_default();
            }
            if !instance_reports.is_empty() {
                match serde_json::to_value(&instance_reports) {
                    Ok(v) => body["instances"] = v,
                    Err(e) => tracing::warn!(
                        node_id = node_id,
                        error = %e,
                        "Failed to serialize instance reports for heartbeat"
                    ),
                }
            }

            // DNS resolver health (ADR-024), published by the network-sync
            // loop on every tick. `None` until that loop has ticked at
            // least once for this node (startup, or a single-host node
            // that never gets a compute_cidr allocation and so never
            // touches cluster DNS at all) — omitted from the body in that
            // case, same treatment as `architecture` above.
            let dns_snapshot = health.dns.read().ok().and_then(|guard| guard.clone());
            if let Some(health) = dns_snapshot {
                match serde_json::to_value(&health) {
                    Ok(v) => body["dns_resolver"] = v,
                    Err(e) => tracing::warn!(
                        node_id = node_id,
                        error = %e,
                        "Failed to serialize DNS resolver health for heartbeat"
                    ),
                }
            }

            // Deployments whose containers were created before this node's
            // cluster resolver was up, and so cannot resolve
            // `*.temps.local` until they are redeployed. Sent on every beat,
            // empty while the resolver is down or cluster DNS is off, so the
            // control plane never keeps a stale list.
            if let Some(docker) = docker.as_ref() {
                let resolver = resolver_address.read().ok().and_then(|slot| *slot);
                let without = match resolver {
                    Some(resolver) => {
                        match resolver_coverage
                            .deployments_without(docker, resolver)
                            .await
                        {
                            Ok(ids) => Some(ids),
                            Err(e) => {
                                tracing::warn!(
                                    node_id,
                                    error = %e,
                                    "Could not check which deployments have the cluster resolver"
                                );
                                None
                            }
                        }
                    }
                    None => Some(Vec::new()),
                };
                if let Some(ids) = without {
                    body["deployments_without_resolver"] = serde_json::json!(ids);
                }
            }

            // Omitted when nothing is readable (not Linux, no /proc/mdstat
            // and no drive reading yet), like `dns_resolver` above.
            let disk_health =
                temps_metrics::collector::disk_health::DiskHealthReport::read(&drive_health).await;
            if !disk_health.is_empty() {
                match serde_json::to_value(&disk_health) {
                    Ok(v) => body["disk_health"] = v,
                    Err(e) => tracing::warn!(
                        node_id = node_id,
                        error = %e,
                        "Failed to serialize disk health for heartbeat"
                    ),
                }
            }

            // Cross-node overlay state and this host's occupied ranges
            // (ADR 056), published by the network-sync loop. Both omitted
            // until it ran; the ranges also when unchanged since last sent.
            let overlay_snapshot = health
                .overlay
                .read()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            if let Some(overlay) = &overlay_snapshot.overlay {
                body["overlay"] = serde_json::json!(overlay);
            }
            // ADR 062: the network ID this node follows, from the first poll
            // on, so the control plane knows it can change the cluster's.
            if let Some(vni) = overlay_snapshot.vxlan_vni {
                body["overlay_vxlan_vni"] = serde_json::json!(vni);
            }
            let occupied_to_send = overlay_snapshot
                .occupied_ranges
                .filter(|ranges| occupied_sent.as_ref() != Some(ranges));
            if let Some(ranges) = &occupied_to_send {
                body["occupied_ranges"] = serde_json::json!(ranges);
            }

            // Container overlay addresses, which a Docker restart can change
            // under the records the control plane holds.
            beats_since_addresses_sent = beats_since_addresses_sent.saturating_add(1);
            let mut addresses_to_send = None;
            // Taken before listing: an answer made after it is not covered
            // by this beat's report.
            let answers_mark = crate::observation::answers_mark();
            if let Some(docker) = docker.as_ref() {
                // Stamped as listed, in the order of every read of one
                // container ([`crate::observation::observe_all`]). Bounded: a
                // Docker busy with one container skips the addresses for this
                // beat (the next one sends them), never the heartbeat.
                match crate::observation::observe_all(crate::overlay_addresses::collect(docker))
                    .await
                {
                    Ok((Ok(addresses), stamp)) => {
                        // Also unchanged ones when a status or create answer
                        // named another address since the last report: the
                        // control plane may have published that one.
                        if addresses_sent.as_ref() != Some(&addresses)
                            || beats_since_addresses_sent >= OVERLAY_ADDRESSES_RESEND_BEATS
                            || crate::observation::answered_other_since_report()
                        {
                            add_overlay_addresses(&mut body, &addresses, &stamp);
                            addresses_to_send = Some(addresses);
                        }
                    }
                    Ok((Err(e), _)) => tracing::warn!(
                        node_id,
                        error = %e,
                        "Could not list container overlay addresses for the heartbeat"
                    ),
                    Err(e) => tracing::warn!(
                        node_id,
                        error = %e,
                        "This heartbeat goes without container overlay addresses; a later \
                         one sends them"
                    ),
                }
            }

            // On the first heartbeat (agent startup/reconnect), include a full
            // container inventory so the control plane can reconcile stale state.
            if !inventory_sent {
                match container_deployer.list_containers().await {
                    Ok(containers) => {
                        // Only include temps-managed containers
                        let managed: Vec<_> = containers
                            .into_iter()
                            .filter(|c| {
                                c.labels
                                    .get("sh.temps.managed")
                                    .map(|v| v == "true")
                                    .unwrap_or(false)
                            })
                            .map(|c| {
                                serde_json::json!({
                                    "container_id": c.container_id,
                                    "container_name": c.container_name,
                                })
                            })
                            .collect();
                        body["containers"] = serde_json::json!(managed);
                        tracing::info!(
                            node_id = node_id,
                            count = managed.len(),
                            "Including container inventory in heartbeat for reconciliation"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            node_id = node_id,
                            "Failed to list containers for inventory: {}",
                            e
                        );
                    }
                }
            }

            let mut attempt = 0;
            let mut succeeded = false;

            loop {
                match client
                    .post(&heartbeat_url)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await
                {
                    Ok(response) => {
                        let status = response.status();
                        // Every answer goes through the removal watch, a
                        // retryable server error included (F-node-7).
                        let answer_body = response.bytes().await;
                        let answer = removal_watch.answer(
                            status.as_u16(),
                            answer_body.as_deref().unwrap_or_default(),
                            attempt < HEARTBEAT_MAX_RETRIES,
                        );
                        match answer {
                            crate::node_removed::HeartbeatAnswer::Accepted => {
                                if consecutive_failures > 0 {
                                    tracing::info!(
                                        node_id = node_id,
                                        previous_failures = consecutive_failures,
                                        "Heartbeat recovered after {} consecutive failure(s)",
                                        consecutive_failures
                                    );
                                }
                                consecutive_failures = 0;
                                succeeded = true;
                                if body.get("containers").is_some() {
                                    inventory_sent = true;
                                }
                                let ack = match &answer_body {
                                    Ok(bytes) => heartbeat_ack(bytes),
                                    Err(e) => {
                                        tracing::warn!(
                                            node_id = node_id,
                                            error = %e,
                                            "Failed to read the heartbeat response; instance reports will be resent"
                                        );
                                        None
                                    }
                                };
                                if let (Some(runtime), Some(_)) =
                                    (&node_runtime, body.get("instances"))
                                {
                                    // The runtime suppresses a report it believes
                                    // delivered until it changes, so only a server
                                    // that says it recorded them makes them sent;
                                    // otherwise they ride the next beat again.
                                    let accepted =
                                        ack.as_ref().is_some_and(|ack| ack.instances_accepted);
                                    if accepted {
                                        runtime.mark_sent(&instance_reports);
                                    } else {
                                        tracing::debug!(
                                    node_id = node_id,
                                    count = instance_reports.len(),
                                    "Control plane did not acknowledge the instance reports; resending them next heartbeat"
                                );
                                    }
                                }
                                if let Some(ranges) = occupied_to_send.clone() {
                                    occupied_sent = Some(ranges);
                                }
                                if let Some(addresses) = addresses_to_send.clone() {
                                    crate::observation::report_accepted(&addresses, answers_mark);
                                    addresses_sent = Some(addresses);
                                    beats_since_addresses_sent = 0;
                                }
                                if let Some(ack) = &ack {
                                    temps_core::outbound::set_private_server(ack.private_server);
                                    if let Some(reason) = &ack.labels_refused {
                                        tracing::warn!(node_id, %reason, "the control plane refuses these labels");
                                    }
                                    let answer = crate::labels::LabelsAnswer {
                                        awaiting_approval: ack.labels_pending,
                                        refused: ack.labels_refused.clone(),
                                    };
                                    accepted_labels.accepted(&labels, answer).await;
                                }
                                tracing::debug!(
                                    node_id = node_id,
                                    "Heartbeat sent to control plane"
                                );
                                break;
                            }
                            crate::node_removed::HeartbeatAnswer::Retry => {
                                // Server errors are retryable
                                attempt += 1;
                                let delay = std::cmp::min(
                                    HEARTBEAT_RETRY_BASE_DELAY * 2u32.saturating_pow(attempt - 1),
                                    HEARTBEAT_RETRY_MAX_DELAY,
                                );
                                tracing::warn!(
                                    node_id = node_id,
                                    attempt = attempt,
                                    status = %status,
                                    retry_in_ms = delay.as_millis() as u64,
                                    "Heartbeat failed with server error, retrying"
                                );
                                tokio::time::sleep(delay).await;
                            }
                            crate::node_removed::HeartbeatAnswer::NodeRemoved => {
                                stop_for_removed_node(
                                    node_id,
                                    &control_plane_url,
                                    marker_dir.as_deref(),
                                    node_removed.as_ref(),
                                );
                                return;
                            }
                            crate::node_removed::HeartbeatAnswer::Failed => {
                                // Client error (4xx) or exhausted retries — don't retry
                                tracing::warn!(
                                    node_id = node_id,
                                    status = %status,
                                    "Heartbeat failed with status {}",
                                    status
                                );
                                break;
                            }
                        }
                    }
                    Err(e) if attempt < HEARTBEAT_MAX_RETRIES => {
                        // Network errors are retryable
                        attempt += 1;
                        let delay = std::cmp::min(
                            HEARTBEAT_RETRY_BASE_DELAY * 2u32.saturating_pow(attempt - 1),
                            HEARTBEAT_RETRY_MAX_DELAY,
                        );
                        tracing::warn!(
                            node_id = node_id,
                            attempt = attempt,
                            retry_in_ms = delay.as_millis() as u64,
                            "Heartbeat network error, retrying: {}",
                            e
                        );
                        tokio::time::sleep(delay).await;
                    }
                    Err(e) => {
                        tracing::warn!(
                            node_id = node_id,
                            attempts = attempt + 1,
                            "Heartbeat failed after {} attempt(s): {}",
                            attempt + 1,
                            e
                        );
                        break;
                    }
                }
            }

            if !succeeded {
                consecutive_failures += 1;
                if consecutive_failures >= 3 {
                    tracing::error!(
                        node_id = node_id,
                        consecutive_failures = consecutive_failures,
                        "Heartbeat has failed {} consecutive times — node may be marked offline",
                        consecutive_failures
                    );
                }
            }
        }
    });
}

/// Stop the agent: its node was removed from the control plane (F-node-7).
/// Records it in the data directory, so a restarted agent stops at once, says
/// so once at error level, and tells the server to stop.
fn stop_for_removed_node(
    node_id: i32,
    control_plane_url: &str,
    marker_dir: Option<&std::path::Path>,
    node_removed: Option<&tokio::sync::watch::Sender<bool>>,
) {
    if let Some(dir) = marker_dir {
        if let Err(error) = crate::node_removed::record(dir, node_id, control_plane_url) {
            tracing::warn!(
                node_id,
                dir = %dir.display(),
                %error,
                "Could not record that this node was removed; a restarted agent will find out \
                 again from its heartbeats"
            );
        }
    }
    tracing::error!(
        node_id,
        "{}",
        crate::node_removed::removal_explanation(node_id, control_plane_url)
    );
    if let Some(node_removed) = node_removed {
        // No receiver means the server already stopped.
        let _ = node_removed.send(true);
    }
}

/// Run `serve` until it ends, or until `node_removed` says the control plane
/// removed node `node_id` (F-node-7). A sender that went away without saying
/// so stops nothing.
async fn serve_until_node_removed(
    serve: impl std::future::Future<Output = Result<(), crate::AgentError>>,
    mut node_removed: tokio::sync::watch::Receiver<bool>,
    node_id: i32,
    control_plane_url: &str,
) -> Result<(), crate::AgentError> {
    let removed = async {
        // The guard `wait_for` returns is dropped before any other await,
        // so this future stays `Send`.
        let said_removed = node_removed.wait_for(|removed| *removed).await.is_ok();
        if !said_removed {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        result = serve => result,
        () = removed => Err(crate::AgentError::NodeRemoved {
            node_id,
            control_plane_url: control_plane_url.to_string(),
        }),
    }
}

/// Resolve the container platform this agent can actually run images for.
///
/// The source of truth is the Docker **daemon** (`docker info`), not this
/// process: an agent may drive a daemon over `DOCKER_HOST`, or a
/// QEMU-emulated `docker:dind`, whose architecture differs from the binary's.
/// Placing an image is decided by the daemon, so that is what we report.
///
/// Returns `None` when the daemon can't be reached or doesn't report an
/// architecture. That is deliberate: falling back to the agent binary's
/// architecture would be a *confident wrong answer* whenever the two differ
/// (`DOCKER_HOST`, an emulated daemon), and the control plane trusts a
/// reported platform — it would schedule an incompatible image and both
/// compatibility checks would pass against the bogus value. "Unknown" is
/// handled safely upstream (assume compatible, log it as unverified), and the
/// heartbeat loop keeps retrying until the daemon answers.
pub async fn detect_agent_platform(docker: Option<&bollard::Docker>) -> Option<String> {
    let Some(docker) = docker else {
        tracing::warn!(
            "No Docker client available; this node will not report a container platform \
             and the control plane cannot verify image compatibility for it"
        );
        return None;
    };

    match docker.info().await {
        Ok(info) => {
            let os = info.os_type.unwrap_or_else(|| "linux".to_string());
            match info.architecture {
                Some(arch) => Some(temps_deployer::platform::normalize_platform(&os, &arch)),
                None => {
                    tracing::warn!("Docker daemon reported no architecture; will retry");
                    None
                }
            }
        }
        Err(e) => {
            tracing::warn!("Could not read Docker daemon info ({}); will retry", e);
            None
        }
    }
}

/// Shortest gap between two CPU refreshes that sysinfo reports meaningfully.
/// Refreshing sooner returns the previous reading (or ~0).
const CPU_MIN_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

/// Samples this host's CPU/memory/disk for the heartbeat `capacity` payload.
///
/// What can send a heartbeat ahead of the 30-second interval.
struct HeartbeatWakers {
    /// The agent API's mesh listener; a change is reported at once.
    mesh_listener: crate::mesh_listener::SharedMeshListener,
    /// The node runtime (ADR-055 §7), when the state stream is enabled; a
    /// changed instance report is sent early.
    node_runtime: Option<Arc<temps_workload_node::NodeRuntime>>,
    /// Set once the control plane says this node was removed (F-node-7):
    /// the agent server stops.
    node_removed: Option<tokio::sync::watch::Sender<bool>>,
}

/// Resolves when the node runtime has a changed instance report to send;
/// never, when this node has no runtime.
async fn instance_reports_changed(runtime: Option<&temps_workload_node::NodeRuntime>) {
    match runtime {
        Some(runtime) => runtime.reports_changed.notified().await,
        None => std::future::pending().await,
    }
}

/// CPU usage is a delta between two refreshes, so the `System` must outlive a
/// single reading: the previous implementation built a fresh `System` per beat
/// and refreshed once, which always reported ~0% and made any CPU alert
/// useless. Holding it across beats makes `cpu_percent` the average load over
/// the heartbeat interval, which is also the right signal to alert on (a
/// 30-second mean rather than an instantaneous spike).
struct CapacitySampler {
    /// `None` on a platform sysinfo does not support; CPU, memory and core
    /// count are then reported as 0.
    sys: Option<sysinfo::System>,
    last_cpu_refresh: std::time::Instant,
}

impl CapacitySampler {
    fn new() -> Self {
        let mut sys = sysinfo::System::new()
            .inspect_err(|error| {
                tracing::warn!(%error, "Could not read host CPU and memory; reporting 0");
            })
            .ok();
        if let Some(sys) = sys.as_mut() {
            sys.refresh_cpu_all();
        }
        Self {
            sys,
            last_cpu_refresh: std::time::Instant::now(),
        }
    }

    /// Collect one reading. Waits out the remainder of
    /// [`CPU_MIN_REFRESH_INTERVAL`] first, which only ever matters for the
    /// very first beat (the heartbeat interval is far longer).
    async fn sample(&mut self) -> serde_json::Value {
        let since_last = self.last_cpu_refresh.elapsed();
        if since_last < CPU_MIN_REFRESH_INTERVAL {
            tokio::time::sleep(CPU_MIN_REFRESH_INTERVAL - since_last).await;
        }
        let (cpu_percent, memory_used, memory_total, cpu_cores) = match self.sys.as_mut() {
            Some(sys) => {
                sys.refresh_cpu_usage();
                sys.refresh_memory();
                (
                    sys.global_cpu_usage(),
                    sys.used_memory(),
                    sys.total_memory(),
                    sys.cpus().len(),
                )
            }
            None => (0.0, 0, 0, 0),
        };
        self.last_cpu_refresh = std::time::Instant::now();

        // Use only the root mount point to avoid double-counting overlapping mounts
        let (disk_used, disk_total) = sysinfo::Disks::new_with_refreshed_list()
            .inspect_err(|error| {
                tracing::warn!(%error, "Could not list mounted disks; reporting 0 disk space");
            })
            .ok()
            .and_then(|disks| {
                disks
                    .iter()
                    .find(|d| d.mount_point() == std::path::Path::new("/"))
                    .map(|d| (d.total_space() - d.available_space(), d.total_space()))
            })
            .unwrap_or((0, 0));

        serde_json::json!({
            "cpu_percent": cpu_percent,
            "memory_used_bytes": memory_used,
            "memory_total_bytes": memory_total,
            "disk_used_bytes": disk_used,
            "disk_total_bytes": disk_total,
            // ADR-055 §5: the scheduler deducts `system_reserved`
            // (millicores) from the node's CPU capacity, and an enforcing
            // node counts reservations against it. Only the core count makes
            // that possible.
            "cpu_cores": cpu_cores,
        })
    }
}

fn validate_agent_transport(config: &AgentConfig) -> Result<(), crate::AgentError> {
    if !config.require_mtls {
        return Ok(());
    }
    if !config.control_plane_url.starts_with("https://") {
        return Err(crate::AgentError::TlsConfig {
            context: "validate control-plane transport".to_string(),
            reason: format!(
                "mTLS is required but control_plane_url '{}' is not HTTPS",
                config.control_plane_url
            ),
        });
    }
    if config.tls_cert_path.is_none()
        || config.tls_key_path.is_none()
        || config.cluster_ca_path.is_none()
    {
        return Err(crate::AgentError::TlsConfig {
            context: "validate required agent identity".to_string(),
            reason: "mTLS is required but tls_cert_path, tls_key_path, and cluster_ca_path are not all configured".to_string(),
        });
    }
    Ok(())
}

/// Options of [`start_agent_server_with`].
#[derive(Clone)]
pub struct AgentServerOptions {
    /// Run the node runtime and advertise the `state_stream` capability
    /// (ADR-055 §7). Off, the agent is driven through `/agent/*` only, as
    /// before; `temps agent --disable-state-stream` is the rollback.
    pub state_stream: bool,
    pub engines: AgentEngines,
    /// Where the reported labels come from, and whether they are reloaded
    /// from `agent.json` (ADR-091). The default reloads nothing.
    pub labels: crate::labels::LabelsSettings,
    /// What this worker refuses whatever the control plane asks (ADR-135),
    /// loaded by the binary from this machine's host policy file before the
    /// agent starts. The agent enforces it at each execution site and
    /// advertises it in its heartbeat.
    pub host_policy: temps_host_policy::LocalHostPolicy,
}

impl AgentServerOptions {
    pub fn new(engines: AgentEngines, host_policy: temps_host_policy::LocalHostPolicy) -> Self {
        Self {
            state_stream: true,
            engines,
            labels: crate::labels::LabelsSettings::default(),
            host_policy,
        }
    }
}

/// The heavy code a worker calls but does not build: the database engines and
/// the plugin compiler. The binary that starts the agent passes them in.
#[derive(Clone)]
pub struct AgentEngines {
    pub service_runtime: Arc<dyn temps_service_protocol::NodeServiceRuntime>,
    pub plugin_builder: Arc<dyn crate::plugin_build_handler::PluginContainerBuilder>,
}

/// Start the agent server. This blocks until the server shuts down.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors start_agent_server_with's dependencies plus the engines and the host policy that become its options"
)]
pub async fn start_agent_server(
    container_deployer: Arc<dyn ContainerDeployer>,
    image_builder: Arc<dyn ImageBuilder>,
    docker: Option<bollard::Docker>,
    config: AgentConfig,
    network: SharedNetwork,
    docker_socket_grant: DockerSocketGrant,
    engines: AgentEngines,
    host_policy: temps_host_policy::LocalHostPolicy,
) -> Result<(), crate::AgentError> {
    start_agent_server_with(
        container_deployer,
        image_builder,
        docker,
        config,
        network,
        docker_socket_grant,
        AgentServerOptions::new(engines, host_policy),
    )
    .await
}

/// [`start_agent_server`] with [`AgentServerOptions`].
pub async fn start_agent_server_with(
    container_deployer: Arc<dyn ContainerDeployer>,
    image_builder: Arc<dyn ImageBuilder>,
    docker: Option<bollard::Docker>,
    config: AgentConfig,
    network: SharedNetwork,
    docker_socket_grant: DockerSocketGrant,
    options: AgentServerOptions,
) -> Result<(), crate::AgentError> {
    validate_agent_transport(&config)?;

    // Resolve the daemon's platform up front when possible. A failure here is
    // not fatal and not cached as a wrong answer: the heartbeat loop retries
    // until the daemon responds.
    let platform: SharedPlatform = Arc::new(std::sync::Mutex::new(
        detect_agent_platform(docker.as_ref()).await,
    ));
    match read_platform(&platform) {
        Some(known) => tracing::info!(
            node = %config.node_name,
            platform = %known,
            "Agent container platform detected"
        ),
        None => tracing::warn!(
            node = %config.node_name,
            "Container platform not detected yet; will retry on each heartbeat. \
             Until then the control plane cannot verify image compatibility for this node."
        ),
    }

    // `network.host_bind_address` is the same slot `container_deployer`
    // publishes app-container ports on (never "0.0.0.0" — see
    // AgentConfig::private_address); the network-sync loop moves it to the
    // mesh address for a node that joined with a public one, and both app
    // deploys and agent-API services follow it.
    let router = build_router(
        container_deployer.clone(),
        image_builder,
        docker.clone(),
        &config,
        network.clone(),
        platform.clone(),
        options.engines.clone(),
        options.host_policy.clone(),
    );
    // ADR-095: the resolver's report and test resolution. The same slot
    // goes to the network-sync loop, which starts the resolver.
    let agent_dns: crate::dns_report::SharedAgentDns = Arc::default();
    let router = router.merge(crate::dns_report::router(
        agent_dns.clone(),
        Arc::new(AgentAuth::new(&config.token)),
    ));

    // Shared DNS resolver health (ADR-024) and overlay report (ADR 056)
    // slots. Written by the network-sync loop below on every tick, read by
    // the heartbeat loop so the control plane learns resolver and overlay
    // health without an operator SSHing in to read logs. Live for the
    // agent's process lifetime, same as `platform`.
    let health = crate::network_sync::HealthSlots {
        dns_report: agent_dns,
        ..Default::default()
    };

    // This node's mesh address (published by the network-sync loop) and the
    // address the agent API is served on over the mesh (reported by the
    // heartbeat). Only an mTLS agent ever serves there; see `mesh_listener`.
    let (mesh_address_tx, mesh_address_rx) =
        tokio::sync::watch::channel(crate::mesh_listener::MeshAddress::Unknown);
    let mesh_listener: crate::mesh_listener::SharedMeshListener = Arc::default();

    // The node runtime (ADR-055 §7). Without it, or when it cannot start,
    // the capability is not advertised and the control plane keeps using
    // `/agent/*` for this node.
    let node_runtime = match (&docker, options.state_stream) {
        (Some(docker), true) => match crate::node_runtime::spawn(
            &config,
            docker.clone(),
            network.host_bind_address.clone(),
            network.overlay_bridge_address.clone(),
            network.overlay_peers.clone(),
            network.node_endpoint.clone(),
        ) {
            Ok(runtime) => Some(runtime),
            Err(e) => {
                tracing::warn!(
                    node_id = config.node_id,
                    "The node runtime did not start; this node is driven through /agent/* \
                     only: {e}"
                );
                None
            }
        },
        (None, true) => {
            tracing::info!(
                node_id = config.node_id,
                "No Docker daemon; the node runtime is not started"
            );
            None
        }
        (_, false) => {
            tracing::info!(
                node_id = config.node_id,
                "The state stream is disabled; this node is driven through /agent/* only"
            );
            None
        }
    };

    // This node's PostgreSQL HA primary endpoints, for the apps it runs.
    match &docker {
        Some(docker) => crate::primary_endpoint_sync::start(
            &config,
            Arc::new(docker.clone()),
            network.node_endpoint.clone(),
        ),
        None => tracing::info!(
            node_id = config.node_id,
            "No Docker daemon; this node serves no PostgreSQL HA primary endpoints"
        ),
    }

    // Set by the heartbeat loop once the control plane says this node was
    // removed (F-node-7); the server below then stops.
    let (node_removed_tx, node_removed_rx) = tokio::sync::watch::channel(false);

    // Start heartbeat background loop (with deployer for container inventory on first beat)
    spawn_heartbeat_loop(
        &config,
        container_deployer.clone(),
        platform,
        docker,
        health.clone(),
        docker_socket_grant,
        HeartbeatWakers {
            mesh_listener: mesh_listener.clone(),
            node_runtime,
            node_removed: Some(node_removed_tx),
        },
        network.overlay_bridge_address.clone(),
        options.labels.clone(),
        temps_host_policy::HostPolicyAdvertisement::of(options.host_policy.policy()),
    );

    // Start the multi-host network sync loop. Failures here NEVER stop the
    // agent — when this node has no compute_cidr allocated (single-host
    // cluster, or simply not yet allocated), the loop is a no-op. When a
    // compute_cidr is allocated, the loop bootstraps the overlay and keeps
    // peers reconciled. `temps join` semantics are unchanged either way.
    crate::network_sync::spawn(
        &config,
        network.overlay_bridge_address,
        network.overlay_peers,
        health,
        network.host_bind_address,
        container_deployer,
        mesh_address_tx,
        network.dns_policy,
    );

    let listener = tokio::net::TcpListener::bind(&config.listen_address)
        .await
        .map_err(|e| {
            crate::AgentError::ServerError(format!(
                "Failed to bind to {}: {}",
                config.listen_address, e
            ))
        })?;

    tracing::info!(
        address = %config.listen_address,
        node = %config.node_name,
        node_id = config.node_id,
        swagger_ui = format!(
            "{}://{}/swagger-ui/",
            if config.require_mtls { "https" } else { "http" },
            config.listen_address
        ),
        "Temps agent server started"
    );

    // Serve mutual TLS when the node has been provisioned with certs
    // (ADR-020 WS-2.1). A newly enrolled node is fail-closed: it must never
    // silently downgrade to plaintext because a path was lost or a config was
    // only partially written. Explicit legacy configs may still use HTTP until
    // they are re-enrolled.
    match (
        config.tls_cert_path.as_ref(),
        config.tls_key_path.as_ref(),
        config.cluster_ca_path.as_ref(),
    ) {
        (Some(cert), Some(key), Some(ca)) => {
            tracing::info!(
                cert = %cert.display(),
                "Agent serving with mutual TLS (control-plane client cert verified against cluster CA)"
            );
            let server_config = std::sync::Arc::new(build_tls_server_config(cert, key, ca)?);
            // The same router, TLS configuration and auth on the mesh
            // address, for a control plane that reaches this node only
            // through the mesh. Never for the plaintext branch below.
            crate::mesh_listener::spawn(
                router.clone(),
                server_config.clone(),
                config.listen_address.clone(),
                mesh_address_rx,
                mesh_listener,
            );
            serve_until_node_removed(
                serve_mtls(listener, router, server_config),
                node_removed_rx,
                config.node_id,
                &config.control_plane_url,
            )
            .await?;
        }
        (None, None, None) if !config.require_mtls => {
            tracing::warn!(
                "Agent serving legacy plaintext HTTP; re-enroll this node to enable mTLS"
            );
            let serve = async {
                axum::serve(listener, router).await.map_err(|e| {
                    crate::AgentError::ServerError(format!("Agent server error: {}", e))
                })
            };
            serve_until_node_removed(
                serve,
                node_removed_rx,
                config.node_id,
                &config.control_plane_url,
            )
            .await?;
        }
        _ => {
            return Err(crate::AgentError::TlsConfig {
                context: "validate required agent identity".to_string(),
                reason: "mTLS is required but tls_cert_path, tls_key_path, and cluster_ca_path are not all configured".to_string(),
            });
        }
    }

    Ok(())
}

/// Build a rustls `ServerConfig` that serves the node's leaf cert and requires
/// the client (the control plane) to present a certificate chaining to the
/// cluster CA (ADR-020 WS-2.1).
pub(crate) fn build_tls_server_config(
    cert_path: &std::path::Path,
    key_path: &std::path::Path,
    ca_path: &std::path::Path,
) -> Result<rustls::ServerConfig, crate::AgentError> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::io::BufReader;

    let tls_err = |context: &str, reason: String| crate::AgentError::TlsConfig {
        context: context.to_string(),
        reason,
    };

    let cert_bytes =
        std::fs::read(cert_path).map_err(|e| tls_err("read leaf cert", e.to_string()))?;
    let cert_chain: Vec<CertificateDer<'static>> =
        rustls_pemfile::certs(&mut BufReader::new(&cert_bytes[..]))
            .collect::<Result<_, _>>()
            .map_err(|e| tls_err("parse leaf cert", e.to_string()))?;
    if cert_chain.is_empty() {
        return Err(tls_err("parse leaf cert", "no certificates found".into()));
    }

    let key_bytes = std::fs::read(key_path).map_err(|e| tls_err("read node key", e.to_string()))?;
    let key: PrivateKeyDer<'static> =
        rustls_pemfile::private_key(&mut BufReader::new(&key_bytes[..]))
            .map_err(|e| tls_err("parse node key", e.to_string()))?
            .ok_or_else(|| tls_err("parse node key", "no private key found".into()))?;

    let ca_bytes = std::fs::read(ca_path).map_err(|e| tls_err("read cluster CA", e.to_string()))?;
    let ca_certs: Vec<CertificateDer<'static>> =
        rustls_pemfile::certs(&mut BufReader::new(&ca_bytes[..]))
            .collect::<Result<_, _>>()
            .map_err(|e| tls_err("parse cluster CA", e.to_string()))?;
    let mut roots = rustls::RootCertStore::empty();
    for c in ca_certs {
        roots
            .add(c)
            .map_err(|e| tls_err("add cluster CA root", e.to_string()))?;
    }
    // A non-empty root store is required; an empty/garbage CA fails here rather
    // than silently allowing any client.
    let verifier = rustls::server::WebPkiClientVerifier::builder(std::sync::Arc::new(roots))
        .build()
        .map_err(|e| tls_err("build client-cert verifier", e.to_string()))?;

    rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(cert_chain, key)
        .map_err(|e| tls_err("build server config", e.to_string()))
}

/// Hand-rolled accept loop that TLS-terminates each connection and drives the
/// axum router over hyper with WebSocket-upgrade support (the agent exposes a
/// terminal WS route, so `serve_connection_with_upgrades` is required). Mirrors
/// the pattern in `temps-plugin-sdk/src/runtime.rs`.
/// Whether a failed TLS accept is a peer that closed the connection before
/// sending anything, rather than a handshake that went wrong.
fn closed_before_handshake(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::UnexpectedEof
}

pub(crate) async fn serve_mtls(
    listener: tokio::net::TcpListener,
    router: Router,
    server_config: std::sync::Arc<rustls::ServerConfig>,
) -> Result<(), crate::AgentError> {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tower::Service;

    let acceptor = tokio_rustls::TlsAcceptor::from(server_config);

    loop {
        let (stream, _peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                tracing::error!("agent: failed to accept connection: {}", e);
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let router = router.clone();
        tokio::spawn(async move {
            let tls_stream = match acceptor.accept(stream).await {
                Ok(s) => s,
                Err(e) if closed_before_handshake(&e) => {
                    // A connection opened and closed without sending a byte:
                    // the control plane's reachability probe (mesh status)
                    // or a port scan, not a rejected client.
                    tracing::debug!("agent: connection closed before the TLS handshake: {}", e);
                    return;
                }
                Err(e) => {
                    // Rejected client (missing/invalid cert) or handshake error.
                    tracing::warn!("agent: TLS handshake rejected: {}", e);
                    return;
                }
            };
            let socket = TokioIo::new(tls_stream);
            let hyper_service =
                hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let mut router = router.clone();
                    async move { router.call(req).await }
                });
            if let Err(err) = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(socket, hyper_service)
                .await
            {
                let msg = err.to_string();
                if !msg.contains("shutting down") {
                    tracing::warn!("agent: connection error: {}", msg);
                }
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The overlay report carries the stamp of its listing, not of when it
    /// is sent: a retry resends the same stamp, and the next listing gets a
    /// newer one.
    #[test]
    fn an_overlay_report_is_stamped_once_when_listed() {
        let addresses = vec![crate::overlay_addresses::OverlayAddress {
            container_name: "postgres-appdb".to_string(),
            ip: "10.0.4.12".to_string(),
        }];
        let mut body = serde_json::json!({});
        add_overlay_addresses(&mut body, &addresses, &crate::observation::next());
        let sent: temps_service_protocol::ObservationStamp =
            serde_json::from_value(body["overlay_addresses_observed"].clone()).unwrap();
        // What a retry sends is this same body.
        let resent: temps_service_protocol::ObservationStamp = serde_json::from_slice(
            &serde_json::to_vec(&body["overlay_addresses_observed"]).unwrap(),
        )
        .unwrap();
        assert_eq!(resent, sent);
        assert_eq!(body["overlay_addresses"][0]["ip"], "10.0.4.12");

        let mut next = serde_json::json!({});
        add_overlay_addresses(&mut next, &addresses, &crate::observation::next());
        let listed_again: temps_service_protocol::ObservationStamp =
            serde_json::from_value(next["overlay_addresses_observed"].clone()).unwrap();
        assert!(listed_again.is_newer_than(&sent));
    }

    /// F-node-7: once the heartbeat loop says the node was removed, the
    /// server stops with an error that explains it, and the marker is
    /// written so a restarted agent stops too.
    #[tokio::test]
    async fn the_server_stops_once_its_node_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, rx) = tokio::sync::watch::channel(false);
        let url = "https://cp.example.test";
        let serving = tokio::spawn(async move {
            serve_until_node_removed(
                std::future::pending::<Result<(), crate::AgentError>>(),
                rx,
                4,
                url,
            )
            .await
        });

        stop_for_removed_node(4, url, Some(dir.path()), Some(&tx));

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), serving)
            .await
            .expect("the server stops")
            .expect("joined");
        let error = result.expect_err("stopped for the removed node");
        assert!(
            matches!(&error, crate::AgentError::NodeRemoved { node_id: 4, .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("temps agent leave"), "{error}");
        assert!(crate::node_removed::recorded(dir.path(), 4, url).is_some());
    }

    /// A heartbeat loop that ends without saying the node was removed (its
    /// sender dropped) does not stop the server.
    #[tokio::test]
    async fn a_dropped_sender_does_not_stop_the_server() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        drop(tx);
        let result = serve_until_node_removed(
            async {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                Ok(())
            },
            rx,
            4,
            "https://cp.example.test",
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
    }

    /// What a TLS accept fails with when the peer sends `bytes` and closes.
    async fn accept_error_after(bytes: &[u8]) -> std::io::Error {
        use tokio::io::AsyncWriteExt;
        temps_core::tls_provider::install_default();
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["agent.test".to_string()]).unwrap();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(signing_key.serialize_der().into()),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let bytes = bytes.to_vec();
        let client = tokio::spawn(async move {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream.write_all(&bytes).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        let (stream, _) = listener.accept().await.unwrap();
        let Err(error) = acceptor.accept(stream).await else {
            panic!("the handshake cannot succeed");
        };
        client.await.unwrap();
        error
    }

    #[tokio::test]
    async fn a_bare_connect_is_not_reported_as_a_rejected_handshake() {
        // The control plane's mesh status opens and closes a connection to
        // check the agent is reachable: logged at debug, not as a warning.
        assert!(closed_before_handshake(&accept_error_after(b"").await));
        // A client that sent something that is not TLS still warns.
        let garbage = accept_error_after(b"GET / HTTP/1.1\r\n\r\n").await;
        assert!(!closed_before_handshake(&garbage), "{garbage:?}");
    }

    #[test]
    fn labels_wait_for_approval_only_when_the_server_says_so() {
        let pending = |body: &[u8]| heartbeat_ack(body).map(|ack| ack.labels_pending);
        assert_eq!(
            pending(br#"{"status":"ok","labels_pending":true}"#),
            Some(true)
        );
        // A server that applies what a heartbeat reports.
        assert_eq!(pending(br#"{"status":"ok"}"#), Some(false));
        assert_eq!(pending(b"<html>bad gateway</html>"), None);

        let refused = |body: &[u8]| heartbeat_ack(body).and_then(|ack| ack.labels_refused);
        assert_eq!(refused(br#"{"labels_pending":true}"#), None);
        assert_eq!(
            refused(br#"{"labels_pending":false,"labels_refused":"too many"}"#).as_deref(),
            Some("too many")
        );
    }

    #[test]
    fn a_node_is_private_only_when_the_server_says_so() {
        let private = |body: &[u8]| heartbeat_ack(body).map(|ack| ack.private_server);
        assert_eq!(private(br#"{"private_server":true}"#), Some(true));
        // A server that predates the setting.
        assert_eq!(private(br#"{"status":"ok"}"#), Some(false));
        // Unreadable: the caller keeps what it last heard.
        assert_eq!(private(b"<html>bad gateway</html>"), None);
    }

    #[test]
    fn instance_reports_count_as_sent_only_when_the_server_recorded_them() {
        let instance_reports_acknowledged =
            |body: &[u8]| heartbeat_ack(body).is_some_and(|ack| ack.instances_accepted);
        assert!(instance_reports_acknowledged(
            br#"{"status":"ok","message":"Heartbeat received","instances_accepted":true}"#
        ));
        // The server could not record them: resend.
        assert!(!instance_reports_acknowledged(
            br#"{"status":"ok","message":"Heartbeat received","instances_accepted":false}"#
        ));
        // A server that predates the acknowledgement: resend.
        assert!(!instance_reports_acknowledged(
            br#"{"status":"ok","message":"Heartbeat received"}"#
        ));
        // An unreadable body: resend.
        assert!(!instance_reports_acknowledged(b"<html>bad gateway</html>"));
        assert!(!instance_reports_acknowledged(b""));
    }

    pub(crate) fn test_agent_config(require_mtls: bool) -> AgentConfig {
        AgentConfig {
            listen_address: "127.0.0.1:3100".to_string(),
            token: "secret".to_string(),
            node_name: "worker-1".to_string(),
            control_plane_url: "https://control.example.com".to_string(),
            node_id: 1,
            labels: serde_json::json!({}),
            dns_data_dir: std::path::PathBuf::from("/tmp/temps-dns"),
            tls_cert_path: None,
            tls_key_path: None,
            cluster_ca_path: None,
            require_mtls,
            underlay_dev: None,
            underlay_mtu: None,
            private_address: None,
            public_ingress_address: None,
            public_ingress_http_port: 80,
            public_ingress_https_port: 443,
            public_ingress_private_key: None,
            ingress: None,
            mesh_key_dir: std::path::PathBuf::from("/tmp/temps-wireguard"),
            wg_endpoint: None,
            control_plane_trust: Some(crate::ControlPlaneTrust::PublicRoots),
            control_plane_legacy_cert_path: None,
            join_url: None,
            overlay_network_name: None,
        }
    }

    /// ADR-091 end to end on the agent side: `temps agent labels set`
    /// rewrites agent.json, and the running heartbeat loop reports the new
    /// labels to the control plane without a restart, then records them.
    #[tokio::test]
    async fn a_label_change_in_agent_json_reaches_the_control_plane_without_a_restart() {
        let beats: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let recorded = beats.clone();
        let control_plane = Router::new().route(
            "/api/internal/nodes/{id}/heartbeat",
            post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorded = recorded.clone();
                async move {
                    // As a control plane whose operator has not approved the
                    // dedicated role.
                    let pending = body["labels"].get("temps.sh/role").is_some();
                    recorded.lock().unwrap().push(body);
                    axum::Json(serde_json::json!({"status": "ok", "labels_pending": pending}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, control_plane).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let agent_json = dir.path().join("agent.json");
        let saved = |labels: &str| {
            format!(r#"{{"node_id":1,"control_plane_url":"{url}","labels":{labels}}}"#)
        };
        std::fs::write(&agent_json, saved(r#"{"zone":"a"}"#)).unwrap();
        let mut config = test_agent_config(false);
        config.node_id = 1;
        config.control_plane_url = url.clone();
        config.labels = serde_json::json!({"zone": "a"});
        // Nothing answers here: the inventory listing fails and is skipped.
        let deployer = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "worker-1".into(),
            )
            .unwrap(),
        );
        spawn_heartbeat_loop(
            &config,
            deployer,
            Arc::new(std::sync::Mutex::new(None)),
            None,
            Default::default(),
            DockerSocketGrant::default(),
            HeartbeatWakers {
                mesh_listener: Default::default(),
                node_runtime: None,
                node_removed: None,
            },
            Default::default(),
            crate::labels::LabelsSettings {
                origin: crate::labels::LabelsOrigin::AgentJson,
                data_dir: Some(dir.path().to_path_buf()),
            },
            // ADR-135: what this worker's host policy denies rides in every beat.
            temps_host_policy::HostPolicyAdvertisement {
                denied_capabilities: vec!["container_exec".into()],
                pinned_compose_checks: vec!["privileged".into()],
            },
        );

        let accepted = |labels: serde_json::Value| {
            let dir = dir.path().to_path_buf();
            async move {
                tokio::time::timeout(Duration::from_secs(25), async {
                    loop {
                        if crate::labels::read_status(&dir)
                            .is_some_and(|status| status.labels == labels)
                        {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                })
                .await
                .expect("the control plane received these labels and the agent recorded them")
            }
        };
        accepted(serde_json::json!({"zone": "a"})).await;
        let first_beats = beats.lock().unwrap().len();

        std::fs::write(
            &agent_json,
            saved(r#"{"zone":"a","temps.sh/role":"dedicated"}"#),
        )
        .unwrap();
        let wanted = serde_json::json!({"zone": "a", "temps.sh/role": "dedicated"});
        accepted(wanted.clone()).await;
        let beats = beats.lock().unwrap();
        // Sent early, not at the next 30-second tick.
        assert!(beats.len() > first_beats);
        assert_eq!(beats.last().unwrap()["labels"], wanted);
        // Every beat advertises the host policy in `capacity` (ADR-135).
        for beat in beats.iter() {
            assert_eq!(
                beat["capacity"]["host_policy"],
                serde_json::json!({
                    "denied_capabilities": ["container_exec"],
                    "pinned_compose_checks": ["privileged"],
                })
            );
        }
        let status = crate::labels::read_status(dir.path()).unwrap();
        assert_eq!(status.origin, crate::labels::LabelsOrigin::AgentJson);
        assert!(status.awaiting_approval);
        assert_eq!(status.node_id, 1);
        assert_eq!(status.control_plane_url.as_deref(), Some(url.as_str()));
    }

    #[test]
    fn required_mtls_rejects_missing_identity() {
        let error = validate_agent_transport(&test_agent_config(true)).unwrap_err();
        assert!(matches!(
            error,
            crate::AgentError::TlsConfig { ref context, .. }
                if context == "validate required agent identity"
        ));
    }

    #[test]
    fn required_mtls_rejects_plaintext_control_plane_url() {
        let mut config = test_agent_config(true);
        config.control_plane_url = "http://10.0.0.1:3000".to_string();
        config.tls_cert_path = Some("node.pem".into());
        config.tls_key_path = Some("node.key".into());
        config.cluster_ca_path = Some("ca.pem".into());
        let error = validate_agent_transport(&config).unwrap_err();
        assert!(matches!(
            error,
            crate::AgentError::TlsConfig { ref context, .. }
                if context == "validate control-plane transport"
        ));
    }

    #[test]
    fn explicit_legacy_transport_remains_available() {
        let mut config = test_agent_config(false);
        config.control_plane_url = "http://10.0.0.1:3000".to_string();
        assert!(validate_agent_transport(&config).is_ok());
    }

    /// The heartbeat feeds CPU alerts, so every field must be present and
    /// numeric, and CPU must be a valid percentage on every beat -- including
    /// the first, which previously read a cold sample.
    #[tokio::test]
    async fn capacity_sampler_reports_numeric_fields_with_a_valid_cpu_percent() {
        let mut sampler = CapacitySampler::new();

        for _ in 0..2 {
            let capacity = sampler.sample().await;
            for key in [
                "cpu_percent",
                "memory_used_bytes",
                "memory_total_bytes",
                "disk_used_bytes",
                "disk_total_bytes",
            ] {
                assert!(
                    capacity.get(key).is_some_and(serde_json::Value::is_number),
                    "capacity is missing numeric field '{key}': {capacity}"
                );
            }
            let cpu = capacity["cpu_percent"].as_f64().unwrap_or(-1.0);
            assert!(
                (0.0..=100.0).contains(&cpu),
                "cpu_percent out of range: {cpu}"
            );
            assert!(capacity["memory_total_bytes"].as_u64().unwrap_or(0) > 0);
        }
    }

    /// With no Docker client we cannot know the daemon's architecture, and
    /// guessing the agent binary's would be a confident wrong answer whenever
    /// the two differ (`DOCKER_HOST`, an emulated daemon). The control plane
    /// trusts a reported platform, so "unknown" must stay unknown.
    #[tokio::test]
    async fn test_detect_agent_platform_is_unknown_without_docker() {
        assert_eq!(detect_agent_platform(None).await, None);
    }

    /// The reported platform must come from the **daemon**: an agent can drive
    /// a daemon over `DOCKER_HOST` (or an emulated one) whose architecture
    /// differs from the binary's, and it is the daemon that decides whether an
    /// image can run.
    #[tokio::test]
    async fn test_detect_agent_platform_reads_the_daemon() {
        let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker daemon not responding, skipping");
            return;
        }

        let reported = detect_agent_platform(Some(&docker))
            .await
            .expect("a reachable daemon must report a platform");

        let info = docker.info().await.expect("docker info");
        let expected = temps_deployer::platform::normalize_platform(
            &info.os_type.unwrap_or_else(|| "linux".to_string()),
            &info.architecture.expect("daemon architecture"),
        );

        assert_eq!(
            reported, expected,
            "the agent must report the daemon's platform"
        );
        // Whatever we report has to survive the canonicalization the control
        // plane applies before storing it, or the node would be recorded with
        // a spelling that never matches an image platform.
        assert_eq!(
            reported,
            temps_deployer::platform::canonicalize_platform(&reported)
        );
    }

    /// A known platform is re-checked periodically. `DOCKER_HOST` can be
    /// repointed, or the daemon replaced, under a running agent — a node that
    /// keeps advertising its old architecture would be sent images it can no
    /// longer execute.
    #[test]
    fn test_platform_recheck_cadence_is_bounded() {
        // ~10 minutes at the 30s heartbeat interval: frequent enough that a
        // swapped daemon is noticed, rare enough to be free.
        assert_eq!(PLATFORM_RECHECK_BEATS, 20);

        // Mirrors the loop's decision, which re-detects when the platform is
        // unknown OR the counter is due.
        let due = |beats: u32, known: bool| !known || beats >= PLATFORM_RECHECK_BEATS;

        assert!(
            due(0, false),
            "unknown platform must be retried immediately"
        );
        assert!(
            !due(1, true),
            "a known platform is not re-checked every beat"
        );
        assert!(!due(PLATFORM_RECHECK_BEATS - 1, true));
        assert!(due(PLATFORM_RECHECK_BEATS, true), "re-check must come due");
    }

    /// A daemon that stops answering must not drop the node back to "unknown":
    /// the last confirmed value was true as of the last check, and a node whose
    /// daemon is down fails its health checks anyway.
    #[test]
    fn test_a_failed_recheck_keeps_the_last_known_platform() {
        let slot: SharedPlatform = Arc::new(std::sync::Mutex::new(Some("linux/arm64".to_string())));
        let known = read_platform(&slot);

        // What the loop does when re-detection returns None.
        let reported = match None::<String> {
            Some(discovered) => Some(discovered),
            None => known,
        };

        assert_eq!(reported.as_deref(), Some("linux/arm64"));
        assert_eq!(read_platform(&slot).as_deref(), Some("linux/arm64"));
    }

    /// An undiscovered platform must not be reported as a fact. The heartbeat
    /// omits the field entirely so the control plane leaves whatever it has
    /// alone, instead of overwriting a known architecture with a guess.
    #[test]
    fn test_unknown_platform_is_omitted_from_the_heartbeat_body() {
        let slot: SharedPlatform = Arc::new(std::sync::Mutex::new(None));
        assert_eq!(read_platform(&slot), None);

        let mut body = serde_json::json!({ "capacity": {}, "labels": {} });
        if let Some(platform) = read_platform(&slot) {
            body["architecture"] = serde_json::json!(platform);
        }
        assert!(
            body.get("architecture").is_none(),
            "an unknown platform must not be sent at all: {body}"
        );

        // Once discovered it is reported, and stays reported.
        store_platform(&slot, "linux/arm64".to_string());
        assert_eq!(read_platform(&slot).as_deref(), Some("linux/arm64"));
        if let Some(platform) = read_platform(&slot) {
            body["architecture"] = serde_json::json!(platform);
        }
        assert_eq!(body["architecture"], serde_json::json!("linux/arm64"));
    }

    /// Every sandbox host route, as the control plane's client calls it.
    const SANDBOX_ROUTES: [&str; 25] = [
        "/agent/drives/sync",
        "/agent/drives/capability",
        "/agent/sandboxes/service-access",
        "/agent/sandboxes",
        "/agent/sandboxes/exec",
        "/agent/sandboxes/exec-stream",
        "/agent/sandboxes/alive",
        "/agent/sandboxes/read-file",
        "/agent/sandboxes/write-file",
        "/agent/sandboxes/write-directory",
        "/agent/sandboxes/kill-processes",
        "/agent/sandboxes/destroy",
        "/agent/sandboxes/stop",
        "/agent/sandboxes/start",
        "/agent/sandboxes/recover",
        "/agent/sandboxes/release-orphaned",
        "/agent/sandboxes/status",
        "/agent/sandboxes/resize-disk",
        "/agent/sandboxes/egress-policy",
        "/agent/sandboxes/image-identity",
        "/agent/sandboxes/image-prepare",
        "/agent/sandboxes/image-prepare-status",
        "/agent/sandboxes/image-remove",
        "/agent/sandboxes/agent-runtime-check",
        "/agent/sandboxes/recover-agent-harness",
    ];
    const UPLOAD_ROUTES: [&str; 2] = [
        "/agent/sandboxes/write-file",
        "/agent/sandboxes/write-directory",
    ];

    fn sandbox_app() -> (Router, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(SandboxHostState::new(None, root.path().to_path_buf()));
        (
            sandbox_router(
                state,
                Arc::new(AgentAuth::new("secret")),
                Arc::new(SealedRequestState {
                    key: crate::sealed_requests::NodeRequestKey::fixed(None),
                    node_name: "test-node".to_string(),
                }),
            ),
            root,
        )
    }

    fn post_json(
        route: &str,
        token: Option<&str>,
        body: Vec<u8>,
    ) -> axum::http::Request<axum::body::Body> {
        let mut request = axum::http::Request::post(route)
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            request = request.header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        request.body(axum::body::Body::from(body)).unwrap()
    }

    /// The deploy routes and sandbox routes as the agent really mounts them:
    /// authentication first, then the seal, then the handler.
    fn sealed_test_app(private_key: Option<String>) -> Router {
        let remote = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "no-io".into(),
            )
            .unwrap(),
        );
        let mut config = test_agent_config(false);
        config.public_ingress_private_key = private_key;
        build_router(
            remote.clone(),
            remote,
            None,
            &config,
            SharedNetwork {
                overlay_bridge_address: Default::default(),
                overlay_peers: Default::default(),
                host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
                dns_policy: temps_node_dns::open_dns_policy_slot(),
                node_endpoint: Default::default(),
            },
            Default::default(),
            AgentEngines {
                service_runtime: crate::test_engines::service_runtime(),
                plugin_builder: crate::test_engines::plugin_builder(),
            },
            temps_host_policy::LocalHostPolicy::unrestricted(),
        )
    }

    fn sealed_request(
        path: &str,
        token: Option<&str>,
        body: Vec<u8>,
    ) -> axum::http::Request<axum::body::Body> {
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri(path)
            .header(
                axum::http::header::CONTENT_TYPE,
                temps_core::sealed_request::SEALED_REQUEST_CONTENT_TYPE,
            );
        if let Some(token) = token {
            request = request.header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        request.body(axum::body::Body::from(body)).unwrap()
    }

    /// The operation route shares its path with a service whose container is
    /// called `operation`: removing that service still reaches the removal.
    #[tokio::test]
    async fn a_service_called_operation_can_still_be_removed() {
        use tower::ServiceExt;
        let token = test_agent_config(false).token;
        let mut answers = Vec::new();
        for name in ["operation", "orders"] {
            let request = axum::http::Request::delete(format!("/agent/services/{name}"))
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap();
            let response = sealed_test_app(None).oneshot(request).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            answers.push((status, body));
        }
        assert_ne!(answers[0].0, axum::http::StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(answers[0], answers[1]);
    }

    #[tokio::test]
    async fn sealed_requests_are_authenticated_then_opened_then_handled_on_every_router() {
        use axum::http::StatusCode;
        use temps_core::sealed_request::NodeSealing;
        use tower::ServiceExt;
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let token = test_agent_config(false).token;
        for path in [
            "/agent/containers/deploy",
            "/agent/v2/containers/deploy",
            "/agent/services",
            "/agent/services/exec",
            "/agent/services/operation",
            "/agent/services/workload",
            "/agent/services/wal-health",
            "/agent/services/data-backup",
            "/agent/services/data-restore",
            "/agent/services/restore/outcome",
            "/agent/services/mariadb/physical-backup",
            "/agent/services/mariadb/dump-backup",
            "/agent/services/mariadb/restore",
            "/agent/services/mariadb/binlog-archive",
            "/agent/sandboxes",
            "/agent/sandboxes/exec",
            "/agent/sandboxes/write-file",
            "/agent/sandboxes/write-directory",
            "/agent/images/pull",
        ] {
            let sealed = NodeSealing::Key(public.clone())
                .seal("test-node", path, br#"{"not":"a valid request"}"#)
                .unwrap();

            // No token: refused before anything is decrypted.
            let response = sealed_test_app(Some(private.clone()))
                .oneshot(sealed_request(path, None, sealed.clone()))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");

            // Authenticated: opened, and the handler's own validation answers.
            // Without the seal being opened this would be 415 or 400.
            let response = sealed_test_app(Some(private.clone()))
                .oneshot(sealed_request(path, Some(&token), sealed))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{path}"
            );
        }
    }

    /// A restore this node never received (or ran before its agent
    /// restarted) is reported as unknown, not as running or failed: the
    /// control plane must not guess its outcome.
    #[tokio::test]
    async fn a_restore_outcome_the_node_never_recorded_is_unknown() {
        use axum::http::StatusCode;
        use temps_core::sealed_request::NodeSealing;
        use tower::ServiceExt;
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let token = test_agent_config(false).token;
        let path = "/agent/services/restore/outcome";
        let sealed = NodeSealing::Key(public)
            .seal(
                "test-node",
                path,
                br#"{"engine":"mongodb","service":"orders","operation_id":"restore-run-404"}"#,
            )
            .unwrap();
        let response = sealed_test_app(Some(private))
            .oneshot(sealed_request(path, Some(&token), sealed))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["success"], true, "{body}");
        assert_eq!(
            body["data"],
            serde_json::json!({"state": "unknown"}),
            "{body}"
        );
    }

    /// The service page's read-only routes take the node token like every
    /// other `/agent/services/*` route: a container's state and usage are
    /// not public.
    #[tokio::test]
    async fn service_observation_routes_require_the_node_token() {
        use axum::http::StatusCode;
        use tower::ServiceExt;
        let token = test_agent_config(false).token;
        for path in [
            "/agent/services/postgres-orders/runtime",
            "/agent/services/postgres-orders/stats?samples=2",
        ] {
            let response = sealed_test_app(None)
                .oneshot(
                    axum::http::Request::get(path)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");

            // With the token the handler answers: this test router has no
            // Docker, so it says so instead of 401.
            let response = sealed_test_app(None)
                .oneshot(
                    axum::http::Request::get(path)
                        .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        }
    }

    /// Removing a container by its ID takes the node token too, and the router
    /// has the route the control plane asks at.
    #[tokio::test]
    async fn removal_by_id_requires_the_node_token() {
        use axum::http::StatusCode;
        use tower::ServiceExt;
        let token = test_agent_config(false).token;
        let path = temps_service_protocol::removal::service_container_path("orders", "01d0");
        // With the token the handler answers: this router has no Docker.
        for (authorization, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (
                Some(format!("Bearer {token}")),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let mut request = axum::http::Request::delete(&path);
            if let Some(authorization) = &authorization {
                request = request.header(axum::http::header::AUTHORIZATION, authorization);
            }
            let request = request.body(axum::body::Body::empty()).unwrap();
            let response = sealed_test_app(None).oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    /// A sealed attachment is bigger than the limit on other sealed requests.
    #[tokio::test]
    async fn sealed_sandbox_uploads_use_the_upload_limit_and_other_routes_do_not() {
        use axum::http::StatusCode;
        use temps_core::sealed_request::{
            NodeSealing, MAX_SEALED_REQUEST_BYTES, MAX_SEALED_UPLOAD_BYTES,
        };
        use tower::ServiceExt;
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let token = test_agent_config(false).token;
        let path = "/agent/sandboxes/write-file";
        let body = format!(
            r#"{{"padding":"{}"}}"#,
            "x".repeat(MAX_SEALED_REQUEST_BYTES)
        );
        let sealed = NodeSealing::Key(public.clone())
            .seal("test-node", path, body.as_bytes())
            .unwrap();
        assert!(sealed.len() > MAX_SEALED_REQUEST_BYTES);
        assert!(sealed.len() < MAX_SEALED_UPLOAD_BYTES);

        // Opened: the handler's own validation is what answers.
        let response = sealed_test_app(Some(private.clone()))
            .oneshot(sealed_request(path, Some(&token), sealed))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let response = sealed_test_app(Some(private.clone()))
            .oneshot(sealed_request(
                "/agent/sandboxes/exec",
                Some(&token),
                vec![b'x'; MAX_SEALED_REQUEST_BYTES + 1],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let response = sealed_test_app(Some(private))
            .oneshot(sealed_request(
                path,
                Some(&token),
                vec![b'x'; MAX_SEALED_UPLOAD_BYTES + 1],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// Client to agent to container runtime: the values arrive complete. The
    /// agent's runtime here is itself a remote deployer, so what it was handed
    /// can be read back from the far side without Docker.
    #[tokio::test]
    async fn a_sealed_deploy_reaches_the_container_runtime_with_every_value() {
        use temps_core::sealed_request::{open_request, NodeSealing};
        use temps_deployer::{ContainerDeployer, DeployRequest};

        let runtime_seen: Arc<std::sync::Mutex<Option<Vec<u8>>>> = Default::default();
        let recorded = runtime_seen.clone();
        let runtime = Router::new().fallback(move |body: axum::body::Bytes| {
            let recorded = recorded.clone();
            async move {
                *recorded.lock().unwrap() = Some(body.to_vec());
                axum::Json(serde_json::json!({
                    "success": true,
                    "data": {
                        "container_id": "abc",
                        "container_name": "app-1",
                        "container_port": 80,
                        "host_port": 0,
                        "status": { "Running": null },
                    },
                    "error": null,
                }))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runtime_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, runtime).await.unwrap() });

        let (runtime_private, runtime_public) =
            temps_core::worker_ingress::generate_ingress_key().unwrap();
        let runtime = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                runtime_url,
                "unused".into(),
                "runtime".into(),
            )
            .unwrap()
            .with_sealing(NodeSealing::Key(runtime_public)),
        );

        let (node_private, node_public) =
            temps_core::worker_ingress::generate_ingress_key().unwrap();
        let mut config = test_agent_config(false);
        config.public_ingress_private_key = Some(node_private);
        let agent = build_router(
            runtime.clone(),
            runtime,
            None,
            &config,
            SharedNetwork {
                overlay_bridge_address: Default::default(),
                overlay_peers: Default::default(),
                host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
                dns_policy: temps_node_dns::open_dns_policy_slot(),
                node_endpoint: Default::default(),
            },
            Default::default(),
            AgentEngines {
                service_runtime: crate::test_engines::service_runtime(),
                plugin_builder: crate::test_engines::plugin_builder(),
            },
            temps_host_policy::LocalHostPolicy::unrestricted(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });

        let control_plane = temps_deployer::remote::RemoteNodeDeployer::new(
            agent_url,
            config.token.clone(),
            "worker-1".into(),
        )
        .unwrap()
        .with_sealing(NodeSealing::Key(node_public));
        let result = control_plane
            .deploy_container(DeployRequest {
                image_name: "registry.example/app:v1".to_string(),
                container_name: "app-1".to_string(),
                environment_vars: std::collections::HashMap::from([(
                    "PUBLIC_NAME".to_string(),
                    "a-variable".to_string(),
                )]),
                secrets: std::collections::HashMap::from([(
                    "API_KEY".to_string(),
                    "a-secret".to_string(),
                )]),
                port_mappings: vec![],
                network_name: None,
                extra_networks: Vec::new(),
                resource_limits: temps_deployer::ResourceLimits::default(),
                restart_policy: temps_deployer::RestartPolicy::Never,
                log_path: std::path::PathBuf::from("/tmp/app-1.log"),
                command: None,
                entrypoint: None,
                log_config: None,
                labels: Default::default(),
                project_slug: None,
                control_plane_grants_socket: false,
                allowed_capabilities: Vec::new(),
                read_only_root: None,
                cluster_dns_hosts: Vec::new(),
            })
            .await
            .expect("the sealed deploy should succeed end to end");
        assert_eq!(result.container_id, "abc");

        let received = runtime_seen.lock().unwrap().take().unwrap();
        let opened = open_request(&runtime_private, "/agent/containers/deploy", &received).unwrap();
        let handed_over: DeployRequest = serde_json::from_slice(&opened).unwrap();
        assert_eq!(handed_over.secrets["API_KEY"], "a-secret");
        assert_eq!(handed_over.environment_vars["PUBLIC_NAME"], "a-variable");
        assert_eq!(handed_over.image_name, "registry.example/app:v1");
    }

    /// The control plane decides how a job run gets its credentials from the
    /// container's own label (ADR-137). Read end to end: this agent, the
    /// Docker runtime behind it, and the client the control plane uses. The
    /// container's variables must not travel with the label.
    #[tokio::test]
    async fn a_container_reports_its_credential_delivery_label_and_no_variables() {
        use temps_deployer::ContainerDeployer;

        let docker = temps_docker_capture::FakeDocker::start().await.unwrap();
        for (id, labels) in [
            (
                "under-file",
                serde_json::json!({
                    "sh.temps.managed": "true",
                    "sh.temps.credential_delivery": "file",
                }),
            ),
            (
                "under-env",
                serde_json::json!({ "sh.temps.managed": "true" }),
            ),
        ] {
            docker.respond(
                temps_docker_capture::Method::GET,
                &format!("/containers/{id}/json"),
                200,
                serde_json::json!({
                    "Id": id,
                    "Name": format!("/{id}"),
                    "Created": "2026-01-01T00:00:00Z",
                    "State": { "Status": "running" },
                    "Config": {
                        "Image": "registry.example/app:v1",
                        "Env": ["DATABASE_PASSWORD=a-worker-secret"],
                        "Labels": labels,
                    },
                }),
            );
        }
        let secrets = tempfile::tempdir().unwrap();
        let runtime = Arc::new(
            temps_deployer::docker::DockerRuntime::new(
                Arc::new(docker.docker()),
                false,
                temps_core::NETWORK_NAME.to_string(),
            )
            .with_secrets_root(secrets.path()),
        );
        let config = test_agent_config(false);
        let agent = build_router(
            runtime.clone(),
            runtime,
            None,
            &config,
            SharedNetwork {
                overlay_bridge_address: Default::default(),
                overlay_peers: Default::default(),
                host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
                dns_policy: temps_node_dns::open_dns_policy_slot(),
                node_endpoint: Default::default(),
            },
            Default::default(),
            AgentEngines {
                service_runtime: crate::test_engines::service_runtime(),
                plugin_builder: crate::test_engines::plugin_builder(),
            },
            temps_host_policy::LocalHostPolicy::unrestricted(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });
        let control_plane = temps_deployer::remote::RemoteNodeDeployer::new(
            agent_url,
            config.token.clone(),
            "worker-1".into(),
        )
        .unwrap();

        let under_file = control_plane
            .get_container_info("under-file")
            .await
            .unwrap();
        assert_eq!(
            under_file
                .labels
                .get("sh.temps.credential_delivery")
                .map(String::as_str),
            Some("file")
        );
        let under_env = control_plane.get_container_info("under-env").await.unwrap();
        assert!(!under_env
            .labels
            .contains_key("sh.temps.credential_delivery"));
        for info in [under_file, under_env] {
            assert!(info.environment_vars.is_empty(), "{}", info.container_id);
        }
    }

    #[tokio::test]
    async fn a_request_sealed_for_another_route_never_reaches_a_handler() {
        use axum::http::StatusCode;
        use temps_core::sealed_request::NodeSealing;
        use tower::ServiceExt;
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let token = test_agent_config(false).token;
        let sealed = NodeSealing::Key(public)
            .seal(
                "test-node",
                "/agent/services",
                br#"{"not":"a valid request"}"#,
            )
            .unwrap();
        let response = sealed_test_app(Some(private))
            .oneshot(sealed_request(
                "/agent/containers/deploy",
                Some(&token),
                sealed,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn versioned_deploy_route_requires_auth_and_valid_request() {
        use tower::ServiceExt;
        let remote = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "no-io".into(),
            )
            .unwrap(),
        );
        let app = build_router(
            remote.clone(),
            remote,
            None,
            &test_agent_config(false),
            SharedNetwork {
                overlay_bridge_address: Default::default(),
                overlay_peers: Default::default(),
                host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
                dns_policy: temps_node_dns::open_dns_policy_slot(),
                node_endpoint: Default::default(),
            },
            Default::default(),
            AgentEngines {
                service_runtime: crate::test_engines::service_runtime(),
                plugin_builder: crate::test_engines::plugin_builder(),
            },
            temps_host_policy::LocalHostPolicy::unrestricted(),
        );
        for route in ["/agent/containers/deploy", "/agent/v2/containers/deploy"] {
            for (token, status) in [(None, 401), (Some("wrong"), 401), (Some("secret"), 422)] {
                let response = app
                    .clone()
                    .oneshot(post_json(route, token, b"{}".to_vec()))
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), status, "{route}");
            }
            assert!(AgentApiDoc::openapi().paths.paths.contains_key(route));
        }
    }

    /// The agent's container exec routes are refused while this worker's host
    /// policy denies `container_exec`, the deployment probe route included:
    /// it runs whatever command it is sent.
    #[tokio::test]
    async fn every_exec_route_is_refused_while_the_worker_denies_container_exec() {
        use tower::ServiceExt;
        let app = |policy: temps_host_policy::LocalHostPolicy| {
            let remote = Arc::new(
                temps_deployer::remote::RemoteNodeDeployer::new(
                    "http://127.0.0.1:9".into(),
                    "unused".into(),
                    "no-io".into(),
                )
                .unwrap(),
            );
            build_router(
                remote.clone(),
                remote,
                None,
                &test_agent_config(false),
                SharedNetwork {
                    overlay_bridge_address: Default::default(),
                    overlay_peers: Default::default(),
                    host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
                    dns_policy: temps_node_dns::open_dns_policy_slot(),
                    node_endpoint: Default::default(),
                },
                Default::default(),
                AgentEngines {
                    service_runtime: crate::test_engines::service_runtime(),
                    plugin_builder: crate::test_engines::plugin_builder(),
                },
                policy,
            )
        };
        let denying = app(temps_host_policy::LocalHostPolicy::new(
            Arc::new(temps_host_policy::HostPolicy::from_denials(
                [temps_host_policy::HostCapability::ContainerExec],
                temps_host_policy::ComposePins::default(),
            )),
            "worker-1",
        ));
        let command = br#"{"command":["sh","-c","true"]}"#.to_vec();
        let terminal = || {
            axum::http::Request::get("/agent/containers/abc/terminal")
                .header(axum::http::header::AUTHORIZATION, "Bearer secret")
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let requests = [
            post_json(
                "/agent/containers/abc/exec",
                Some("secret"),
                command.clone(),
            ),
            post_json(
                "/agent/containers/abc/health-exec",
                Some("secret"),
                command.clone(),
            ),
            terminal(),
            // A control plane from before the typed operations sends a whole
            // command line here; the worker cannot tell it from any other.
            post_json(
                "/agent/services/exec",
                Some("secret"),
                br#"{"container_name":"abc","command":["sh","-c","true"]}"#.to_vec(),
            ),
        ];
        for request in requests {
            let path = request.uri().path().to_string();
            let response = denying.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status().as_u16(), 403, "{path}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body["host_policy_denied"]["capability"], "container_exec",
                "{path}: {body}"
            );
        }

        // Without the denial the probe route reaches its handler: whatever it
        // answers without a container runtime, it is not the policy's 403.
        let response = app(temps_host_policy::LocalHostPolicy::unrestricted())
            .oneshot(post_json(
                "/agent/containers/abc/health-exec",
                Some("secret"),
                command,
            ))
            .await
            .unwrap();
        assert_ne!(response.status().as_u16(), 403);
    }

    /// Both routes for the names of uploaded images are documented, refuse
    /// callers without the agent token, and take a limited batch.
    #[tokio::test]
    async fn uploaded_image_name_routes_are_behind_agent_auth_and_bounded() {
        use temps_deployer::remote::{
            RemoveImageNamesRequest, UploadedImageNamesRequest, REMOVE_IMAGE_NAMES_PATH,
            UPLOADED_IMAGE_NAMES_PATH,
        };
        use tower::ServiceExt;
        let remote = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "no-io".into(),
            )
            .unwrap(),
        );
        let app = build_router(
            remote.clone(),
            remote,
            None,
            &test_agent_config(false),
            SharedNetwork {
                overlay_bridge_address: Default::default(),
                overlay_peers: Default::default(),
                host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
                dns_policy: temps_node_dns::open_dns_policy_slot(),
                node_endpoint: Default::default(),
            },
            Default::default(),
            AgentEngines {
                service_runtime: crate::test_engines::service_runtime(),
                plugin_builder: crate::test_engines::plugin_builder(),
            },
            temps_host_policy::LocalHostPolicy::unrestricted(),
        );
        let list = |count: usize| {
            serde_json::to_vec(&UploadedImageNamesRequest {
                image_ids: vec!["sha256:aa".to_string(); count],
            })
            .unwrap()
        };
        let remove = |count: usize| {
            serde_json::to_vec(&RemoveImageNamesRequest {
                names: vec![
                    temps_deployer::ImageName {
                        name: "app:1".to_string(),
                        image_id: "sha256:aa".to_string(),
                        deployments: Vec::new(),
                    };
                    count
                ],
            })
            .unwrap()
        };
        let too_many = temps_deployer::MAX_IMAGE_NAMES_BATCH + 1;
        for (route, one, excess) in [
            (UPLOADED_IMAGE_NAMES_PATH, list(1), list(too_many)),
            (REMOVE_IMAGE_NAMES_PATH, remove(1), remove(too_many)),
        ] {
            assert!(AgentApiDoc::openapi().paths.paths.contains_key(route));
            for (token, body, status) in [
                (None, &one, 401),
                (Some("wrong"), &one, 401),
                (Some("secret"), &excess, 400),
                // The runtime behind this agent cannot be reached: the call
                // fails rather than answering that there is nothing.
                (Some("secret"), &one, 500),
            ] {
                let response = app
                    .clone()
                    .oneshot(post_json(route, token, body.clone()))
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), status, "{route} {token:?}");
            }
        }
    }

    /// The image removal route exists, is documented, refuses callers
    /// without the agent token, and bounds the batch before touching Docker.
    #[tokio::test]
    async fn image_removal_route_is_behind_agent_auth_and_bounded() {
        use tower::ServiceExt;
        let remote = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "no-io".into(),
            )
            .unwrap(),
        );
        let app = build_router(
            remote.clone(),
            remote,
            None,
            &test_agent_config(false),
            SharedNetwork {
                overlay_bridge_address: Default::default(),
                overlay_peers: Default::default(),
                host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
                dns_policy: temps_node_dns::open_dns_policy_slot(),
                node_endpoint: Default::default(),
            },
            Default::default(),
            AgentEngines {
                service_runtime: crate::test_engines::service_runtime(),
                plugin_builder: crate::test_engines::plugin_builder(),
            },
            temps_host_policy::LocalHostPolicy::unrestricted(),
        );
        let route = temps_deployer::remote::REMOVE_IMAGES_PATH;
        let one = br#"{"images":[{"reference":"app-1:latest"}]}"#.to_vec();
        for token in [None, Some("wrong")] {
            let response = app
                .clone()
                .oneshot(post_json(route, token, one.clone()))
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 401, "{token:?}");
        }

        let too_many = serde_json::to_vec(&temps_deployer::remote::RemoveImagesRequest {
            images: vec![
                temps_deployer::ImageRemovalRequest::new("app:latest", None);
                temps_deployer::MAX_IMAGE_REMOVAL_BATCH + 1
            ],
        })
        .unwrap();
        let response = app
            .clone()
            .oneshot(post_json(route, Some("secret"), too_many))
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 400);

        // The runtime behind this agent cannot be reached: the whole call
        // fails, and says so, rather than reporting images as removed.
        let response = app
            .clone()
            .oneshot(post_json(route, Some("secret"), one))
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 500);
        assert!(AgentApiDoc::openapi().paths.paths.contains_key(route));

        let listing = temps_deployer::remote::LIST_OWNED_IMAGES_PATH;
        let owner = br#"{"owner":"install-a.marker-b","project_id":7}"#.to_vec();
        for token in [None, Some("wrong")] {
            let response = app
                .clone()
                .oneshot(post_json(listing, token, owner.clone()))
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 401, "{token:?}");
        }
        // A filter value is checked before it reaches Docker.
        let response = app
            .clone()
            .oneshot(post_json(
                listing,
                Some("secret"),
                br#"{"owner":"x\" OR label=anything","project_id":7}"#.to_vec(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 400);
        // So is the project ID: one project's images, never every project's.
        for project in ["0", "-3"] {
            let body = format!(r#"{{"owner":"install-a.marker-b","project_id":{project}}}"#);
            let response = app
                .clone()
                .oneshot(post_json(listing, Some("secret"), body.into_bytes()))
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 400, "project {project}");
        }
        let response = app
            .clone()
            .oneshot(post_json(listing, Some("secret"), owner))
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 500);
        assert!(AgentApiDoc::openapi().paths.paths.contains_key(listing));
    }

    #[tokio::test]
    async fn every_sandbox_route_is_registered_behind_agent_auth() {
        use tower::ServiceExt;
        let (app, _root) = sandbox_app();
        for route in SANDBOX_ROUTES {
            for token in [None, Some("wrong")] {
                let response = app
                    .clone()
                    .oneshot(post_json(route, token, b"{}".to_vec()))
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    axum::http::StatusCode::UNAUTHORIZED,
                    "{route} with token {token:?}"
                );
            }
            let response = app
                .clone()
                .oneshot(post_json(route, Some("secret"), b"{}".to_vec()))
                .await
                .unwrap();
            assert!(
                !matches!(
                    response.status(),
                    axum::http::StatusCode::NOT_FOUND
                        | axum::http::StatusCode::METHOD_NOT_ALLOWED
                        | axum::http::StatusCode::UNAUTHORIZED
                ),
                "{route} answered {}",
                response.status()
            );
        }
    }

    #[tokio::test]
    async fn the_byte_channel_route_is_registered_behind_agent_auth() {
        use tower::ServiceExt;
        let (app, _root) = sandbox_app();
        let get = |token: Option<&str>| {
            let mut request = axum::http::Request::get(
                "/agent/sandboxes/byte-channel?sandbox=temps-sandbox-abc&channel=terminal",
            );
            if let Some(token) = token {
                request =
                    request.header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"));
            }
            request.body(axum::body::Body::empty()).unwrap()
        };
        for token in [None, Some("wrong")] {
            let response = app.clone().oneshot(get(token)).await.unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::UNAUTHORIZED,
                "byte channel with token {token:?}"
            );
        }
        let response = app.clone().oneshot(get(Some("secret"))).await.unwrap();
        assert!(
            !matches!(
                response.status(),
                axum::http::StatusCode::NOT_FOUND
                    | axum::http::StatusCode::METHOD_NOT_ALLOWED
                    | axum::http::StatusCode::UNAUTHORIZED
            ),
            "byte channel answered {}",
            response.status()
        );
    }

    #[tokio::test]
    async fn only_upload_and_bounded_policy_routes_accept_bodies_over_two_mib() {
        use tower::ServiceExt;
        let (app, _root) = sandbox_app();
        // Valid JSON just over axum's 2 MiB default.
        let mut big = b"{\"padding\":\"".to_vec();
        big.extend(std::iter::repeat_n(b'a', 3 * 1024 * 1024));
        big.extend_from_slice(b"\"}");
        for route in SANDBOX_ROUTES {
            // `status` and the drive capability read no body at all.
            if route == "/agent/sandboxes/status" || route == "/agent/drives/capability" {
                continue;
            }
            let response = app
                .clone()
                .oneshot(post_json(route, Some("secret"), big.clone()))
                .await
                .unwrap();
            if UPLOAD_ROUTES.contains(&route) || route == sandbox_handlers::service_access::PATH {
                assert_ne!(
                    response.status(),
                    axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                    "{route} must accept large uploads"
                );
            } else {
                assert_eq!(
                    response.status(),
                    axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                    "{route} must keep the 2 MiB default"
                );
            }
        }
    }
    #[tokio::test]
    async fn service_access_bounds_decoding_and_registers_its_openapi_contract() {
        use tower::ServiceExt;
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(SandboxHostState::new(None, root.path().to_path_buf()));
        let held = state
            .access_permits
            .clone()
            .acquire_many_owned(2)
            .await
            .unwrap();
        let app = sandbox_router(
            state,
            Arc::new(AgentAuth::new("secret")),
            Arc::new(SealedRequestState {
                key: crate::sealed_requests::NodeRequestKey::fixed(None),
                node_name: "test-node".into(),
            }),
        );
        let path = sandbox_handlers::service_access::PATH;
        let response = app
            .clone()
            .oneshot(post_json(path, Some("secret"), b"{}".to_vec()))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::TOO_MANY_REQUESTS);
        let response = app
            .clone()
            .oneshot(post_json(path, None, b"{}".to_vec()))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        drop(held);
        let response = app
            .oneshot(post_json(
                path,
                Some("secret"),
                vec![b' '; sandbox_handlers::service_access::BODY_LIMIT + 1],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
        assert!(AgentApiDoc::openapi().paths.paths.contains_key(path));
    }
    #[tokio::test(start_paused = true)]
    async fn slow_service_access_body_times_out_and_releases_delivery_capacity() {
        use tower::ServiceExt;
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(SandboxHostState::new(None, root.path().to_path_buf()));
        let app = sandbox_router(
            state.clone(),
            Arc::new(AgentAuth::new("secret")),
            Arc::new(SealedRequestState {
                key: crate::sealed_requests::NodeRequestKey::fixed(None),
                node_name: "test-node".into(),
            }),
        );
        let body = axum::body::Body::from_stream(futures::stream::pending::<
            Result<bytes::Bytes, std::io::Error>,
        >());
        let request = axum::http::Request::post(sandbox_handlers::service_access::PATH)
            .header(axum::http::header::AUTHORIZATION, "Bearer secret")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(state.access_permits.available_permits(), 2);
    }
}

#[cfg(test)]
pub(crate) mod key_exchange_tests;
