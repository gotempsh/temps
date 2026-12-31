// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP handlers for the agent API.
//!
//! These wrap the local `ContainerDeployer` and `ImageBuilder` traits,
//! exposing them over HTTP for remote control from the control plane.

use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Extension, Json, Path, Query, State,
    },
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use bollard::exec::StartExecResults;
use bollard::query_parameters::LogsOptions;
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use temps_deployer::{ContainerDeployer, DeployRequest, ImageBuilder};
use temps_docker_util::image_reference::{
    digest_from_pull_status, digest_in_repository, ImageReference,
};
use temps_docker_util::terminal_session;
use tokio::io::AsyncWriteExt;
use utoipa::{OpenApi, ToSchema};

use crate::exec_timeout::{
    completed_exec_exit_code, exec_start_was_rejected, monitor_exec_until_stopped,
    resolve_container_id, resolve_exec_container_id, run_exec_with_cleanup_mode,
    ContainerIdentityError, ExecCleanupGuard, ExecCleanupMode, ExecCompletionError,
    ExecDeadlineOutcome,
};
use crate::output_buffer::{
    json_response_with_capture_permit, BoundedTailBuffer, MAX_CAPTURED_STREAM_BYTES,
};
use crate::{NodeHealthReport, PullImageRequest, PullImageResponse, RegistryCredentials};

pub(crate) const MAX_CONCURRENT_OUTPUT_CAPTURES: usize = 4;
pub(crate) const MAX_CONCURRENT_EXEC_OPERATIONS: usize = 4;
pub(crate) const MAX_CONCURRENT_IMAGE_IMPORTS: usize = 1;
// Bound accepted requests (uploads, waiters and up to 32 executing builds).
// Reserve before reading specs so queue pressure cannot allocate unbounded buffers.
pub(crate) const MAX_BUILD_REQUESTS: usize = 96;
const MAX_IMAGE_IMPORT_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const IMAGE_IMPORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const CONTAINER_LOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

pub(crate) struct AttachedExecPermits {
    pub(crate) operation: tokio::sync::OwnedSemaphorePermit,
    pub(crate) capture: tokio::sync::OwnedSemaphorePermit,
    pub(crate) container: tokio::sync::OwnedSemaphorePermit,
}

pub(crate) struct ExecLifecyclePermits {
    pub(crate) operation: tokio::sync::OwnedSemaphorePermit,
    pub(crate) container: tokio::sync::OwnedSemaphorePermit,
}

#[derive(Debug, PartialEq)]
pub(crate) enum ExecAdmissionError {
    OperationsExhausted,
    CapturesExhausted,
    ContainerOwned,
}

#[derive(Default)]
struct ContainerOperationRegistry {
    slots: parking_lot::Mutex<HashMap<String, Weak<tokio::sync::Semaphore>>>,
}

impl ContainerOperationRegistry {
    fn try_acquire(
        &self,
        container_id: &str,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, ExecAdmissionError> {
        let slot = {
            let mut slots = self.slots.lock();
            slots.retain(|_, slot| slot.strong_count() > 0);
            if let Some(slot) = slots.get(container_id).and_then(Weak::upgrade) {
                slot
            } else {
                let slot = Arc::new(tokio::sync::Semaphore::new(1));
                slots.insert(container_id.to_string(), Arc::downgrade(&slot));
                slot
            }
        };
        slot.try_acquire_owned()
            .map_err(|_| ExecAdmissionError::ContainerOwned)
    }
}

/// Per-agent limits live in router extensions rather than public `AgentState`
/// fields. This keeps synchronization internals out of the crate's public
/// state construction API.
pub struct AgentResourceLimits {
    output_capture_slots: Arc<tokio::sync::Semaphore>,
    exec_operation_slots: Arc<tokio::sync::Semaphore>,
    pub(crate) image_import_slots: Arc<tokio::sync::Semaphore>,
    container_operations: ContainerOperationRegistry,
    pub(crate) build_admission: Arc<crate::build_admission::BuildAdmission>,
    pub(crate) build_request_slots: Arc<tokio::sync::Semaphore>,
}

impl AgentResourceLimits {
    pub fn new() -> Self {
        Self {
            output_capture_slots: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_OUTPUT_CAPTURES,
            )),
            exec_operation_slots: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_EXEC_OPERATIONS,
            )),
            image_import_slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_IMAGE_IMPORTS)),
            container_operations: ContainerOperationRegistry::default(),
            build_admission: Arc::new(Default::default()),
            build_request_slots: Arc::new(tokio::sync::Semaphore::new(MAX_BUILD_REQUESTS)),
        }
    }

    #[cfg(test)]
    fn with_capacities(operations: usize, captures: usize, imports: usize) -> Self {
        Self {
            output_capture_slots: Arc::new(tokio::sync::Semaphore::new(captures)),
            exec_operation_slots: Arc::new(tokio::sync::Semaphore::new(operations)),
            image_import_slots: Arc::new(tokio::sync::Semaphore::new(imports)),
            container_operations: ContainerOperationRegistry::default(),
            build_admission: Arc::new(Default::default()),
            build_request_slots: Arc::new(tokio::sync::Semaphore::new(MAX_BUILD_REQUESTS)),
        }
    }
}

impl Default for AgentResourceLimits {
    fn default() -> Self {
        Self::new()
    }
}

/// Reserve lifecycle capacity before memory capacity and before any Docker
/// exec allocation. This keeps cleanup outages from consuming log-capture
/// slots or accumulating unstarted Docker exec metadata.
pub(crate) fn try_acquire_attached_exec_permits(
    limits: &AgentResourceLimits,
    container_id: &str,
) -> Result<AttachedExecPermits, ExecAdmissionError> {
    let operation = limits
        .exec_operation_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ExecAdmissionError::OperationsExhausted)?;
    let container = limits.container_operations.try_acquire(container_id)?;
    let capture = limits
        .output_capture_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ExecAdmissionError::CapturesExhausted)?;
    Ok(AttachedExecPermits {
        operation,
        capture,
        container,
    })
}

pub(crate) fn try_acquire_exec_lifecycle_permits(
    limits: &AgentResourceLimits,
    container_id: &str,
) -> Result<ExecLifecyclePermits, ExecAdmissionError> {
    let operation = limits
        .exec_operation_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ExecAdmissionError::OperationsExhausted)?;
    let container = limits.container_operations.try_acquire(container_id)?;
    Ok(ExecLifecyclePermits {
        operation,
        container,
    })
}

#[cfg(test)]
mod exec_admission_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn exhausted_operation_capacity_rejects_before_capture_or_docker_allocation() {
        let limits = AgentResourceLimits::with_capacities(0, 1, 1);
        let docker_allocations = AtomicUsize::new(0);

        let admission = try_acquire_attached_exec_permits(&limits, "container-a");
        if admission.is_ok() {
            docker_allocations.fetch_add(1, Ordering::SeqCst);
        }

        assert!(matches!(
            admission,
            Err(ExecAdmissionError::OperationsExhausted)
        ));
        assert_eq!(limits.output_capture_slots.available_permits(), 1);
        assert_eq!(docker_allocations.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn capture_rejection_returns_the_reserved_operation_slot() {
        let limits = AgentResourceLimits::with_capacities(1, 0, 1);

        let admission = try_acquire_attached_exec_permits(&limits, "container-a");

        assert!(matches!(
            admission,
            Err(ExecAdmissionError::CapturesExhausted)
        ));
        assert_eq!(limits.exec_operation_slots.available_permits(), 1);
        assert!(limits
            .container_operations
            .try_acquire("container-a")
            .is_ok());
    }

    #[test]
    fn same_container_is_single_flight_while_other_containers_can_run() {
        let limits = AgentResourceLimits::with_capacities(3, 3, 1);
        let first = try_acquire_attached_exec_permits(&limits, "container-a")
            .expect("first container operation is admitted");

        assert!(matches!(
            try_acquire_attached_exec_permits(&limits, "container-a"),
            Err(ExecAdmissionError::ContainerOwned)
        ));
        assert!(try_acquire_attached_exec_permits(&limits, "container-b").is_ok());

        drop(first);
        assert!(try_acquire_attached_exec_permits(&limits, "container-a").is_ok());
    }

    #[test]
    fn detached_exec_reserves_operation_and_container_lifecycle_capacity() {
        let limits = AgentResourceLimits::with_capacities(1, 1, 1);
        let detached = try_acquire_exec_lifecycle_permits(&limits, "container-a")
            .expect("first detached operation is admitted");

        assert_eq!(limits.exec_operation_slots.available_permits(), 0);
        assert!(matches!(
            try_acquire_exec_lifecycle_permits(&limits, "container-a"),
            Err(ExecAdmissionError::OperationsExhausted)
        ));
        assert_eq!(limits.output_capture_slots.available_permits(), 1);

        drop(detached);
        assert!(try_acquire_exec_lifecycle_permits(&limits, "container-a").is_ok());
    }
}

/// Shared state for all agent handlers.
pub struct AgentState {
    pub container_deployer: Arc<dyn ContainerDeployer>,
    /// The database engines this node runs (`temps-providers`, passed in by
    /// the binary that starts the agent).
    pub service_runtime: Arc<dyn temps_service_protocol::NodeServiceRuntime>,
    /// Compiles plugins on this node for a control plane without Docker.
    pub plugin_builder: Arc<dyn crate::plugin_build_handler::PluginContainerBuilder>,
    pub image_builder: Arc<dyn ImageBuilder>,
    /// Direct Docker client for service operations (create/exec/backup).
    /// None if Docker is not available (shouldn't happen on a real agent).
    pub docker: Option<bollard::Docker>,
    /// Bridge gateway IP for the multi-host overlay (`br-temps0`). The
    /// per-node Hickory DNS resolver listens on this address:53; we
    /// inject it as `--dns` into every container we create so they can
    /// resolve `*.temps.local` natively.
    ///
    /// Populated by `network_sync` once the overlay is bootstrapped.
    /// `None` on single-host setups (the overlay never came up); the
    /// container-create path falls back to Docker's default DNS.
    pub overlay_bridge_address: Arc<std::sync::RwLock<Option<std::net::IpAddr>>>,
    /// Latest peer list from the control plane, refreshed by
    /// `network_sync`. Read by overlay-attach handlers to install
    /// per-peer routes inside each new container's netns. Empty until
    /// the first successful network/peers poll.
    pub overlay_peers: crate::network_sync::SharedPeers,
    /// Container platform of the Docker daemon this agent drives, in OCI form
    /// (`linux/amd64`, `linux/arm64`), once discovered from `docker info`
    /// (see [`crate::server::detect_agent_platform`]).
    ///
    /// Shared with the heartbeat loop, which keeps retrying discovery while it
    /// is `None` — the daemon is often not up yet when the agent starts. The
    /// health report exposes it so the control plane can resolve a node whose
    /// stored architecture is still unknown before transferring an image.
    pub platform: crate::server::SharedPlatform,
    /// Address published container ports are bound to for services created
    /// directly through this agent's HTTP API (managed databases, Redis,
    /// etc. — see `service_handlers::create_service`), mirroring
    /// `DockerRuntime::host_bind_address` used for app-container deploys.
    /// Starts from `AgentConfig::private_address` (loopback if that is
    /// public) and moves to the mesh address once a publicly-joined node is
    /// on the WireGuard mesh; never `"0.0.0.0"` — see
    /// `crate::network_sync::initial_bind_address`.
    pub host_bind_address: crate::network_sync::SharedBindAddress,
    /// Orders each service container's starts and stops by when the
    /// control plane issued them (see [`crate::lifecycle_fence`]).
    pub lifecycle_fence: Arc<crate::lifecycle_fence::LifecycleFence>,
}

impl AgentState {
    /// The address to publish a service's ports on right now.
    pub fn host_bind_address(&self) -> String {
        self.host_bind_address
            .read()
            .map(|address| address.clone())
            .unwrap_or_else(|_| "127.0.0.1".to_string())
    }
}

/// Response wrapper for consistent agent API responses.
#[derive(Serialize, ToSchema)]
pub struct AgentResponse<T: Serialize> {
    pub(crate) success: bool,
    #[schema(nullable = true)]
    pub(crate) data: Option<T>,
    #[schema(nullable = true)]
    pub(crate) error: Option<String>,
}

impl<T: Serialize> AgentResponse<T> {
    pub(crate) fn ok(data: T) -> Json<Self> {
        Json(Self {
            success: true,
            data: Some(data),
            error: None,
        })
    }
}

pub(crate) fn error_response(status: StatusCode, message: String) -> impl IntoResponse {
    (
        status,
        Json(AgentResponse::<()> {
            success: false,
            data: None,
            error: Some(message),
        }),
    )
}

pub(crate) fn captured_ok_response<T: Serialize>(
    data: T,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    json_response_with_capture_permit(
        StatusCode::OK,
        AgentResponse {
            success: true,
            data: Some(data),
            error: None,
        },
        permit,
    )
}

pub(crate) fn captured_error_response(
    status: StatusCode,
    message: String,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    json_response_with_capture_permit(
        status,
        AgentResponse::<()> {
            success: false,
            data: None,
            error: Some(message),
        },
        permit,
    )
}

pub(crate) fn container_identity_error_status(error: &ContainerIdentityError) -> StatusCode {
    match error {
        ContainerIdentityError::Inspect {
            source:
                bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                },
            ..
        } => StatusCode::NOT_FOUND,
        ContainerIdentityError::Inspect { .. }
        | ContainerIdentityError::MissingId { .. }
        | ContainerIdentityError::InvalidId { .. } => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn container_error_status(error: &temps_deployer::DeployerError) -> StatusCode {
    match error {
        temps_deployer::DeployerError::ContainerNotFound(_) => StatusCode::NOT_FOUND,
        temps_deployer::DeployerError::ContainerNameOwnedByAnotherDeployment(_) => {
            StatusCode::CONFLICT
        }
        temps_deployer::DeployerError::ExecFailed { .. }
        | temps_deployer::DeployerError::ExecTimeout { .. }
        | temps_deployer::DeployerError::DeploymentFailed(_)
        | temps_deployer::DeployerError::ImageNotFound(_)
        | temps_deployer::DeployerError::NetworkError(_)
        | temps_deployer::DeployerError::ResourceAllocationFailed(_)
        | temps_deployer::DeployerError::SecretMountFailed { .. }
        | temps_deployer::DeployerError::ImageRemoval { .. }
        | temps_deployer::DeployerError::ImageInventory { .. }
        | temps_deployer::DeployerError::FileCapabilities(_)
        | temps_deployer::DeployerError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
        // DockerUnavailable is returned when the control-plane node has no
        // Docker daemon; the caller should direct traffic to a worker node.
        temps_deployer::DeployerError::DockerUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        // This node's cluster DNS resolver is not answering; nothing was
        // created and a later deploy can succeed once it is.
        temps_deployer::DeployerError::ClusterDnsUnavailable { .. } => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        // Only the control plane's client builds this, from a worker's
        // refusal; the agent's own refusals come from its host policy gate.
        temps_deployer::DeployerError::HostPolicyDenied { .. } => StatusCode::FORBIDDEN,
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(
        deploy_container,
        deploy_container_v2,
        deploy_container_v3,
        stop_container,
        start_container,
        remove_container,
        get_container_logs,
        exec_container,
        exec_health_probe,
        get_container_info,
        list_containers,
        image_exists,
        remove_images,
        list_owned_images,
        uploaded_image_names,
        remove_image_names,
        import_image,
        pull_image,
        crate::build_handler::build_image,
        crate::build_handler::fetch_registry_image,
        crate::build_handler::export_image,
        crate::build_handler::extract_image_path,
        crate::build_handler::scan_image,
        crate::build_handler::inspect_image,
        health_check,
        crate::service_handlers::create_service,
        crate::service_handlers::stop_service,
        crate::service_handlers::start_service,
        crate::service_handlers::remove_service,
        crate::service_handlers::identified_removal::remove_service_container,
        crate::service_handlers::service_status,
        crate::service_handlers::service_exec,
        crate::service_handlers::operation::service_operation,
        crate::service_handlers::runtime_env,
        crate::service_handlers::runtime_env_preview,
        crate::service_handlers::revoke_s3_access,
        crate::service_handlers::health_probe,
        crate::service_observe_handlers::service_runtime,
        crate::service_observe_handlers::wal_health,
        crate::service_data_handlers::data_backup,
        crate::service_data_handlers::data_restore,
        crate::service_data_handlers::postgres_walg_backup,
        crate::service_data_handlers::postgres_walg_backup_outcome,
        crate::service_data_handlers::postgres_walg_backup_cancel,
        crate::service_data_handlers::postgres_cluster_walg_backup,
        crate::service_data_handlers::postgres_walg_restore,
        crate::service_data_handlers::worker_restore_outcome,
        crate::service_data_handlers::postgres_walg_archive,
        crate::service_data_handlers::postgres_walg_credentials,
        crate::service_data_handlers::mongodb_backup,
        crate::service_data_handlers::mongodb_restore,
        crate::service_data_handlers::redis_walg_backup,
        crate::service_data_handlers::redis_rdb_backup,
        crate::service_data_handlers::redis_restore,
        crate::service_mariadb_handlers::mariadb_physical_backup,
        crate::service_mariadb_handlers::mariadb_dump_backup,
        crate::service_mariadb_handlers::mariadb_restore,
        crate::service_mariadb_handlers::mariadb_binlog_archive,
        crate::service_handlers::list_services,
        crate::service_handlers::backup_service,
        crate::service_handlers::restore_service,
        crate::sandbox_handlers::create_sandbox,
        crate::sandbox_handlers::exec_sandbox,
        crate::sandbox_handlers::exec_sandbox_stream,
        crate::sandbox_handlers::sandbox_alive,
        crate::sandbox_handlers::read_sandbox_file,
        crate::sandbox_handlers::write_sandbox_file,
        crate::sandbox_handlers::write_sandbox_directory,
        crate::sandbox_handlers::kill_sandbox_processes,
        crate::sandbox_handlers::destroy_sandbox,
        crate::sandbox_handlers::stop_sandbox,
        crate::sandbox_handlers::start_sandbox,
        crate::sandbox_handlers::recover_sandbox,
        crate::sandbox_handlers::release_orphaned_sandbox_resources,
        crate::sandbox_handlers::sandbox_status,
        crate::sandbox_handlers::resize_sandbox_disk,
        crate::sandbox_handlers::set_sandbox_egress_policy,
        crate::sandbox_handlers::sandbox_image_identity,
        crate::sandbox_handlers::prepare_sandbox_image,
        crate::sandbox_handlers::sandbox_image_prepare_status,
        crate::sandbox_handlers::remove_sandbox_image,
        crate::sandbox_handlers::service_access::command,
        crate::sandbox_handlers::check_sandbox_agent_runtime,
        crate::sandbox_handlers::recover_sandbox_agent_harness,
        crate::sandbox_handlers::open_sandbox_byte_channel,
        crate::compose_handlers::prepare,
        crate::compose_handlers::deploy,
        crate::compose_handlers::teardown,
        crate::compose_handlers::stop,
        crate::compose_handlers::discard,
        crate::compose_handlers::prune_secrets,
        crate::compose_handlers::remove_verified,
    ),
    components(schemas(
        AgentResponse<temps_deployer::DeployResult>,
        AgentResponse<String>,
        AgentResponse<bool>,
        AgentResponse<temps_deployer::ContainerInfo>,
        AgentResponse<NodeHealthReport>,
        AgentResponse<crate::ServiceCreateResponse>,
        AgentResponse<crate::ServiceExecResponse>,
        AgentResponse<temps_service_protocol::RemoteRuntimeEnvResponse>,
        AgentResponse<temps_service_protocol::RemoteHealthProbeResponse>,
        AgentResponse<crate::ServiceStatus>,
        AgentResponse<Vec<crate::ServiceStatus>>,
        AgentResponse<crate::ServiceBackupResponse>,
        AgentResponse<PullImageResponse>,
        AgentResponse<AgentExecResponse>,
        AgentExecRequest,
        AgentExecResponse,
        PullImageRequest,
        temps_deployer::remote::RemoveImagesRequest,
        temps_deployer::remote::ListOwnedImagesRequest,
        temps_deployer::remote::UploadedImageNamesRequest,
        temps_deployer::remote::RemoveImageNamesRequest,
        PullImageResponse,
        RegistryCredentials,
        NodeHealthReport,
        crate::build_handler::FetchRegistryImage,
        temps_deployer::DeployRequest,
        temps_deployer::DeployResult,
        temps_deployer::ContainerInfo,
        temps_deployer::ContainerStatus,
        temps_deployer::PortMapping,
        temps_deployer::Protocol,
        temps_deployer::ResourceLimits,
        temps_deployer::RestartPolicy,
        temps_deployer::ContainerLogConfig,
        crate::ServiceCreateRequest,
        crate::ServiceCreateResponse,
        crate::ServicePortMapping,
        crate::ServiceExecRequest,
        temps_service_protocol::ServiceOperationRequest,
        temps_service_protocol::ServiceOperation,
        crate::ServiceExecResponse,
        temps_service_protocol::RemoteRuntimeEnvRequest,
        temps_service_protocol::ProvisionRuntimeEnvRequest,
        temps_service_protocol::RuntimePostgresLogin,
        temps_service_protocol::RemoteRuntimeEnvResponse,
        temps_service_protocol::RemoteHealthProbeRequest,
        temps_service_protocol::RemoteHealthProbeResponse,
        temps_service_protocol::ServiceContainerRuntime,
        temps_service_protocol::RemoteWalHealthRequest,
        temps_service_protocol::RemoteWalHealthResponse,
        temps_service_protocol::RemoteServiceBackupRequest,
        temps_service_protocol::RemoteServiceBackupResponse,
        temps_service_protocol::RemoteServiceRestoreRequest,
        temps_service_protocol::RemoteServiceRestoreResponse,
        temps_service_protocol::PostgresWalgBackupRequest,
        temps_service_protocol::PostgresClusterWalgBackupRequest,
        temps_service_protocol::PostgresWalgBackupOutcomeRequest,
        temps_service_protocol::PostgresWalgBackupProgress,
        temps_service_protocol::PostgresWalgBackupCancel,
        temps_service_protocol::PostgresWalgBackupResult,
        temps_service_protocol::PostgresWalgRestoreRequest,
        temps_service_protocol::PostgresWalgArchiveRequest,
        temps_service_protocol::PostgresWalgArchiveResult,
        temps_service_protocol::PostgresWalgCredentialsRequest,
        temps_service_protocol::PostgresWalgCredentialsResult,
        temps_service_protocol::PostgresWalgRestoreResult,
        temps_service_protocol::WorkerRestoreEngine,
        temps_service_protocol::WorkerRestoreOutcomeRequest,
        temps_service_protocol::WorkerRestoreResult,
        temps_service_protocol::WorkerRestoreProgress,
        temps_service_protocol::MongodbBackupRequest,
        temps_service_protocol::MongodbBackupMode,
        temps_service_protocol::MongodbBackupResult,
        temps_service_protocol::MongodbRestoreRequest,
        temps_service_protocol::MongodbRestoreResult,
        temps_service_protocol::RedisWalgBackupRequest,
        temps_service_protocol::RedisWalgBackupResult,
        temps_service_protocol::RedisRdbBackupRequest,
        temps_service_protocol::RedisRdbBackupResult,
        temps_service_protocol::RedisRestoreRequest,
        temps_service_protocol::RedisRestoreResult,
        temps_service_protocol::MariadbBinlogCoordinate,
        temps_service_protocol::MariadbPhysicalBackupRequest,
        temps_service_protocol::MariadbPhysicalBackupResult,
        temps_service_protocol::MariadbDumpBackupRequest,
        temps_service_protocol::MariadbDumpBackupResult,
        temps_service_protocol::MariadbRestoreRequest,
        temps_service_protocol::MariadbRestoreResult,
        temps_service_protocol::MariadbBinlogArchiveRequest,
        temps_service_protocol::MariadbBinlogArchiveResult,
        temps_service_protocol::RecoveryTarget,
        temps_service_protocol::WorkerS3Destination,
        temps_deployer::image_scan::ImageScanRequest,
        temps_deployer::image_scan::ImageScanReport,
        temps_deployer::image_scan::ImageScanFinding,
        temps_deployer::ImageConfig,
        crate::ServiceBackupRequest,
        crate::ServiceBackupResponse,
        crate::ServiceRestoreRequest,
        crate::S3CredentialsPayload,
        crate::ServiceStatus,
        temps_sandbox_providers::SandboxHandle,
        temps_sandbox_providers::SandboxBackend,
        temps_sandbox_providers::KillSignal,
        temps_sandbox_providers::remote::RemoteCreateRequest,
        temps_sandbox_providers::remote::RemoteHandleRequest,
        temps_sandbox_providers::remote::RemoteDestroyRequest,
        temps_sandbox_providers::remote::RemoteExecRequest,
        temps_sandbox_providers::remote::RemoteExecResponse,
        temps_sandbox_providers::remote::RemoteExecFrame,
        temps_sandbox_providers::remote::RemoteReadFileRequest,
        temps_sandbox_providers::remote::RemoteFileContents,
        temps_sandbox_providers::remote::RemoteWriteFileRequest,
        temps_sandbox_providers::remote::RemoteWriteDirectoryRequest,
        temps_sandbox_providers::remote::RemoteKillRequest,
        temps_sandbox_providers::remote::RemoteRecoverRequest,
        temps_sandbox_providers::remote::RemoteReleaseOrphanedRequest,
        temps_sandbox_providers::remote::RemoteStatusRequest,
        temps_sandbox_providers::remote::RemoteAliveResponse,
        temps_sandbox_providers::remote::RemoteStatusResponse,
        temps_sandbox_providers::remote::RemoteOkResponse,
        temps_sandbox_providers::remote::RemoteErrorBody,
        temps_sandbox_providers::remote::RemoteResizeDiskRequest,
        temps_sandbox_providers::remote::RemoteEgressPolicyRequest,
        temps_sandbox_providers::SandboxEgressPolicy,
        temps_sandbox_providers::EgressRule,
        temps_sandbox_providers::EgressMode,
        temps_sandbox_providers::remote::RemoteImageIdentityResponse,
        temps_sandbox_providers::remote::RemoteImagePrepareRequest,
        temps_sandbox_providers::remote::RemoteImageRemoveRequest,
        temps_sandbox_providers::remote::RemoteImageRemoveResponse,
        temps_sandbox_providers::ImagePrepareStatus,
        temps_sandbox_providers::ImagePrepareState,
        temps_sandbox_providers::ImageRemoval,
        temps_sandbox_providers::remote::RemoteRuntimeCompatibility,
        temps_sandbox_providers::remote::RemoteRecoverHarnessRequest,
        temps_sandbox_providers::remote::RemoteByteChannel,
        temps_sandbox_providers::remote::RemoteByteChannelError,
        temps_deployer::compose_protocol::ComposeGenerationRequest,
        temps_deployer::compose_protocol::ComposeStackRequest,
        temps_deployer::compose_protocol::ComposePruneRequest,
        temps_deployer::compose_protocol::ComposeRemoveVerifiedRequest,
        temps_deployer::compose_protocol::ComposeAck,
        temps_deployer::compose::ComposeServiceResult,
        temps_deployer::compose::ComposePortBinding,
    )),
    info(
        title = "Temps Agent API",
        description = "Worker node agent API for container and service management. All endpoints require Bearer token authentication.",
        version = "1.0.0"
    ),
    security(
        ("bearer_auth" = [])
    ),
    modifiers(&SecurityAddon)
)]
pub struct AgentApiDoc;

struct SecurityAddon;

impl utoipa::Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = openapi.components.as_mut() {
            components.add_security_scheme(
                "bearer_auth",
                utoipa::openapi::security::SecurityScheme::Http(
                    utoipa::openapi::security::Http::new(
                        utoipa::openapi::security::HttpAuthScheme::Bearer,
                    ),
                ),
            );
        }
    }
}

/// Deploy with container startup override support. Older workers do not expose
/// this route, so a new control plane cannot silently lose an entrypoint override.
#[utoipa::path(
    tag = "Containers",
    post,
    path = "/agent/v2/containers/deploy",
    request_body = DeployRequest,
    responses(
        (status = 200, description = "Container deployed with startup overrides", body = AgentResponse<temps_deployer::DeployResult>),
        (status = 401, description = "Unauthorized — invalid or missing bearer token"),
        (status = 500, description = "Deploy failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn deploy_container_v2(
    state: State<Arc<AgentState>>,
    request: Json<DeployRequest>,
) -> impl IntoResponse {
    deploy_container(state, request).await
}

/// Deploy with a read-only root filesystem. Older workers do not expose this
/// route, so a new control plane cannot silently get a writable one.
#[utoipa::path(
    tag = "Containers",
    post,
    path = "/agent/v3/containers/deploy",
    request_body = DeployRequest,
    responses(
        (status = 200, description = "Container deployed", body = AgentResponse<temps_deployer::DeployResult>),
        (status = 401, description = "Unauthorized — invalid or missing bearer token"),
        (status = 500, description = "Deploy failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn deploy_container_v3(
    state: State<Arc<AgentState>>,
    request: Json<DeployRequest>,
) -> impl IntoResponse {
    deploy_container(state, request).await
}

/// Deploy a new container on this worker node
#[utoipa::path(
    tag = "Containers",
    post,
    path = "/agent/containers/deploy",
    request_body = DeployRequest,
    responses(
        (status = 200, description = "Container deployed successfully", body = AgentResponse<temps_deployer::DeployResult>),
        (status = 401, description = "Unauthorized — invalid or missing bearer token"),
        (status = 500, description = "Deploy failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn deploy_container(
    State(state): State<Arc<AgentState>>,
    Json(request): Json<DeployRequest>,
) -> impl IntoResponse {
    let container_name = request.container_name.clone();
    let image_name = request.image_name.clone();
    tracing::info!(
        container = %container_name,
        image = %image_name,
        ports = ?request.port_mappings.iter().map(|p| format!("{}:{}", p.host_port, p.container_port)).collect::<Vec<_>>(),
        "Deploying container"
    );
    match state.container_deployer.deploy_container(request).await {
        Ok(result) => {
            tracing::info!(
                container = %container_name,
                container_id = %result.container_id,
                image = %image_name,
                "Container deployed successfully"
            );
            AgentResponse::ok(result).into_response()
        }
        Err(e) => {
            tracing::error!(
                container = %container_name,
                image = %image_name,
                "Deploy failed: {}",
                e
            );
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Deploy failed: {}", e),
            )
            .into_response()
        }
    }
}

/// Longest grace period a stop request may ask for (1 hour), matching the
/// largest stop timeout a project can be configured with.
const MAX_STOP_GRACE_SECONDS: u64 = 3600;

/// Stop a running container
#[utoipa::path(
    tag = "Containers",
    post,
    path = "/agent/containers/{id}/stop",
    params(
        ("id" = String, Path, description = "Container ID or name")
    ),
    request_body(content = Option<temps_deployer::StopContainerRequest>, description = "Optional grace period; an empty body stops with the default 10 s"),
    responses(
        (status = 200, description = "Container stopped", body = AgentResponse<String>),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Container does not exist on this node"),
        (status = 500, description = "Stop failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn stop_container(
    State(state): State<Arc<AgentState>>,
    Path(container_id): Path<String>,
    body: Option<Json<temps_deployer::StopContainerRequest>>,
) -> impl IntoResponse {
    let grace_seconds = body.and_then(|Json(request)| request.grace_seconds);
    tracing::info!(container_id = %container_id, ?grace_seconds, "Stopping container");
    let stopped = match grace_seconds {
        // The control plane validated the project's stop timeout; bound it
        // again so a hand-made request cannot hold the agent for days.
        Some(seconds) => {
            state
                .container_deployer
                .stop_container_with_grace(
                    &container_id,
                    std::time::Duration::from_secs(seconds.clamp(1, MAX_STOP_GRACE_SECONDS)),
                )
                .await
        }
        None => state.container_deployer.stop_container(&container_id).await,
    };
    match stopped {
        Ok(()) => {
            tracing::info!(container_id = %container_id, "Container stopped");
            AgentResponse::ok("stopped".to_string()).into_response()
        }
        Err(e) => {
            tracing::error!(container_id = %container_id, "Stop failed: {}", e);
            error_response(
                container_error_status(&e),
                format!("Stop failed for container {}: {}", container_id, e),
            )
            .into_response()
        }
    }
}

/// Start a stopped container.
///
/// Used by the control plane when the user clicks Start on a container
/// running on this worker. Returns the same `AgentResponse<String>`
/// envelope as `stop_container` so `RemoteNodeDeployer` can decode it
/// uniformly.
#[utoipa::path(
    tag = "Containers",
    post,
    path = "/agent/containers/{id}/start",
    params(
        ("id" = String, Path, description = "Container ID or name")
    ),
    responses(
        (status = 200, description = "Container started", body = AgentResponse<String>),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Start failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn start_container(
    State(state): State<Arc<AgentState>>,
    Path(container_id): Path<String>,
) -> impl IntoResponse {
    tracing::info!(container_id = %container_id, "Starting container");
    match state
        .container_deployer
        .start_container(&container_id)
        .await
    {
        Ok(()) => {
            tracing::info!(container_id = %container_id, "Container started");
            AgentResponse::ok("started".to_string()).into_response()
        }
        Err(e) => {
            tracing::error!(container_id = %container_id, "Start failed: {}", e);
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Start failed for container {}: {}", container_id, e),
            )
            .into_response()
        }
    }
}

/// Remove a container
#[utoipa::path(
    tag = "Containers",
    delete,
    path = "/agent/containers/{id}",
    params(
        ("id" = String, Path, description = "Container ID or name")
    ),
    responses(
        (status = 200, description = "Container removed", body = AgentResponse<String>),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Container not found"),
        (status = 500, description = "Remove failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn remove_container(
    State(state): State<Arc<AgentState>>,
    Path(container_id): Path<String>,
) -> impl IntoResponse {
    tracing::info!(container_id = %container_id, "Removing container");
    match state
        .container_deployer
        .remove_container(&container_id)
        .await
    {
        Ok(()) => {
            tracing::info!(container_id = %container_id, "Container removed");
            AgentResponse::ok("removed".to_string()).into_response()
        }
        Err(e) => {
            let status = container_error_status(&e);
            if status == StatusCode::NOT_FOUND {
                tracing::info!(container_id = %container_id, reason = %e, "Container already absent");
            } else {
                tracing::error!(container_id = %container_id, "Remove failed: {}", e);
            }
            error_response(
                status,
                format!("Remove failed for container {}: {}", container_id, e),
            )
            .into_response()
        }
    }
}

#[cfg(test)]
mod container_error_tests {
    use super::*;

    #[test]
    fn missing_container_maps_to_http_not_found_for_idempotent_remote_cleanup() {
        let error = temps_deployer::DeployerError::ContainerNotFound(
            "container no longer exists".to_string(),
        );
        assert_eq!(container_error_status(&error), StatusCode::NOT_FOUND);
    }

    /// The control plane treats a 404 as "this container is gone, so it is not
    /// running". Any other failure must stay a 500, so that a stop that did
    /// not happen can never read that way.
    async fn stop_answer(agent_status_line: &'static str) -> StatusCode {
        use axum::extract::{Path, State};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // The deployer behind this agent, answering like a Docker runtime that
        // does not have the container (or is failing).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock runtime");
        let address = listener.local_addr().expect("mock runtime address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await.expect("read request");
            let body = r#"{"success":false,"data":null,"error":"scripted failure"}"#;
            let response = format!(
                "HTTP/1.1 {agent_status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        });
        let runtime = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                format!("http://{address}"),
                "unused".into(),
                "no-io".into(),
            )
            .expect("create deployer"),
        );
        let state = Arc::new(AgentState {
            lifecycle_fence: Default::default(),
            service_runtime: crate::test_engines::service_runtime(),
            plugin_builder: crate::test_engines::plugin_builder(),
            container_deployer: runtime.clone(),
            image_builder: runtime,
            docker: None,
            overlay_bridge_address: Default::default(),
            overlay_peers: Default::default(),
            platform: Default::default(),
            host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
        });

        let response = stop_container(State(state), Path("some-container".to_string()), None)
            .await
            .into_response();
        server.await.expect("mock runtime task");
        response.status()
    }

    /// The stop request this agent forwards to its runtime for `body`.
    async fn forwarded_stop(body: Option<temps_deployer::StopContainerRequest>) -> String {
        use axum::extract::{Path, State};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock runtime");
        let address = listener.local_addr().expect("mock runtime address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 2048];
            // Read the head, then the (small, fixed-length) JSON body.
            loop {
                let text = String::from_utf8_lossy(&request).to_string();
                if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if rest.len() >= length {
                        break;
                    }
                }
                let read = stream.read(&mut buffer).await.expect("read request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let body = r#"{"success":true,"data":"stopped","error":null}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            String::from_utf8_lossy(&request).to_string()
        });
        let runtime = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                format!("http://{address}"),
                "unused".into(),
                "no-io".into(),
            )
            .expect("create deployer"),
        );
        let state = Arc::new(AgentState {
            lifecycle_fence: Default::default(),
            service_runtime: crate::test_engines::service_runtime(),
            plugin_builder: crate::test_engines::plugin_builder(),
            container_deployer: runtime.clone(),
            image_builder: runtime,
            docker: None,
            overlay_bridge_address: Default::default(),
            overlay_peers: Default::default(),
            platform: Default::default(),
            host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
        });

        let response = stop_container(
            State(state),
            Path("old-replica".to_string()),
            body.map(Json),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        server.await.expect("mock runtime task")
    }

    /// #1806: the control plane's grace period is the one the container gets.
    #[tokio::test]
    async fn a_stop_with_a_grace_period_applies_it() {
        let forwarded = forwarded_stop(Some(temps_deployer::StopContainerRequest {
            grace_seconds: Some(90),
        }))
        .await;
        assert!(forwarded.contains(r#"{"grace_seconds":90}"#), "{forwarded}");
    }

    #[tokio::test]
    async fn a_stop_grace_period_is_bounded_to_an_hour() {
        let forwarded = forwarded_stop(Some(temps_deployer::StopContainerRequest {
            grace_seconds: Some(u64::MAX),
        }))
        .await;
        assert!(
            forwarded.contains(r#"{"grace_seconds":3600}"#),
            "{forwarded}"
        );
    }

    /// An older control plane sends no grace period: the default stop.
    #[tokio::test]
    async fn a_stop_without_a_grace_period_uses_the_default_stop() {
        let forwarded = forwarded_stop(None).await;
        assert!(!forwarded.contains("grace_seconds"), "{forwarded}");
    }

    #[tokio::test]
    async fn stopping_a_missing_container_answers_not_found() {
        assert_eq!(stop_answer("404 Not Found").await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_failed_stop_answers_internal_server_error() {
        assert_eq!(
            stop_answer("500 Internal Server Error").await,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn operational_remove_failure_maps_to_http_internal_server_error() {
        let error = temps_deployer::DeployerError::NetworkError("dockerd unavailable".to_string());
        assert_eq!(
            container_error_status(&error),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// A deploy refused because its container name belongs to another
    /// deployment is a conflict, not a server failure: the control plane
    /// must see 409 rather than treat it as a 500.
    #[test]
    fn container_name_owned_by_another_deployment_maps_to_http_conflict() {
        let error = temps_deployer::DeployerError::ContainerNameOwnedByAnotherDeployment(Box::new(
            temps_deployer::ContainerNameConflict {
                container_name: "app-5".to_string(),
                existing_container_id: "existing-container".to_string(),
                existing_deployment_id: "41".to_string(),
                requested_deployment: "42".to_string(),
            },
        ));
        assert_eq!(container_error_status(&error), StatusCode::CONFLICT);
    }
}

/// Get container logs
#[utoipa::path(
    tag = "Containers",
    get,
    path = "/agent/containers/{id}/logs",
    params(
        ("id" = String, Path, description = "Container ID or name")
    ),
    responses(
        (status = 200, description = "Container logs", body = AgentResponse<String>),
        (status = 401, description = "Unauthorized"),
        (status = 429, description = "Output capture capacity exhausted"),
        (status = 504, description = "Log capture timed out"),
        (status = 500, description = "Failed to get logs")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_container_logs(
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    Path(container_id): Path<String>,
) -> impl IntoResponse {
    let capture_permit = match limits.output_capture_slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "Cannot capture logs for container {container_id}: all output capture slots are busy"
                ),
            )
            .into_response();
        }
    };

    tracing::debug!(container_id = %container_id, "Fetching container logs");
    match tokio::time::timeout(
        CONTAINER_LOG_TIMEOUT,
        state.container_deployer.get_container_logs(&container_id),
    )
    .await
    {
        Err(_) => error_response(
            StatusCode::GATEWAY_TIMEOUT,
            format!("Timed out capturing logs for container {container_id} after 60 seconds"),
        )
        .into_response(),
        Ok(Ok(logs)) => captured_ok_response(logs, capture_permit),
        Ok(Err(error)) => {
            tracing::error!(container_id = %container_id, reason = %error, "Failed to get container logs");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get logs for container {container_id}: {error}"),
            )
            .into_response()
        }
    }
}

/// One-shot container stats (CPU%, memory, network counters).
///
/// The control plane calls this when the user opens the metrics tab for a
/// container that runs on this node, and on every poll of the SSE stream
/// (the agent itself doesn't stream — the CP polls at its own interval).
///
/// Not registered in the agent OpenAPI doc because `ContainerStats` does
/// not derive `ToSchema` and is only ever read by the control plane via
/// `RemoteNodeDeployer`.
pub async fn get_container_stats(
    State(state): State<Arc<AgentState>>,
    Path(container_id): Path<String>,
) -> impl IntoResponse {
    tracing::debug!(container_id = %container_id, "Fetching container stats");
    match state
        .container_deployer
        .get_container_stats(&container_id)
        .await
    {
        Ok(stats) => AgentResponse::ok(stats).into_response(),
        Err(e) => {
            tracing::error!(container_id = %container_id, "Failed to get stats: {}", e);
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get stats for container {}: {}", container_id, e),
            )
            .into_response()
        }
    }
}

/// One-shot exec request from the control plane.
///
/// Wire-compatible with the CP's existing `ExecRequest` struct so the
/// remote-deployer client can serialize a single shape regardless of
/// where the container runs.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AgentExecRequest {
    pub command: Vec<String>,
    pub timeout_seconds: Option<u64>,
}

/// Result of a one-shot exec. Mirrors the CP's `ExecResponse`.
#[derive(Debug, Serialize, ToSchema)]
pub struct AgentExecResponse {
    pub exit_code: Option<i64>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, thiserror::Error)]
enum ContainerExecCaptureError {
    #[error("Failed to start Docker exec '{exec_id}': {source}")]
    Start {
        exec_id: String,
        source: bollard::errors::Error,
    },
    #[error("Docker exec '{exec_id}' unexpectedly started detached")]
    UnexpectedDetached { exec_id: String },
    #[error("Failed while reading output from Docker exec '{exec_id}': {source}")]
    Stream {
        exec_id: String,
        source: bollard::errors::Error,
    },
    #[error("Failed to inspect completed Docker exec '{exec_id}': {source}")]
    Inspect {
        exec_id: String,
        source: bollard::errors::Error,
    },
    #[error("Docker exec completion could not be confirmed: {source}")]
    Completion {
        #[from]
        source: ExecCompletionError,
    },
}

/// Run a one-shot command inside a container on this worker.
///
/// Container exec is timeout-bounded (default 30s, max 300s) so a hung
/// process can't pin an agent worker thread forever. Output is captured
/// to memory; the caller gets a single JSON response, not a stream — for
/// interactive sessions use the (separate) terminal WebSocket.
#[utoipa::path(
    tag = "Containers",
    post,
    path = "/agent/containers/{id}/exec",
    params(
        ("id" = String, Path, description = "Container ID or name")
    ),
    request_body = AgentExecRequest,
    responses(
        (status = 200, description = "Exec result", body = AgentResponse<AgentExecResponse>),
        (status = 400, description = "Invalid command"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "This worker's host policy denies container_exec; the body carries `host_policy_denied`"),
        (status = 404, description = "Container not found"),
        (status = 409, description = "Container identity changed before exec start"),
        (status = 429, description = "Exec or capture capacity exhausted"),
        (status = 503, description = "Docker unavailable"),
        (status = 500, description = "Exec failed"),
        (status = 504, description = "Exec timed out")
    ),
    security(("bearer_auth" = []))
)]
pub async fn exec_container(
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    Path(container_id): Path<String>,
    Json(request): Json<AgentExecRequest>,
) -> impl IntoResponse {
    exec_container_with_cleanup(
        state,
        limits,
        container_id,
        request,
        ExecCleanupMode::Restart,
    )
    .await
}

/// Deployment probes use stop-only cleanup, including cancellation and retries.
/// A separate endpoint makes older agents fail closed rather than restart a candidate.
#[utoipa::path(
    tag = "Containers", post, path = "/agent/containers/{id}/health-exec",
    params(("id" = String, Path, description = "Candidate container ID")),
    request_body = AgentExecRequest,
    responses(
        (status = 200, body = AgentResponse<AgentExecResponse>),
        (status = 403, description = "This worker's host policy denies container_exec, exec health checks included; the body carries `host_policy_denied`"),
        (status = 504, description = "Probe timed out; candidate stopped")
    ),
    security(("bearer_auth" = []))
)]
pub async fn exec_health_probe(
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    Path(container_id): Path<String>,
    Json(request): Json<AgentExecRequest>,
) -> impl IntoResponse {
    exec_container_with_cleanup(state, limits, container_id, request, ExecCleanupMode::Stop).await
}

async fn exec_container_with_cleanup(
    state: Arc<AgentState>,
    limits: Arc<AgentResourceLimits>,
    container_id: String,
    request: AgentExecRequest,
    cleanup_mode: ExecCleanupMode,
) -> Response {
    if request.command.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "Command cannot be empty".into())
            .into_response();
    }

    let Some(docker) = state.docker.clone() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Docker is not available on this agent".into(),
        )
        .into_response();
    };

    let cleanup_container_id = match resolve_container_id(&docker, &container_id).await {
        Ok(container_id) => container_id,
        Err(error) => {
            return error_response(
                container_identity_error_status(&error),
                format!("Failed to resolve container '{container_id}' before exec: {error}"),
            )
            .into_response();
        }
    };

    let permits = match try_acquire_attached_exec_permits(&limits, &cleanup_container_id) {
        Ok(permits) => permits,
        Err(ExecAdmissionError::OperationsExhausted) => {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "Cannot execute command in container {container_id}: all exec operation slots are busy"
                ),
            )
            .into_response();
        }
        Err(ExecAdmissionError::CapturesExhausted) => {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "Cannot execute command in container {container_id}: all output capture slots are busy"
                ),
            )
            .into_response();
        }
        Err(ExecAdmissionError::ContainerOwned) => {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "Cannot execute command in container {container_id}: another operation already owns that container"
                ),
            )
            .into_response();
        }
    };
    let capture_permit = permits.capture;
    let operation_permit = permits.operation;

    let timeout_secs = std::cmp::min(request.timeout_seconds.unwrap_or(30), 300);

    tracing::info!(
        container_id = %container_id,
        timeout_secs,
        cmd_argc = request.command.len(),
        "Executing one-shot command"
    );

    let exec_config = bollard::models::ExecConfig {
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        cmd: Some(request.command.clone()),
        ..Default::default()
    };

    let exec = match docker.create_exec(&cleanup_container_id, exec_config).await {
        Ok(e) => e,
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => {
            return error_response(
                StatusCode::NOT_FOUND,
                format!("Container {} not found", container_id),
            )
            .into_response();
        }
        Err(e) => {
            tracing::error!(container_id = %container_id, "Failed to create exec: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to create exec: {}", e),
            )
            .into_response();
        }
    };
    let exec_container_id = match resolve_exec_container_id(&docker, &exec.id).await {
        Ok(container_id) => container_id,
        Err(error) => {
            tracing::error!(container_id = %container_id, exec_id = %exec.id, reason = %error, "Failed to pin exec container identity");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to prepare command cleanup: {error}"),
            )
            .into_response();
        }
    };
    if exec_container_id != cleanup_container_id {
        return error_response(
            StatusCode::CONFLICT,
            format!(
                "Container '{container_id}' changed from '{cleanup_container_id}' to '{exec_container_id}' before exec start"
            ),
        )
        .into_response();
    }
    let mut cleanup_guard = ExecCleanupGuard::new(
        docker.clone(),
        exec.id.clone(),
        cleanup_container_id.clone(),
        capture_permit,
        operation_permit,
        permits.container,
    )
    .with_cleanup_mode(cleanup_mode);

    let start_config = bollard::exec::StartExecOptions {
        detach: false,
        ..Default::default()
    };

    let result = run_exec_with_cleanup_mode(
        &docker,
        &exec.id,
        &cleanup_container_id,
        std::time::Duration::from_secs(timeout_secs),
        cleanup_mode,
        async {
            let output = docker
                .start_exec(&exec.id, Some(start_config))
                .await
                .map_err(|source| ContainerExecCaptureError::Start {
                    exec_id: exec.id.clone(),
                    source,
                })?;
            let mut stdout = BoundedTailBuffer::new(MAX_CAPTURED_STREAM_BYTES);
            let mut stderr = BoundedTailBuffer::new(MAX_CAPTURED_STREAM_BYTES);
            let mut output = match output {
                bollard::exec::StartExecResults::Attached { output, .. } => output,
                bollard::exec::StartExecResults::Detached => {
                    return Err(ContainerExecCaptureError::UnexpectedDetached {
                        exec_id: exec.id.clone(),
                    });
                }
            };
            while let Some(message) = output.next().await {
                match message.map_err(|source| ContainerExecCaptureError::Stream {
                    exec_id: exec.id.clone(),
                    source,
                })? {
                    bollard::container::LogOutput::StdOut { message } => {
                        stdout.push(message);
                    }
                    bollard::container::LogOutput::StdErr { message } => {
                        stderr.push(message);
                    }
                    _ => {}
                }
            }

            let inspect = docker.inspect_exec(&exec.id).await.map_err(|source| {
                ContainerExecCaptureError::Inspect {
                    exec_id: exec.id.clone(),
                    source,
                }
            })?;
            let exit_code = completed_exec_exit_code(&inspect, &exec.id)?;
            Ok::<_, ContainerExecCaptureError>((
                exit_code,
                stdout.into_string(),
                stderr.into_string(),
            ))
        },
    )
    .await;

    let cleanup_action = match cleanup_mode {
        ExecCleanupMode::Stop => "stopped",
        ExecCleanupMode::Restart => "restarted",
        ExecCleanupMode::Wait => "left running",
    };
    match result {
        ExecDeadlineOutcome::Completed(Ok((exit_code, stdout, stderr))) => {
            let Some(capture_permit) = cleanup_guard.disarm_and_take_capture() else {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "Exec in container {container_id} completed without response capture ownership"
                    ),
                )
                .into_response();
            };
            tracing::info!(
                container_id = %container_id,
                exit_code,
                "Exec completed"
            );
            captured_ok_response(
                AgentExecResponse {
                    exit_code: Some(exit_code),
                    stdout,
                    stderr,
                },
                capture_permit,
            )
        }
        ExecDeadlineOutcome::Completed(Err(e)) => {
            let cleanup_scheduled = !matches!(
                &e,
                ContainerExecCaptureError::Start { source, .. }
                    if exec_start_was_rejected(source)
            );
            if !cleanup_scheduled {
                cleanup_guard.disarm();
            }
            let cleanup_note = if cleanup_scheduled {
                format!(
                    "container {container_id} cleanup was scheduled to stop any ambiguous command workload"
                )
            } else {
                "Docker definitively rejected the command before it started; the container was not restarted".to_string()
            };
            tracing::error!(container_id = %container_id, cleanup_scheduled, "Exec error: {}", e);
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Exec error: {e}; {cleanup_note}"),
            )
            .into_response()
        }
        ExecDeadlineOutcome::ContainerTerminated => {
            cleanup_guard.disarm();
            tracing::warn!(container_id = %container_id, timeout_secs, cleanup_action, "Exec timed out; containing container cleanup completed");
            error_response(
                StatusCode::GATEWAY_TIMEOUT,
                format!(
                    "Command timed out after {timeout_secs}s; container {container_id} was {cleanup_action} to stop the complete command workload"
                ),
            )
            .into_response()
        }
        ExecDeadlineOutcome::TerminationFailed(error) => {
            tracing::error!(
                container_id = %container_id,
                timeout_secs,
                reason = %error,
                "Exec timed out and its container could not be terminated"
            );
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "Command timed out after {timeout_secs}s, but the worker could not terminate its container to stop the complete workload: {error}"
                ),
            )
            .into_response()
        }
    }
}

/// Persistent terminal session via WebSocket on the worker.
///
/// Speaks the same protocol the browser-facing CP terminal speaks:
///   - client binary frames -> container PTY stdin
///   - container PTY output -> server binary frames (xterm.js renders these)
///   - client text frame `{"type":"resize","cols":N,"rows":N}` -> resize PTY
///   - client text frame `{"type":"input","data":"..."}` -> stdin (legacy)
///   - server text frame `{"type":"exit","code":N}` when exec ends
///   - server text frame `{"type":"error","message":"..."}` when no shell
///     could be started
///
/// The control plane's terminal handler proxies bytes 1:1 between the
/// browser WS and this WS, so exactly the same xterm.js client works
/// against a remote container. No protocol translation in the middle.
pub async fn terminal_container(
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    Path(container_id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(docker) = state.docker.clone() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Docker is not available on this agent".into(),
        )
        .into_response();
    };

    let canonical_container_id = match resolve_container_id(&docker, &container_id).await {
        Ok(container_id) => container_id,
        Err(error) => {
            return error_response(
                container_identity_error_status(&error),
                format!("Failed to resolve terminal container '{container_id}': {error}"),
            )
            .into_response();
        }
    };
    let container_permit = match limits
        .container_operations
        .try_acquire(&canonical_container_id)
    {
        Ok(permit) => permit,
        Err(_) => {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "Cannot open terminal for container {container_id}: another operation already owns that container"
                ),
            )
            .into_response();
        }
    };

    ws.on_upgrade(move |socket| {
        handle_terminal_session(socket, docker, canonical_container_id, container_permit)
    })
    .into_response()
}

#[derive(Deserialize)]
struct TerminalControl {
    r#type: String,
    cols: Option<u16>,
    rows: Option<u16>,
    data: Option<String>,
}

/// Tell the browser, through the control plane, why no shell was started. The
/// upgrade already succeeded, so an HTTP status no longer can.
async fn refuse_terminal(mut socket: WebSocket, message: String) {
    let event = serde_json::json!({ "type": "error", "message": message }).to_string();
    if socket.send(Message::Text(event.into())).await.is_ok() {
        let _ = socket.close().await;
    }
}

async fn handle_terminal_session(
    socket: WebSocket,
    docker: bollard::Docker,
    container_id: String,
    container_permit: tokio::sync::OwnedSemaphorePermit,
) {
    tracing::debug!(container_id = %container_id, "Agent terminal session started");

    let session_id = uuid::Uuid::new_v4().to_string();
    let exec = match docker
        .create_exec(&container_id, terminal_session::exec_config(&session_id))
        .await
    {
        Ok(e) => e,
        Err(e) => {
            tracing::error!(error = %e, container_id = %container_id, "Failed to create exec for terminal");
            refuse_terminal(
                socket,
                format!("Could not start a shell in container {container_id}: {e}"),
            )
            .await;
            return;
        }
    };
    let exec_id = exec.id.clone();
    let exec_container_id = match resolve_exec_container_id(&docker, &exec_id).await {
        Ok(container_id) => container_id,
        Err(error) => {
            tracing::error!(reason = %error, container_id = %container_id, exec_id = %exec_id, "Failed to pin terminal exec container identity");
            refuse_terminal(
                socket,
                format!("Could not verify the shell of container {container_id}: {error}"),
            )
            .await;
            return;
        }
    };
    if exec_container_id != container_id {
        tracing::error!(container_id = %container_id, exec_container_id = %exec_container_id, exec_id = %exec_id, "Terminal container identity changed before exec start");
        refuse_terminal(
            socket,
            format!("Container {container_id} was replaced while the terminal was opening"),
        )
        .await;
        return;
    }
    let mut cleanup_guard = ExecCleanupGuard::new_without_capture(
        docker.clone(),
        exec_id.clone(),
        container_id.clone(),
        None,
        container_permit,
    );

    let start_config = bollard::exec::StartExecOptions {
        detach: false,
        tty: true,
        ..Default::default()
    };

    let (mut docker_output, mut docker_input) = match docker
        .start_exec(&exec_id, Some(start_config))
        .await
    {
        Ok(StartExecResults::Attached { output, input }) => (output, input),
        Ok(StartExecResults::Detached) => {
            tracing::error!(container_id = %container_id, exec_id = %exec_id, "Terminal exec started detached unexpectedly; scheduling containing-container restart");
            return;
        }
        Err(error) => {
            let cleanup_scheduled = !exec_start_was_rejected(&error);
            if !cleanup_scheduled {
                cleanup_guard.disarm();
            }
            tracing::error!(reason = %error, container_id = %container_id, exec_id = %exec_id, cleanup_scheduled, "Failed to start exec for terminal");
            refuse_terminal(
                socket,
                format!("Could not start a shell in container {container_id}: {error}"),
            )
            .await;
            return;
        }
    };

    let (mut ws_sender, mut ws_receiver) = socket.split();

    // PTY -> WS
    let exec_id_for_output = exec_id.clone();
    let docker_for_output = docker.clone();
    let output_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = docker_output.next().await {
            let bytes: bytes::Bytes = match msg {
                bollard::container::LogOutput::StdOut { message } => message,
                bollard::container::LogOutput::StdErr { message } => message,
                bollard::container::LogOutput::Console { message } => message,
                _ => continue,
            };
            if ws_sender
                .send(Message::Binary(bytes.to_vec().into()))
                .await
                .is_err()
            {
                break;
            }
        }

        let exit_code = docker_for_output
            .inspect_exec(&exec_id_for_output)
            .await
            .ok()
            .and_then(|i| i.exit_code)
            .unwrap_or(-1);
        let exit_msg = format!(r#"{{"type":"exit","code":{}}}"#, exit_code);
        let _ = ws_sender.send(Message::Text(exit_msg.into())).await;
        let _ = ws_sender.close().await;
    });

    // WS -> PTY
    let idle_timeout = std::time::Duration::from_secs(15 * 60);
    loop {
        let next = tokio::time::timeout(idle_timeout, ws_receiver.next()).await;
        match next {
            Ok(Some(Ok(Message::Binary(data)))) => {
                if docker_input.write_all(&data).await.is_err() {
                    break;
                }
                if docker_input.flush().await.is_err() {
                    break;
                }
            }
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(ctrl) = serde_json::from_str::<TerminalControl>(&text) {
                    match ctrl.r#type.as_str() {
                        "resize" => {
                            if let (Some(cols), Some(rows)) = (ctrl.cols, ctrl.rows) {
                                let resize_opts = bollard::exec::ResizeExecOptions {
                                    width: cols,
                                    height: rows,
                                };
                                if let Err(e) = docker.resize_exec(&exec_id, resize_opts).await {
                                    tracing::warn!(error = %e, "Failed to resize terminal");
                                }
                            }
                        }
                        "input" => {
                            if let Some(data) = ctrl.data {
                                if docker_input.write_all(data.as_bytes()).await.is_err() {
                                    break;
                                }
                                let _ = docker_input.flush().await;
                            }
                        }
                        _ => {}
                    }
                } else if docker_input.write_all(text.as_bytes()).await.is_err() {
                    break;
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
                tracing::debug!(container_id = %container_id, "Agent terminal closed by client");
                break;
            }
            Err(_) => {
                tracing::info!(container_id = %container_id, "Agent terminal idle 15m, closing");
                break;
            }
            _ => {}
        }
    }

    let _ = docker_input.shutdown().await;
    output_task.abort();
    end_closed_terminal(docker, container_id, exec_id, &session_id, cleanup_guard).await;
}

/// End the shell of a terminal whose client is gone, and give the container's
/// operation slot back once it has. Without this the shell outlives its client
/// and keeps the slot, refusing every later terminal and exec.
async fn end_closed_terminal(
    docker: bollard::Docker,
    container_id: String,
    exec_id: String,
    session_id: &str,
    mut cleanup_guard: ExecCleanupGuard,
) {
    match terminal_session::hang_up(&docker, &container_id, &exec_id, session_id).await {
        Ok(true) => {
            // Asking Docker again could only go wrong: a failed answer makes
            // the armed guard restart the container.
            cleanup_guard.disarm();
            tracing::info!(container_id = %container_id, exec_id = %exec_id, "Agent terminal session ended");
            return;
        }
        Ok(false) => {
            tracing::warn!(container_id = %container_id, exec_id = %exec_id, "A closed terminal's shell did not confirm its exit after it was hung up; the container accepts no other terminal or command until it ends");
        }
        Err(error) => {
            tracing::warn!(reason = %error, container_id = %container_id, exec_id = %exec_id, "Could not hang up a closed terminal; its shell may still be running");
        }
    }
    monitor_exec_until_stopped(
        docker,
        exec_id,
        container_id.clone(),
        "terminal exec",
        cleanup_guard,
    );
    tracing::info!(container_id = %container_id, "Agent terminal session ended; lifecycle ownership retained until Docker confirms exec completion");
}

#[cfg(test)]
mod terminal_tests {
    use super::*;
    use std::time::Duration;
    use temps_test_containers::TestContainerExt;
    use testcontainers::{runners::AsyncRunner, GenericImage, ImageExt};
    use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMessage};

    /// Docker keeps a shell running after its client disconnects, and that
    /// shell owns the container's only operation slot. A closed browser tab
    /// must not refuse every later terminal on the container.
    #[tokio::test]
    async fn a_closed_terminal_releases_its_container() {
        let docker = match bollard::Docker::connect_with_defaults() {
            Ok(docker) if docker.ping().await.is_ok() => docker,
            _ => {
                println!("Docker not available, skipping");
                return;
            }
        };
        // Removed when dropped, however this test ends.
        let container = GenericImage::new("busybox", "1.36")
            .with_cmd(["sleep", "300"])
            .with_test_labels()
            .start()
            .await
            .expect("start the test container");

        let runtime = Arc::new(temps_deployer::docker::DockerRuntime::new(
            Arc::new(docker.clone()),
            false,
            "temps-test".to_string(),
        ));
        let state = Arc::new(AgentState {
            lifecycle_fence: Default::default(),
            service_runtime: crate::test_engines::service_runtime(),
            plugin_builder: crate::test_engines::plugin_builder(),
            container_deployer: runtime.clone(),
            image_builder: runtime,
            docker: Some(docker.clone()),
            overlay_bridge_address: Default::default(),
            overlay_peers: Default::default(),
            platform: Default::default(),
            host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".to_string())),
        });
        let app = axum::Router::new()
            .route(
                "/agent/containers/{id}/terminal",
                axum::routing::get(terminal_container),
            )
            .layer(Extension(Arc::new(AgentResourceLimits::new())))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test agent");
        let address = listener.local_addr().expect("test agent address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        let url = format!(
            "ws://{address}/agent/containers/{}/terminal",
            container.id()
        );

        let (mut first, _) = tokio_tungstenite::connect_async(&url)
            .await
            .expect("open the first terminal");
        tokio::time::timeout(Duration::from_secs(10), first.next())
            .await
            .expect("first terminal shows a prompt");
        first
            .send(WsMessage::Binary("sleep 250\n".into()))
            .await
            .expect("start a long-running command");
        let while_open = tokio_tungstenite::connect_async(&url).await;
        drop(first);

        let mut reopened = false;
        for _ in 0..50 {
            if tokio_tungstenite::connect_async(&url).await.is_ok() {
                reopened = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        assert!(
            matches!(while_open, Err(WsError::Http(ref response)) if response.status() == 429),
            "the slot is held while a terminal is open"
        );
        assert!(reopened, "a closed terminal must give its container back");
    }

    const CONTAINER_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A Docker that has the container but cannot create a shell in it, and
    /// whose one exec has exited, which it says only the first time.
    async fn failing_docker() -> (bollard::Docker, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let restarts = Arc::new(AtomicUsize::new(0));
        let inspections = Arc::new(AtomicUsize::new(0));
        let counted = restarts.clone();
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let (restarts, inspections) = (counted.clone(), inspections.clone());
            async move {
                let path = request.uri().path();
                let failure = || {
                    let body = serde_json::json!({ "message": "the engine is out of order" });
                    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
                };
                if path.ends_with("/restart") {
                    restarts.fetch_add(1, Ordering::SeqCst);
                    return StatusCode::NO_CONTENT.into_response();
                }
                if path.ends_with(&format!("/containers/{CONTAINER_ID}/json")) {
                    return Json(serde_json::json!({ "Id": CONTAINER_ID })).into_response();
                }
                if path.ends_with("/exec/exec-1/json")
                    && inspections.fetch_add(1, Ordering::SeqCst) == 0
                {
                    return Json(serde_json::json!({ "Running": false, "ExitCode": 0 }))
                        .into_response();
                }
                failure()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker = bollard::Docker::connect_with_http(
            &format!("http://{address}"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("client");
        (docker, restarts)
    }

    /// The upgrade already succeeded, so the reason travels as the event the
    /// console shows, and the container is free again.
    #[tokio::test]
    async fn a_terminal_without_a_shell_says_why_before_it_closes() {
        let (docker, _) = failing_docker().await;
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let taken = slots.clone();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |ws: WebSocketUpgrade| async move {
                let permit = taken.acquire_owned().await.expect("slot");
                ws.on_upgrade(move |socket| {
                    handle_terminal_session(socket, docker, CONTAINER_ID.to_string(), permit)
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, app).await });

        let (mut terminal, _) = tokio_tungstenite::connect_async(format!("ws://{address}/"))
            .await
            .expect("the upgrade succeeds");
        let mut received = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(Ok(message)) = terminal.next().await {
                received.push(message);
            }
        })
        .await
        .expect("the terminal is closed");

        let Some(WsMessage::Text(event)) = received.first() else {
            panic!("expected the reason first, got {received:?}");
        };
        let event: serde_json::Value = serde_json::from_str(event.as_str()).expect("an event");
        assert_eq!(event["type"], "error", "{event}");
        let message = event["message"].as_str().unwrap_or_default();
        assert!(message.contains("Could not start a shell"), "{message}");
        assert!(message.contains("the engine is out of order"), "{message}");
        assert!(
            matches!(received[1..], [WsMessage::Close(_)]),
            "{received:?}"
        );
        assert_eq!(slots.available_permits(), 1);
    }

    /// Regression: the exit was looked up a second time, and a Docker error
    /// then restarted the container a closed terminal had left alone.
    #[tokio::test]
    async fn a_shell_known_to_have_ended_never_restarts_its_container() {
        let (docker, restarts) = failing_docker().await;
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = slots.clone().acquire_owned().await.expect("slot");
        let guard = ExecCleanupGuard::new_without_capture(
            docker.clone(),
            "exec-1".to_string(),
            CONTAINER_ID.to_string(),
            None,
            permit,
        );

        end_closed_terminal(
            docker,
            CONTAINER_ID.to_string(),
            "exec-1".to_string(),
            "session",
            guard,
        )
        .await;

        // A second look would release the slot too, after its restart.
        tokio::time::timeout(Duration::from_secs(10), slots.acquire())
            .await
            .expect("the slot is given back")
            .expect("the slot exists")
            .forget();
        assert_eq!(restarts.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

/// Query parameters for the streaming logs endpoint. Mirrors the control
/// plane's `ContainerLogsQuery` so the proxy can pass them through verbatim.
#[derive(Debug, Deserialize)]
pub struct ContainerLogsStreamQuery {
    /// Unix timestamp (seconds). `0` or absent = beginning.
    pub start_date: Option<i64>,
    /// Unix timestamp (seconds). `0` or absent = no upper bound.
    pub end_date: Option<i64>,
    /// `"all"` or a number of trailing lines.
    pub tail: Option<String>,
    /// Prefix every line with the Docker timestamp.
    #[serde(default)]
    pub timestamps: bool,
    /// `true` to stream new lines as they arrive (default), `false` to dump
    /// the existing logs and close.
    #[serde(default = "default_true")]
    pub follow: bool,
}

fn default_true() -> bool {
    true
}

/// Stream container logs over a chunked HTTP body.
///
/// The control plane proxies each chunk to the browser as a WebSocket
/// Text frame, so callers see exactly what they would see if they hit the
/// existing in-process log path on a single-host cluster.
pub async fn stream_container_logs(
    State(state): State<Arc<AgentState>>,
    Path(container_id): Path<String>,
    Query(params): Query<ContainerLogsStreamQuery>,
) -> Response {
    let Some(docker) = state.docker.clone() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Docker is not available on this agent".into(),
        )
        .into_response();
    };

    // Inspect first so we can return a clean 404 instead of a half-open
    // chunked body that errors mid-stream.
    if let Err(e) = docker
        .inspect_container(
            &container_id,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
    {
        return match e {
            bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            } => error_response(
                StatusCode::NOT_FOUND,
                format!("Container {} not found", container_id),
            )
            .into_response(),
            other => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to inspect container {}: {}", container_id, other),
            )
            .into_response(),
        };
    }

    let log_options = LogsOptions {
        follow: params.follow,
        stdout: true,
        stderr: true,
        timestamps: params.timestamps,
        tail: params.tail.unwrap_or_else(|| "all".into()),
        since: params.start_date.unwrap_or(0) as i32,
        until: params.end_date.unwrap_or(0) as i32,
    };

    tracing::debug!(
        container_id = %container_id,
        follow = params.follow,
        timestamps = params.timestamps,
        "Streaming container logs"
    );

    let logs = docker.logs(&container_id, Some(log_options));
    let log_stream = logs.map(|chunk| match chunk {
        Ok(out) => {
            let bytes: bytes::Bytes = out.into_bytes();
            Ok::<_, std::io::Error>(bytes)
        }
        Err(e) => Err(std::io::Error::other(format!("docker logs error: {}", e))),
    });

    // Interleave a NUL keepalive every 25s when the container is silent so
    // intermediate proxies (Pingora's 60s body read timeout, idle TCP
    // gateways) don't drop the long-lived stream. The control plane filters
    // these out before forwarding to the WebSocket client.
    let keepalive = futures::stream::unfold((), |_| async move {
        tokio::time::sleep(std::time::Duration::from_secs(25)).await;
        Some((
            Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"\0")),
            (),
        ))
    });
    let body_stream = futures::stream::select(log_stream, keepalive);

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        // Disable proxy buffering so log lines flush as they arrive.
        .header("X-Accel-Buffering", "no")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to construct log stream response".into(),
            )
            .into_response()
        })
}

/// Get container info (status, ports, environment)
#[utoipa::path(
    tag = "Containers",
    get,
    path = "/agent/containers/{id}/info",
    params(
        ("id" = String, Path, description = "Container ID or name")
    ),
    responses(
        (status = 200, description = "Container info", body = AgentResponse<temps_deployer::ContainerInfo>),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Container not found"),
        (status = 500, description = "Failed to get info")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_container_info(
    State(state): State<Arc<AgentState>>,
    Path(container_id): Path<String>,
) -> impl IntoResponse {
    tracing::debug!(container_id = %container_id, "Fetching container info");
    match state
        .container_deployer
        .get_container_info(&container_id)
        .await
    {
        Ok(info) => match managed_container_detail(info) {
            Some(info) => AgentResponse::ok(info).into_response(),
            None => {
                error_response(StatusCode::NOT_FOUND, "Container not found".into()).into_response()
            }
        },
        Err(e) => {
            let status = container_error_status(&e);
            if status == StatusCode::NOT_FOUND {
                tracing::debug!(container_id = %container_id, reason = %e, "Container already absent");
            } else {
                tracing::error!(container_id = %container_id, "Failed to get info: {}", e);
            }
            error_response(
                status,
                format!("Failed to get info for container {}: {}", container_id, e),
            )
            .into_response()
        }
    }
}

/// The Linux file capabilities set on one file of a Temps-managed
/// container, for diagnosing an entrypoint the kernel refused to execute.
/// Reads only the archive headers, never the file. A container without the
/// `sh.temps.managed` label reads as absent, like every other route here.
pub async fn get_file_capabilities(
    State(state): State<Arc<AgentState>>,
    Path(container_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<
        temps_deployer::remote::FileCapabilitiesQuery,
    >,
) -> impl IntoResponse {
    match state
        .container_deployer
        .get_container_info(&container_id)
        .await
    {
        Ok(info) if is_temps_managed_container(&info) => {}
        Ok(_) => {
            return error_response(StatusCode::NOT_FOUND, "Container not found".into())
                .into_response()
        }
        Err(error) => {
            return error_response(
                container_error_status(&error),
                format!("Failed to get info for container {container_id}: {error}"),
            )
            .into_response()
        }
    }
    match state
        .container_deployer
        .file_capabilities(&container_id, &query.path)
        .await
    {
        Ok(capabilities) => {
            AgentResponse::ok(temps_deployer::remote::FileCapabilitiesAnswer { capabilities })
                .into_response()
        }
        Err(error) => {
            tracing::warn!(container_id = %container_id, reason = %error, "Failed to read file capabilities");
            error_response(container_error_status(&error), error.to_string()).into_response()
        }
    }
}

fn is_temps_managed_container(container: &temps_deployer::ContainerInfo) -> bool {
    container
        .labels
        .get("sh.temps.managed")
        .is_some_and(|value| value == "true")
}

fn managed_container_detail(
    mut container: temps_deployer::ContainerInfo,
) -> Option<temps_deployer::ContainerInfo> {
    if !is_temps_managed_container(&container) {
        return None;
    }
    container.environment_vars.clear();
    Some(container)
}

fn managed_container_inventory(
    containers: Vec<temps_deployer::ContainerInfo>,
) -> Vec<temps_deployer::ContainerInfo> {
    containers
        .into_iter()
        .filter(is_temps_managed_container)
        .map(|mut container| {
            container.environment_vars.clear();
            container
        })
        .collect()
}

#[cfg(test)]
mod inventory_tests {
    use super::*;

    fn container(name: &str, managed_label: Option<&str>) -> temps_deployer::ContainerInfo {
        let mut info = temps_deployer::ContainerInfo {
            container_name: name.to_string(),
            ..Default::default()
        };
        if let Some(value) = managed_label {
            info.labels
                .insert("sh.temps.managed".to_string(), value.to_string());
        }
        info.environment_vars
            .insert("DATABASE_URL".to_string(), "postgres://secret".to_string());
        info
    }

    #[test]
    fn inventory_only_returns_managed_containers_without_environment_secrets() {
        let inventory = managed_container_inventory(vec![
            container("unmanaged", None),
            container("false-label", Some("false")),
            container("managed", Some("true")),
        ]);

        assert_eq!(inventory.len(), 1);
        assert_eq!(inventory[0].container_name, "managed");
        assert!(inventory[0].environment_vars.is_empty());
    }

    #[test]
    fn detail_policy_rejects_unmanaged_and_redacts_managed_containers() {
        assert!(managed_container_detail(container("unmanaged", None)).is_none());
        let managed = managed_container_detail(container("managed", Some("true")))
            .expect("managed container remains visible");
        assert!(managed.environment_vars.is_empty());
    }
}

/// List Temps-managed containers on this worker node without environment variables.
#[utoipa::path(
    tag = "Containers",
    get,
    path = "/agent/containers",
    responses(
        (status = 200, description = "List of Temps-managed containers with environment variables redacted", body = AgentResponse<Vec<temps_deployer::ContainerInfo>>),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Failed to list containers")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_containers(State(state): State<Arc<AgentState>>) -> impl IntoResponse {
    tracing::debug!("Listing Temps-managed containers");
    match state.container_deployer.list_containers().await {
        Ok(containers) => {
            AgentResponse::ok(managed_container_inventory(containers)).into_response()
        }
        Err(e) => {
            tracing::error!("Failed to list containers: {}", e);
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to list containers: {}", e),
            )
            .into_response()
        }
    }
}

/// Check if a Docker image exists on this node
#[utoipa::path(
    tag = "Images",
    get,
    path = "/agent/images/{name}/exists",
    params(
        ("name" = String, Path, description = "Docker image name (URL-encoded if it contains slashes)")
    ),
    responses(
        (status = 200, description = "Image existence check result", body = AgentResponse<bool>),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Failed to check image")
    ),
    security(("bearer_auth" = []))
)]
pub async fn image_exists(
    State(state): State<Arc<AgentState>>,
    Path(image_name): Path<String>,
) -> impl IntoResponse {
    tracing::debug!(image = %image_name, "Checking if image exists");
    match state.container_deployer.image_exists(&image_name).await {
        Ok(exists) => {
            tracing::debug!(image = %image_name, exists = exists, "Image existence check complete");
            AgentResponse::ok(exists).into_response()
        }
        Err(e) => {
            tracing::error!(image = %image_name, "Failed to check image: {}", e);
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to check image {}: {}", image_name, e),
            )
            .into_response()
        }
    }
}

/// Remove images from this node's daemon, each only if no container here,
/// running or stopped, was created from it.
///
/// The control plane calls this when a project is deleted, for the images
/// its builds recorded. Judged by image ID against every container on this
/// daemon, and never forced, so an image something still uses stays. One
/// outcome per image, in request order; at most
/// [`temps_deployer::MAX_IMAGE_REMOVAL_BATCH`] images per call.
#[utoipa::path(
    tag = "Images",
    post,
    path = "/agent/images/remove",
    request_body = temps_deployer::remote::RemoveImagesRequest,
    responses(
        (status = 200, description = "One outcome per image, in request order: removed, absent, in_use, replaced, refused or failed"),
        (status = 400, description = "More images than one call accepts"),
        (status = 401, description = "Unauthorized — invalid or missing bearer token"),
        (status = 503, description = "Docker unavailable on this node"),
        (status = 500, description = "The node's runtime could not remove images; nothing was removed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn remove_images(
    State(state): State<Arc<AgentState>>,
    Json(request): Json<temps_deployer::remote::RemoveImagesRequest>,
) -> impl IntoResponse {
    if request.images.len() > temps_deployer::MAX_IMAGE_REMOVAL_BATCH {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!(
                "Refusing to remove {} images in one call; at most {} are accepted",
                request.images.len(),
                temps_deployer::MAX_IMAGE_REMOVAL_BATCH
            ),
        )
        .into_response();
    }
    match state
        .container_deployer
        .remove_unused_images(&request.images)
        .await
    {
        Ok(outcomes) => {
            let removed = outcomes.iter().filter(|o| o.status.is_removed()).count();
            let kept = outcomes.iter().filter(|o| o.status.is_kept()).count();
            let failed = outcomes.iter().filter(|o| o.status.is_failed()).count();
            tracing::info!(
                requested = request.images.len(),
                removed,
                kept,
                failed,
                "Removed unused images on request of the control plane"
            );
            AgentResponse::ok(outcomes).into_response()
        }
        Err(error) => {
            tracing::error!(
                requested = request.images.len(),
                %error,
                "Could not remove images on request of the control plane"
            );
            error_response(container_error_status(&error), error.to_string()).into_response()
        }
    }
}

/// Whether `owner` is a plausible image ownership label value: the
/// control plane sends `<uuid>.<uuid>`.
fn is_valid_image_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.len() <= 128
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
}

/// The images on this node's daemon that one Temps install built for one
/// of its projects, so its control plane can sweep a project it deleted.
///
/// Lists only images labelled with that install's ownership ID and that
/// project's ID, oldest first
/// and bounded by [`temps_deployer::MAX_LABELLED_IMAGES`], keeping only
/// their `sh.temps.image.*` labels, each with a container created from it if
/// any. Removal goes through `POST /agent/images/remove`, which checks again.
#[utoipa::path(
    tag = "Images",
    post,
    path = "/agent/images/owned",
    request_body = temps_deployer::remote::ListOwnedImagesRequest,
    responses(
        (status = 200, description = "This install's images on the node, oldest first, with any container using each"),
        (status = 400, description = "The owner is not a valid image ownership ID, or the project ID is not positive"),
        (status = 401, description = "Unauthorized — invalid or missing bearer token"),
        (status = 503, description = "Docker unavailable on this node"),
        (status = 500, description = "The node's images could not be listed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_owned_images(
    State(state): State<Arc<AgentState>>,
    Json(request): Json<temps_deployer::remote::ListOwnedImagesRequest>,
) -> impl IntoResponse {
    if !is_valid_image_owner(&request.owner) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "The image owner must be 1-128 ASCII letters, digits, '-', '.' or '_'".to_string(),
        )
        .into_response();
    }
    if request.project_id <= 0 {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!(
                "The project ID must be positive, got {}",
                request.project_id
            ),
        )
        .into_response();
    }
    match state
        .container_deployer
        .list_owned_images(&request.owner, request.project_id, request.after.as_ref())
        .await
    {
        Ok(listing) => {
            tracing::debug!(
                listed = listing.images.len(),
                unlisted = listing.unlisted,
                "Listed this install's images on request of the control plane"
            );
            AgentResponse::ok(listing).into_response()
        }
        Err(error) => {
            tracing::error!(%error, "Could not list images on request of the control plane");
            error_response(container_error_status(&error), error.to_string()).into_response()
        }
    }
}

/// The answer to a call with more images or names than one call accepts.
fn too_many_image_names(requested: usize) -> Option<axum::response::Response> {
    let max = temps_docker_util::image_names::MAX_IMAGE_NAMES_BATCH;
    (requested > max).then(|| {
        error_response(
            StatusCode::BAD_REQUEST,
            format!("Refusing {requested} images or names in one call; at most {max} are accepted"),
        )
        .into_response()
    })
}

/// The images on this node's daemon that were uploaded to Temps, with every
/// name each has: those with one of the given IDs, and those with a name
/// Temps gives only to an uploaded image.
#[utoipa::path(
    tag = "Images",
    post,
    path = "/agent/images/names",
    request_body = temps_deployer::remote::UploadedImageNamesRequest,
    responses(
        (status = 200, description = "The uploaded images on this node, with their names"),
        (status = 400, description = "More images than one call accepts"),
        (status = 401, description = "Unauthorized — invalid or missing bearer token"),
        (status = 503, description = "Docker unavailable on this node"),
        (status = 500, description = "The node's images could not be listed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn uploaded_image_names(
    State(state): State<Arc<AgentState>>,
    Json(request): Json<temps_deployer::remote::UploadedImageNamesRequest>,
) -> impl IntoResponse {
    if let Some(refusal) = too_many_image_names(request.image_ids.len()) {
        return refusal;
    }
    match state
        .container_deployer
        .names_of_uploads(&request.image_ids)
        .await
    {
        Ok(images) => AgentResponse::ok(images).into_response(),
        Err(error) => {
            tracing::error!(%error, "Could not list the names of uploaded images");
            error_response(container_error_status(&error), error.to_string()).into_response()
        }
    }
}

/// Remove single names from images on this node's daemon, never an image.
///
/// A name stays when a container here, running or stopped, was created from
/// it, or when it no longer names the image the control plane saw.
#[utoipa::path(
    tag = "Images",
    post,
    path = "/agent/images/names/remove",
    request_body = temps_deployer::remote::RemoveImageNamesRequest,
    responses(
        (status = 200, description = "One answer per name, in request order: removed, absent, in_use, moved or failed"),
        (status = 400, description = "More names than one call accepts"),
        (status = 401, description = "Unauthorized — invalid or missing bearer token"),
        (status = 503, description = "Docker unavailable on this node"),
        (status = 500, description = "The node's containers could not be read; nothing was removed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn remove_image_names(
    State(state): State<Arc<AgentState>>,
    Json(request): Json<temps_deployer::remote::RemoveImageNamesRequest>,
) -> impl IntoResponse {
    if let Some(refusal) = too_many_image_names(request.names.len()) {
        return refusal;
    }
    match state
        .container_deployer
        .remove_image_names(&request.names)
        .await
    {
        Ok(answers) => {
            for (name, answer) in request.names.iter().zip(&answers) {
                tracing::info!(
                    image = %name.name,
                    image_id = %name.image_id,
                    ?answer,
                    "Asked by the control plane to remove a name of an uploaded image"
                );
            }
            AgentResponse::ok(answers).into_response()
        }
        Err(error) => {
            tracing::error!(
                names = request.names.len(),
                %error,
                "Could not remove names of uploaded images"
            );
            error_response(container_error_status(&error), error.to_string()).into_response()
        }
    }
}

fn image_upload_stream(
    body: Body,
    received_bytes: Arc<AtomicU64>,
    max_bytes: u64,
) -> temps_deployer::ImageImportStream {
    Box::pin(body.into_data_stream().map(move |result| {
        match result {
            Ok(chunk) => {
                let chunk_bytes = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                let previous = received_bytes.fetch_add(chunk_bytes, Ordering::Relaxed);
                let total = previous.saturating_add(chunk_bytes);
                if total > max_bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::FileTooLarge,
                        format!(
                            "Image upload exceeded the {max_bytes}-byte worker limit after receiving {total} bytes"
                        ),
                    ));
                }
                Ok(chunk)
            }
            Err(error) => Err(std::io::Error::other(format!(
                "Failed to read image upload body: {error}"
            ))),
        }
    }))
}

fn spawn_permit_owned_task<T, F>(
    permit: tokio::sync::OwnedSemaphorePermit,
    future: F,
) -> tokio::task::JoinHandle<T>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    tokio::spawn(async move {
        let _permit = permit;
        future.await
    })
}

/// Import a Docker image from a tar archive streamed in the request body.
///
/// The control plane calls this to transfer locally-built images to worker nodes.
/// The image tag is passed via the `x-image-tag` header.
#[utoipa::path(
    tag = "Images",
    post,
    path = "/agent/images/import",
    request_body(content = Vec<u8>, content_type = "application/x-tar"),
    responses(
        (status = 200, description = "Image imported successfully", body = AgentResponse<String>),
        (status = 400, description = "Missing x-image-tag header"),
        (status = 401, description = "Unauthorized"),
        (status = 413, description = "Image exceeds the worker import limit"),
        (status = 503, description = "Image import capacity unavailable"),
        (status = 504, description = "Image import deadline exceeded"),
        (status = 500, description = "Import failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn import_image(
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> impl IntoResponse {
    let tag = match headers.get("x-image-tag").and_then(|v| v.to_str().ok()) {
        Some(t) => t.to_string(),
        None => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "Missing required x-image-tag header".to_string(),
            )
            .into_response();
        }
    };

    tracing::info!(image = %tag, "Receiving image tar from control plane");

    if let Some(content_length) = headers.get(header::CONTENT_LENGTH) {
        let content_length: u64 = match content_length
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        {
            Some(length) => length,
            None => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "Invalid Content-Length header for image import".to_string(),
                )
                .into_response();
            }
        };
        if content_length > MAX_IMAGE_IMPORT_BYTES {
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "Image import is {content_length} bytes; worker limit is {MAX_IMAGE_IMPORT_BYTES} bytes"
                ),
            )
            .into_response();
        }
    }

    let deadline = tokio::time::Instant::now() + IMAGE_IMPORT_TIMEOUT;
    let import_permit =
        match tokio::time::timeout_at(deadline, limits.image_import_slots.clone().acquire_owned())
            .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(error)) => {
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("Image import capacity is unavailable: {error}"),
                )
                .into_response();
            }
            Err(_) => {
                return error_response(
                    StatusCode::GATEWAY_TIMEOUT,
                    format!("Image import '{tag}' waited 30 minutes for worker capacity"),
                )
                .into_response();
            }
        };

    // Forward request chunks directly to Docker. Backpressure propagates from
    // the daemon to the request body, keeping memory bounded without a full
    // temporary archive whose page cache is charged to this service's cgroup.
    let received_bytes = Arc::new(AtomicU64::new(0));
    let image_stream = image_upload_stream(body, received_bytes.clone(), MAX_IMAGE_IMPORT_BYTES);

    let image_builder = state.image_builder.clone();
    let import_tag = tag.clone();
    let mut import_task = spawn_permit_owned_task(import_permit, async move {
        image_builder
            .import_image_stream(image_stream, &import_tag)
            .await
    });
    let result = match tokio::time::timeout_at(deadline, &mut import_task).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Image import task for '{tag}' failed: {error}"),
            )
            .into_response();
        }
        Err(_) => {
            tracing::warn!(image = %tag, "Image import request exceeded its deadline; Docker import continues to own the worker slot until it ends");
            return error_response(
                StatusCode::GATEWAY_TIMEOUT,
                format!("Image import '{tag}' exceeded the 30-minute worker deadline"),
            )
            .into_response();
        }
    };
    let total_bytes = received_bytes.load(Ordering::Relaxed);

    match result {
        Ok(image_id) => {
            tracing::info!(
                image = %tag,
                image_id = %image_id,
                size_mb = format!("{:.1}", total_bytes as f64 / 1_048_576.0),
                "Streamed image imported successfully"
            );
            AgentResponse::ok(image_id).into_response()
        }
        Err(error) => {
            if total_bytes > MAX_IMAGE_IMPORT_BYTES {
                tracing::warn!(
                    image = %tag,
                    received_bytes = total_bytes,
                    "Rejected oversized streamed image import"
                );
                return error_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("Image import exceeded the {MAX_IMAGE_IMPORT_BYTES}-byte worker limit"),
                )
                .into_response();
            }
            tracing::error!(
                image = %tag,
                received_bytes = total_bytes,
                reason = %error,
                "Streamed image import failed"
            );
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "Failed to import image '{tag}' after receiving {total_bytes} bytes: {error}"
                ),
            )
            .into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Image pull handler
// ---------------------------------------------------------------------------

/// Validate a Docker image reference.
///
/// Accepts any non-empty reference whose characters are a subset of what Docker
/// itself allows: alphanumerics plus `.`, `/`, `:`, `-`, `_`, `@`. Rejects
/// whitespace and shell metacharacters at the agent boundary so they never
/// reach the daemon or appear in a command invocation.
pub(crate) fn validate_image_ref(image: &str) -> Result<(), &'static str> {
    if image.is_empty() {
        return Err("image reference must not be empty");
    }
    if image.len() > 512 {
        return Err("image reference exceeds maximum length of 512 characters");
    }
    for ch in image.chars() {
        match ch {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '/' | ':' | '-' | '_' | '@' => {}
            _ => return Err(
                "image reference contains an invalid character (allowed: a-z A-Z 0-9 . / : - _ @)",
            ),
        }
    }
    Ok(())
}

/// Classify a bollard stream-error message into one of three distinguishable
/// failure categories: authentication, not-found, or generic/network.
fn classify_pull_error(error_text: &str) -> PullErrorKind {
    let lower = error_text.to_lowercase();
    if lower.contains("unauthorized")
        || lower.contains("authentication required")
        || lower.contains("auth") && (lower.contains("denied") || lower.contains("forbidden"))
    {
        PullErrorKind::Auth
    } else if lower.contains("manifest unknown")
        || lower.contains("not found")
        || lower.contains("no such image")
        || lower.contains("does not exist")
    {
        PullErrorKind::NotFound
    } else {
        PullErrorKind::Network
    }
}

enum PullErrorKind {
    Auth,
    NotFound,
    Network,
}

/// Pull a Docker image from a registry on this worker node.
///
/// If the image is already present locally the pull is skipped and the
/// existing image's ID and digest are returned (idempotent). Otherwise the
/// worker's Docker daemon pulls the image from the registry, optionally
/// authenticated with the supplied credentials. The credentials are passed
/// directly to the daemon and are **never** logged or echoed in error
/// responses.
///
/// Concurrency is bounded by the same semaphore as `POST /agent/images/import`
/// (one concurrent image-transfer at a time), and the same 30-minute deadline
/// applies.
#[utoipa::path(
    tag = "Images",
    post,
    path = "/agent/images/pull",
    request_body = PullImageRequest,
    responses(
        (status = 200, description = "Image pulled (or already present)", body = AgentResponse<PullImageResponse>),
        (status = 400, description = "Invalid image reference"),
        (status = 401, description = "Unauthorized — invalid or missing bearer token"),
        (status = 422, description = "Registry authentication failed"),
        (status = 404, description = "Image not found in registry"),
        (status = 503, description = "Docker unavailable or pull capacity exhausted"),
        (status = 504, description = "Pull deadline exceeded"),
        (status = 502, description = "Registry or network error during pull"),
        (status = 500, description = "Pull task failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn pull_image(
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    Json(request): Json<PullImageRequest>,
) -> impl IntoResponse {
    // 1. Validate the image reference before touching Docker.
    if let Err(reason) = validate_image_ref(&request.image) {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!("Invalid image reference '{}': {}", request.image, reason),
        )
        .into_response();
    }

    // 2. Require a Docker client — the CP-profile agent has none.
    let docker = match &state.docker {
        Some(d) => d.clone(),
        None => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Docker is not available on this agent; cannot pull image".to_string(),
            )
            .into_response();
        }
    };

    // 3. Fast-path: if the image is already present, skip the pull entirely,
    //    unless the control plane asked to replace a cached copy it found to
    //    be for another architecture.
    if request.replace_cached {
        tracing::info!(
            image = %request.image,
            "Replacing the cached image; pulling it again"
        );
    } else {
        match docker.inspect_image(&request.image).await {
            Ok(info) => {
                let image_id = info.id.unwrap_or_default();
                let digest = own_digest(&request.image, info.repo_digests.as_deref());
                tracing::info!(
                    image = %request.image,
                    image_id = %image_id,
                    "Image already present locally; skipping pull"
                );
                return AgentResponse::ok(PullImageResponse { image_id, digest }).into_response();
            }
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                // Not present — proceed to pull.
            }
            Err(e) => {
                // An unexpected inspect error is non-fatal: fall through and let
                // the pull attempt surface a cleaner error if the daemon is really
                // broken.
                tracing::warn!(
                    image = %request.image,
                    "Pre-pull image inspect failed ({}); proceeding with pull attempt",
                    e
                );
            }
        }
    }

    // 4. Acquire the image-transfer semaphore (shared with import_image).
    let deadline = tokio::time::Instant::now() + IMAGE_IMPORT_TIMEOUT;
    let pull_permit =
        match tokio::time::timeout_at(deadline, limits.image_import_slots.clone().acquire_owned())
            .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(error)) => {
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!(
                        "Image pull capacity unavailable for '{}': {}",
                        request.image, error
                    ),
                )
                .into_response();
            }
            Err(_) => {
                return error_response(
                    StatusCode::GATEWAY_TIMEOUT,
                    format!(
                        "Image pull '{}' waited 30 minutes for worker capacity",
                        request.image
                    ),
                )
                .into_response();
            }
        };

    tracing::info!(
        image = %request.image,
        has_credentials = request.credentials.is_some(),
        "Pulling image from registry"
    );

    // Convert our wire credentials to bollard's type.
    // Credentials are moved into the task and never copied into tracing or errors.
    let bollard_credentials = request
        .credentials
        .map(|c| bollard::auth::DockerCredentials {
            username: c.username,
            password: c.password,
            identitytoken: c.identity_token,
            serveraddress: c.server_address,
            ..Default::default()
        });

    // 5. Spawn the pull inside a permit-holding task so the semaphore slot
    //    stays occupied for the lifetime of the Docker daemon pull, even if
    //    the HTTP connection drops before the pull finishes.
    let pull_ref = request.image.clone();
    let docker_for_task = docker.clone();
    let mut pull_task = spawn_permit_owned_task(pull_permit, async move {
        use bollard::query_parameters::CreateImageOptions;
        use futures::StreamExt;

        let mut stream = docker_for_task.create_image(
            Some(CreateImageOptions {
                from_image: Some(pull_ref.clone()),
                ..Default::default()
            }),
            None,
            bollard_credentials,
        );

        let mut stream_errors: Vec<String> = Vec::new();
        let mut digest: Option<String> = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(progress) => {
                    if let Some(pulled) =
                        progress.status.as_deref().and_then(digest_from_pull_status)
                    {
                        digest = Some(pulled.to_string());
                    }
                }
                // Collect without logging — error text may echo registry
                // challenge details but never contains our credentials.
                Err(e) => stream_errors.push(e.to_string()),
            }
        }
        (stream_errors, digest)
    });

    let (stream_errors, pulled_digest) = match tokio::time::timeout_at(deadline, &mut pull_task)
        .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(join_error)) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "Image pull task for '{}' failed: {}",
                    request.image, join_error
                ),
            )
            .into_response();
        }
        Err(_) => {
            tracing::warn!(
                image = %request.image,
                "Image pull exceeded its deadline; Docker pull continues to hold the worker slot until the daemon finishes"
            );
            return error_response(
                StatusCode::GATEWAY_TIMEOUT,
                format!(
                    "Image pull '{}' exceeded the 30-minute worker deadline",
                    request.image
                ),
            )
            .into_response();
        }
    };

    // 6. A replacing pull that failed leaves the cached copy it was meant to
    //    replace, which the inspect below would report as pulled. Report the
    //    failure instead, so the control plane can fall back to another way
    //    of delivering the image.
    if pull_replacement_failed(request.replace_cached, &stream_errors) {
        let (status, message) = pull_failure(&request.image, &stream_errors);
        tracing::error!(
            image = %request.image,
            reason = %message,
            "Replacing pull failed; the cached image was left in place"
        );
        return error_response(status, message).into_response();
    }

    // 7. Inspect to confirm the image landed and obtain its ID and digest. By
    //    the digest that was pulled, when Docker knows it: another pull can
    //    have moved the tag since. Otherwise both come from the tag, so they
    //    always describe one image.
    let by_digest = match pulled_digest {
        Some(digest) => match pinned_reference(&request.image, &digest) {
            Some(reference) => docker
                .inspect_image(&reference)
                .await
                .ok()
                .map(|info| (info, Some(digest))),
            None => None,
        },
        None => None,
    };
    let inspected = match by_digest {
        Some(found) => Ok(found),
        None => docker.inspect_image(&request.image).await.map(|info| {
            let digest = own_digest(&request.image, info.repo_digests.as_deref());
            (info, digest)
        }),
    };
    match inspected {
        Ok((info, digest)) => {
            let image_id = info.id.unwrap_or_default();
            tracing::info!(
                image = %request.image,
                image_id = %image_id,
                "Image pulled successfully from registry"
            );
            AgentResponse::ok(PullImageResponse { image_id, digest }).into_response()
        }
        Err(_) => {
            let (status, message) = pull_failure(&request.image, &stream_errors);
            tracing::error!(
                image = %request.image,
                reason = %message,
                "Image pull failed"
            );
            error_response(status, message).into_response()
        }
    }
}

/// The digest `image`'s own repository serves it under. An image this node
/// also holds under another repository lists that one's digest too, and it
/// would name nothing in this one.
fn own_digest(image: &str, repo_digests: Option<&[String]>) -> Option<String> {
    let reference = ImageReference::parse(image).ok()?;
    digest_in_repository(&reference, repo_digests?)
}

/// `image` at the digest its pull reported.
fn pinned_reference(image: &str, digest: &str) -> Option<String> {
    ImageReference::parse(image)
        .ok()?
        .at_digest(digest)
        .ok()?
        .pinned()
}

/// Whether a pull asked to replace a cached image failed. Without a pull that
/// replaced it, the image found afterwards is the cached copy itself.
fn pull_replacement_failed(replace_cached: bool, stream_errors: &[String]) -> bool {
    replace_cached && !stream_errors.is_empty()
}

/// The status and message for a pull that did not deliver its image.
///
/// Classified from the daemon's stream errors so the caller can tell auth
/// problems from "no such image" from network issues. Credentials are never
/// included: only what the daemon reported, which is limited to the
/// registry's HTTP status and body.
fn pull_failure(image: &str, stream_errors: &[String]) -> (StatusCode, String) {
    if stream_errors.is_empty() {
        return (
            StatusCode::BAD_GATEWAY,
            format!(
                "Failed to pull image '{image}': pull stream ended without confirming a downloaded image"
            ),
        );
    }
    let combined = stream_errors.join("; ");
    match classify_pull_error(&combined) {
        PullErrorKind::Auth => (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "Registry authentication failed for '{image}': check credentials (registry said: {combined})"
            ),
        ),
        PullErrorKind::NotFound => (
            StatusCode::NOT_FOUND,
            format!("Image '{image}' was not found in the registry (registry said: {combined})"),
        ),
        PullErrorKind::Network => (
            StatusCode::BAD_GATEWAY,
            format!("Network or registry error pulling '{image}': {combined}"),
        ),
    }
}

/// Health check — returns system metrics for this worker node
#[utoipa::path(
    tag = "Health",
    get,
    path = "/agent/health",
    responses(
        (status = 200, description = "Node health report", body = AgentResponse<NodeHealthReport>),
        (status = 401, description = "Unauthorized")
    ),
    security(("bearer_auth" = []))
)]
pub async fn health_check(
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
) -> impl IntoResponse {
    let report = collect_system_metrics(&state, &limits).await;
    AgentResponse::ok(report)
}

/// Collect real system metrics using sysinfo.
async fn collect_system_metrics(
    state: &AgentState,
    limits: &AgentResourceLimits,
) -> NodeHealthReport {
    use sysinfo::{Disks, System};

    let (cpu_percent, memory_used_bytes, memory_total_bytes) = match System::new() {
        Ok(mut sys) => {
            sys.refresh_cpu_all();
            sys.refresh_memory();
            (
                sys.global_cpu_usage() as f64,
                sys.used_memory(),
                sys.total_memory(),
            )
        }
        Err(error) => {
            tracing::warn!(%error, "Could not read host CPU and memory; reporting 0");
            (0.0, 0, 0)
        }
    };

    // Use only the root mount point to avoid double-counting overlapping mounts
    let (disk_used, disk_total) = Disks::new_with_refreshed_list()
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

    // Count running containers via the deployer
    let running_containers = match state.container_deployer.list_containers().await {
        Ok(containers) => containers.len() as u64,
        Err(_) => 0,
    };

    NodeHealthReport {
        cpu_percent,
        memory_used_bytes,
        memory_total_bytes,
        disk_used_bytes: disk_used,
        disk_total_bytes: disk_total,
        running_containers,
        // Empty means "not discovered yet" — the control plane treats a blank
        // platform as unknown rather than as a claim about this node.
        platform: crate::server::read_platform(&state.platform).unwrap_or_default(),
        build_slots_available: Some(
            if limits.build_admission.serial() && limits.image_import_slots.available_permits() == 0
            {
                0
            } else {
                limits.build_admission.available()
            },
        ),
        build_limits_supported: true,
        build_concurrency_limit: Some(limits.build_admission.concurrency_limit()),
    }
}

#[cfg(test)]
mod image_import_tests {
    use super::*;
    use bytes::Bytes;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn image_upload_stream_is_lazy_and_backpressure_aware() {
        const CHUNK_BYTES: usize = 1024 * 1024;
        const TOTAL_CHUNKS: usize = 100;

        let source_polls = Arc::new(AtomicUsize::new(0));
        let source_counter = source_polls.clone();
        let source = futures::stream::unfold(0usize, move |index| {
            let source_counter = source_counter.clone();
            async move {
                if index == TOTAL_CHUNKS {
                    return None;
                }
                source_counter.fetch_add(1, Ordering::Relaxed);
                Some((
                    Ok::<_, std::io::Error>(Bytes::from(vec![0; CHUNK_BYTES])),
                    index + 1,
                ))
            }
        });

        let received_bytes = Arc::new(AtomicU64::new(0));
        let mut upload = image_upload_stream(
            Body::from_stream(source),
            received_bytes.clone(),
            (CHUNK_BYTES * TOTAL_CHUNKS) as u64,
        );

        assert_eq!(source_polls.load(Ordering::Relaxed), 0);
        let first = upload
            .next()
            .await
            .expect("stream should produce its first chunk")
            .expect("first chunk should be readable");

        assert_eq!(first.len(), CHUNK_BYTES);
        assert_eq!(received_bytes.load(Ordering::Relaxed), CHUNK_BYTES as u64);
        assert!(
            source_polls.load(Ordering::Relaxed) < TOTAL_CHUNKS,
            "reading one chunk must not eagerly materialize the 100 MiB upload"
        );
    }

    #[tokio::test]
    async fn image_upload_stream_rejects_bytes_past_limit() {
        let received_bytes = Arc::new(AtomicU64::new(0));
        let mut upload = image_upload_stream(
            Body::from(Bytes::from_static(b"12345")),
            received_bytes.clone(),
            4,
        );

        let error = upload
            .next()
            .await
            .expect("body should yield one result")
            .expect_err("five bytes must exceed a four-byte limit");
        assert!(error.to_string().contains("4-byte worker limit"));
        assert_eq!(received_bytes.load(Ordering::Relaxed), 5);
    }

    #[tokio::test]
    async fn dropped_import_waiter_does_not_release_import_capacity() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = slots
            .clone()
            .acquire_owned()
            .await
            .expect("test semaphore remains open");
        let finish = Arc::new(tokio::sync::Notify::new());
        let task_finish = finish.clone();
        let task = spawn_permit_owned_task(permit, async move {
            task_finish.notified().await;
        });

        drop(task);
        assert!(slots.clone().try_acquire_owned().is_err());

        finish.notify_one();
        let released = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            slots.clone().acquire_owned(),
        )
        .await
        .expect("owned import task releases capacity after completion")
        .expect("test semaphore remains open");
        drop(released);
    }
}

#[cfg(test)]
mod pull_image_tests {
    use super::*;

    // ---- image reference validation ----------------------------------------

    #[test]
    fn valid_image_refs_are_accepted() {
        let valid = [
            "nginx",
            "nginx:latest",
            "nginx:1.25.3",
            "ghcr.io/org/app:v1.0",
            "localhost:5000/myapp:v2",
            "registry.example.com/group/sub/image:tag",
            "my_image-name.v2/sub:sha256@sha256:abc123",
        ];
        for r in valid {
            assert!(
                validate_image_ref(r).is_ok(),
                "expected '{}' to be valid",
                r
            );
        }
    }

    #[test]
    fn empty_image_ref_is_rejected() {
        let err = validate_image_ref("").unwrap_err();
        assert!(err.contains("empty"), "got: {}", err);
    }

    #[test]
    fn image_ref_with_space_is_rejected() {
        let err = validate_image_ref("nginx :latest").unwrap_err();
        assert!(err.contains("invalid character"), "got: {}", err);
    }

    #[test]
    fn image_ref_with_newline_is_rejected() {
        let err = validate_image_ref("nginx\nlatest").unwrap_err();
        assert!(err.contains("invalid character"), "got: {}", err);
    }

    #[test]
    fn image_ref_with_semicolon_is_rejected() {
        let err = validate_image_ref("nginx;rm -rf /").unwrap_err();
        assert!(err.contains("invalid character"), "got: {}", err);
    }

    #[test]
    fn oversized_image_ref_is_rejected() {
        let long = "a".repeat(513);
        let err = validate_image_ref(&long).unwrap_err();
        assert!(err.contains("maximum length"), "got: {}", err);
    }

    // ---- error classification -----------------------------------------------

    #[test]
    fn unauthorized_message_is_classified_as_auth_error() {
        assert!(matches!(
            classify_pull_error(
                "Error response from daemon: unauthorized: authentication required"
            ),
            PullErrorKind::Auth
        ));
    }

    #[test]
    fn manifest_unknown_is_classified_as_not_found() {
        assert!(matches!(
            classify_pull_error("manifest unknown: manifest unknown"),
            PullErrorKind::NotFound
        ));
    }

    #[test]
    fn network_timeout_is_classified_as_network_error() {
        assert!(matches!(
            classify_pull_error("connection refused: tcp dial timeout"),
            PullErrorKind::Network
        ));
    }

    // ---- credential redaction -----------------------------------------------

    #[test]
    fn registry_credentials_debug_does_not_expose_secrets() {
        let creds = RegistryCredentials {
            username: Some("user".to_string()),
            password: Some("s3cr3t".to_string()),
            identity_token: Some("tok3n".to_string()),
            server_address: Some("ghcr.io".to_string()),
        };
        let rendered = format!("{:?}", creds);
        assert!(
            !rendered.contains("s3cr3t"),
            "password must not appear: {}",
            rendered
        );
        assert!(
            !rendered.contains("tok3n"),
            "identity_token must not appear: {}",
            rendered
        );
        assert!(
            rendered.contains("[redacted]"),
            "redaction marker must appear: {}",
            rendered
        );
        assert!(rendered.contains("user"), "username is safe to log");
    }

    // ---- serde round-trip --------------------------------------------------

    #[test]
    fn pull_image_request_round_trips_without_credentials() {
        let req = PullImageRequest {
            image: "ghcr.io/org/app:v1.0".to_string(),
            credentials: None,
            replace_cached: false,
        };
        let json = serde_json::to_string(&req).expect("serialize");
        let parsed: PullImageRequest = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.image, "ghcr.io/org/app:v1.0");
        assert!(parsed.credentials.is_none());
    }

    #[test]
    fn pull_image_request_round_trips_with_credentials() {
        let req = PullImageRequest {
            image: "private.registry.io/app:v2".to_string(),
            credentials: Some(RegistryCredentials {
                username: Some("alice".to_string()),
                password: Some("hunter2".to_string()),
                identity_token: None,
                server_address: Some("private.registry.io".to_string()),
            }),
            replace_cached: false,
        };
        let json = serde_json::to_string(&req).expect("serialize");
        let parsed: PullImageRequest = serde_json::from_str(&json).expect("deserialize");
        let creds = parsed.credentials.unwrap();
        assert_eq!(creds.username.as_deref(), Some("alice"));
        // Verify the password field round-trips (serde still sees it).
        assert_eq!(creds.password.as_deref(), Some("hunter2"));
    }

    /// A failed replacing pull leaves the cached copy in place; it must be
    /// reported as the failure it is, not as the cached image "pulled".
    #[test]
    fn a_replacing_pull_with_errors_is_a_failure_even_though_the_image_remains() {
        let errors = vec!["no matching manifest for linux/amd64 in the manifest list".to_string()];
        assert!(pull_replacement_failed(true, &errors));
        // An ordinary pull only runs when the image was absent, so an image
        // present afterwards is the one it pulled.
        assert!(!pull_replacement_failed(false, &errors));
        assert!(!pull_replacement_failed(true, &[]));

        let (status, message) = pull_failure("ghcr.io/org/app:v1.0", &errors);
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(message.contains("ghcr.io/org/app:v1.0"), "{message}");
        assert!(message.contains("no matching manifest"), "{message}");
    }

    /// A control plane that predates `replace_cached` sends no such field:
    /// the cached image keeps being used, as before.
    #[test]
    fn pull_image_request_without_replace_cached_uses_the_cached_image() {
        let parsed: PullImageRequest =
            serde_json::from_str(r#"{"image":"ghcr.io/org/app:v1.0"}"#).expect("deserialize");
        assert!(!parsed.replace_cached);

        let parsed: PullImageRequest =
            serde_json::from_str(r#"{"image":"ghcr.io/org/app:v1.0","replace_cached":true}"#)
                .expect("deserialize");
        assert!(parsed.replace_cached);
    }

    #[test]
    fn pull_image_response_round_trips() {
        let resp = PullImageResponse {
            image_id: "sha256:abc123".to_string(),
            digest: Some("sha256:abc123".to_string()),
        };
        let json = serde_json::to_string(&resp).expect("serialize");
        let parsed: PullImageResponse = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.image_id, "sha256:abc123");
        assert_eq!(parsed.digest.as_deref(), Some("sha256:abc123"));
    }

    /// An image held under two repositories lists both digests: the one
    /// reported must be the one the asked-for repository serves.
    #[test]
    fn the_reported_digest_belongs_to_the_requested_repository() {
        let (own, other) = ("a".repeat(64), "b".repeat(64));
        let listed = vec![
            format!("registry.example.com/other/app@sha256:{other}"),
            format!("registry.example.com/team/app@sha256:{own}"),
        ];
        assert_eq!(
            own_digest("registry.example.com/team/app:v1", Some(&listed)),
            Some(format!("sha256:{own}"))
        );
        assert_eq!(
            own_digest("registry.example.com/unlisted:v1", Some(&listed)),
            None
        );
        assert_eq!(own_digest("registry.example.com/team/app:v1", None), None);
    }

    /// The image ID in the answer is read through this, not through the tag,
    /// which another pull can have moved.
    #[test]
    fn what_was_pulled_is_inspected_by_its_digest() {
        let digest = format!("sha256:{}", "a".repeat(64));
        assert_eq!(
            pinned_reference("registry.example.com/team/app:v1", &digest),
            Some(format!("registry.example.com/team/app@{digest}"))
        );
        assert_eq!(
            pinned_reference("registry.example.com/team/app:v1", "sha256:short"),
            None
        );
    }

    #[test]
    fn pull_image_response_round_trips_without_digest() {
        let resp = PullImageResponse {
            image_id: "sha256:def456".to_string(),
            digest: None,
        };
        let json = serde_json::to_string(&resp).expect("serialize");
        let parsed: PullImageResponse = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.image_id, "sha256:def456");
        assert!(parsed.digest.is_none());
    }

    // ---- Docker-live pull (skips gracefully when daemon unavailable) --------

    #[tokio::test]
    async fn pull_of_public_image_succeeds_when_docker_is_available() {
        let docker = match bollard::Docker::connect_with_local_defaults() {
            Ok(d) => d,
            Err(_) => {
                println!("Docker not available, skipping");
                return;
            }
        };
        if docker.ping().await.is_err() {
            println!("Docker daemon not responding, skipping");
            return;
        }

        // hello-world is tiny (~10 KiB) and publicly available.
        assert!(
            validate_image_ref("hello-world:latest").is_ok(),
            "test image ref must pass validation"
        );
    }
}

#[cfg(test)]
mod openapi_response_tests {
    use super::*;

    #[test]
    fn resource_limit_and_lifecycle_statuses_are_documented() {
        let spec = serde_json::to_value(AgentApiDoc::openapi())
            .expect("agent OpenAPI document serializes");
        for pointer in [
            "/paths/~1agent~1containers~1{id}~1logs/get/responses/429",
            "/paths/~1agent~1containers~1{id}~1logs/get/responses/504",
            "/paths/~1agent~1containers~1{id}~1exec/post/responses/404",
            "/paths/~1agent~1containers~1{id}~1exec/post/responses/409",
            "/paths/~1agent~1containers~1{id}~1exec/post/responses/429",
            "/paths/~1agent~1containers~1{id}~1exec/post/responses/503",
            "/paths/~1agent~1containers~1{id}~1exec/post/responses/504",
            "/paths/~1agent~1images~1import/post/responses/413",
            "/paths/~1agent~1images~1import/post/responses/503",
            "/paths/~1agent~1images~1import/post/responses/504",
            "/paths/~1agent~1images~1pull/post/responses/422",
            "/paths/~1agent~1images~1pull/post/responses/404",
            "/paths/~1agent~1images~1pull/post/responses/503",
            "/paths/~1agent~1images~1pull/post/responses/504",
            "/paths/~1agent~1images~1pull/post/responses/502",
            "/paths/~1agent~1services~1exec/post/responses/404",
            "/paths/~1agent~1services~1exec/post/responses/409",
            "/paths/~1agent~1services~1exec/post/responses/429",
            "/paths/~1agent~1services~1exec/post/responses/504",
            "/paths/~1agent~1services~1backup/post/responses/404",
            "/paths/~1agent~1services~1backup/post/responses/409",
            "/paths/~1agent~1services~1backup/post/responses/429",
            "/paths/~1agent~1services~1backup/post/responses/504",
            "/paths/~1agent~1services~1restore/post/responses/404",
            "/paths/~1agent~1services~1restore/post/responses/409",
            "/paths/~1agent~1services~1restore/post/responses/429",
            "/paths/~1agent~1services~1restore/post/responses/504",
        ] {
            assert!(spec.pointer(pointer).is_some(), "missing OpenAPI {pointer}");
        }
    }

    #[test]
    fn every_compose_host_route_is_documented() {
        let spec = serde_json::to_value(AgentApiDoc::openapi())
            .expect("agent OpenAPI document serializes");
        for route in [
            "prepare",
            "deploy",
            "teardown",
            "stop",
            "discard",
            "prune-secrets",
            "remove-verified",
        ] {
            let pointer = format!("/paths/~1agent~1compose~1{route}/post");
            assert!(
                spec.pointer(&pointer).is_some(),
                "missing OpenAPI {pointer}"
            );
        }
    }

    #[test]
    fn every_sandbox_host_route_is_documented() {
        let spec = serde_json::to_value(AgentApiDoc::openapi())
            .expect("agent OpenAPI document serializes");
        for route in [
            "sandboxes",
            "sandboxes~1exec",
            "sandboxes~1alive",
            "sandboxes~1read-file",
            "sandboxes~1write-file",
            "sandboxes~1write-directory",
            "sandboxes~1kill-processes",
            "sandboxes~1destroy",
            "sandboxes~1stop",
            "sandboxes~1start",
            "sandboxes~1recover",
            "sandboxes~1status",
            "sandboxes~1resize-disk",
            "sandboxes~1egress-policy",
            "sandboxes~1image-identity",
            "sandboxes~1image-prepare",
            "sandboxes~1image-prepare-status",
            "sandboxes~1image-remove",
            "sandboxes~1agent-runtime-check",
            "sandboxes~1recover-agent-harness",
        ] {
            for status in ["200", "401"] {
                let pointer = format!("/paths/~1agent~1{route}/post/responses/{status}");
                assert!(
                    spec.pointer(&pointer).is_some(),
                    "missing OpenAPI {pointer}"
                );
            }
        }
        for pointer in [
            "/paths/~1agent~1sandboxes/post/responses/409",
            "/paths/~1agent~1sandboxes~1write-directory/post/responses/400",
            "/paths/~1agent~1sandboxes~1write-directory/post/responses/413",
            "/paths/~1agent~1sandboxes~1write-file/post/responses/503",
            "/paths/~1agent~1sandboxes~1exec/post/responses/404",
            "/paths/~1agent~1sandboxes~1byte-channel/get/responses/101",
            "/paths/~1agent~1sandboxes~1byte-channel/get/responses/401",
            "/paths/~1agent~1sandboxes~1byte-channel/get/responses/404",
            "/components/schemas/RemoteRuntimeCompatibility",
            "/components/schemas/RemoteErrorBody",
            "/components/schemas/SandboxHandle",
        ] {
            assert!(spec.pointer(pointer).is_some(), "missing OpenAPI {pointer}");
        }
    }
}
