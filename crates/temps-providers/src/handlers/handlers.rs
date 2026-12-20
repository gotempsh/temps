// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::HashMap;
use std::sync::Arc;
use temps_core::telemetry::OperationFailureCode;

use super::types::AppState;
use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, StatusCode},
    response::IntoResponse,
    routing::{delete, get, patch, post, put},
    Json, Router,
};
use temps_auth::RequireAuth;
use temps_auth::{
    deny_deployment_token, permission_guard, project_access_guard, project_permission_guard,
    project_scope_guard,
};
use temps_core::{
    error_builder::{
        bad_request, conflict, forbidden, internal_server_error, not_found, unauthorized,
        ErrorBuilder,
    },
    problemdetails::Problem,
};
use temps_providers_core::service_errors::worker_node_required;
use tracing::{error, info, warn};
use utoipa::OpenApi;

use super::audit::{
    ContinuousArchiveSourceRepointedAudit, ExternalServiceClusterMemberAddedAudit,
    ExternalServiceClusterMemberPromotedAudit, ExternalServiceClusterMemberRemovedAudit,
    ExternalServiceCreatedAudit, ExternalServiceDeletedAudit,
    ExternalServiceEnvironmentVariableRevealedAudit,
    ExternalServiceEnvironmentVariablesRevealedAudit, ExternalServiceLogIngestionUpdatedAudit,
    ExternalServiceParameterRevealedAudit, ExternalServiceProjectLinkedAudit,
    ExternalServiceProjectUnlinkedAudit, ExternalServiceRuntimeCredentialsIssuedAudit,
    ExternalServiceS3MigratedAudit, ExternalServiceStatusChangedAudit, ExternalServiceUpdatedAudit,
    ServiceHealthChecked,
};
use crate::handlers::types::{
    AddClusterMemberRequest, AvailableContainerInfo, ClusterHealthReportResponse,
    ClusterMemberHealthResponse, ContinuousArchiveSourceResponse, CreateExternalServiceRequest,
    EnvironmentVariableInfo, ExternalServiceDetails, ExternalServiceInfo, HealthCheckEntryResponse,
    ImportExternalServiceRequest, LinkServiceRequest, MigrateS3ServiceRequest, ProjectServiceInfo,
    ProviderMetadata, RepointContinuousArchiveSourceRequest, RetryClusterRequest,
    RuntimeCredentialsResponse, SensitiveValueResponse, ServiceDownAlertResponse,
    ServiceHealthResponse, ServiceHealthStatusBatchResponse, ServiceHealthStatusEntryResponse,
    ServiceMemberInfo, ServiceParameter, ServiceTypeInfo, ServiceTypeParametersQuery,
    ServiceTypeRoute, UpdateExternalServiceRequest, UpgradeExternalServiceRequest,
};
use crate::services::{DatabaseProvisioningConfig, EnvironmentVariableOptions, SwitchoverStatus};
use temps_core::AuditContext;
use temps_core::RequestMetadata;

/// Classify an `ExternalServiceError` that a handler would otherwise report as
/// a generic 500.
///
/// `detail` is the caller's own context message, used verbatim for genuinely
/// internal failures. The "no worker node" condition is intercepted first so
/// it can never reach a catch-all again — that bug class is what made
/// `GET /external-services/types/{service_type}/parameters` answer a plain
/// metadata question with "Failed to get parameter schema: This process has no
/// local Docker daemon".
pub(crate) fn external_service_problem(
    error: &crate::services::ExternalServiceError,
    detail: String,
) -> Problem {
    engine_problem(error)
        .or_else(|| worker_node_required(error))
        .or_else(|| missing_resource_problem(error))
        .or_else(|| data_safety_problem(error))
        .or_else(|| service_name_problem(error))
        .or_else(|| cluster_placement_problem(error))
        .unwrap_or_else(|| internal_server_error().detail(detail).build())
}

/// The cluster routes: a request the cluster's state or topology forbids is a
/// 400, and everything else takes the shared classification, including 404 for
/// a missing service, member or node. Decided by variant, because the messages
/// quote container output and a message is free to change.
fn cluster_operation_problem(
    error: &crate::services::ExternalServiceError,
    operation: &str,
) -> Problem {
    if matches!(
        error,
        crate::services::ExternalServiceError::ParameterValidationFailed { .. }
    ) {
        return bad_request().detail(error.to_string()).build();
    }
    external_service_problem(error, format!("Failed to {operation}: {error}"))
}

fn service_health_problem(error: crate::services::ExternalServiceError) -> Problem {
    match error {
        crate::services::ExternalServiceError::ServiceNotFound { .. } => {
            not_found().detail("Service not found").build()
        }
        other => internal_server_error()
            .detail(format!("Health check failed: {}", other))
            .build(),
    }
}

/// An engine error the caller can act on: its own status, with the service ID
/// when the manager had one.
fn engine_problem(error: &crate::services::ExternalServiceError) -> Option<Problem> {
    let crate::services::ExternalServiceError::Engine { service_id, source } = error else {
        return None;
    };
    let problem = Problem::from(source.as_ref());
    Some(match service_id {
        Some(service_id) => problem.with_value("service_id", *service_id),
        None => problem,
    })
}

/// Something the request named doesn't exist: a 404, so a client can tell that
/// from Temps being broken. Matched on the variant because the messages carry the
/// ID, which is why comparing `to_string()` to "Project not found" never matched.
fn missing_resource_problem(error: &crate::services::ExternalServiceError) -> Option<Problem> {
    use crate::services::ExternalServiceError as E;
    matches!(
        error,
        E::ProjectNotFound { .. }
            | E::EnvironmentNotFound { .. }
            | E::ServiceNotFound { .. }
            | E::ServiceNotFoundByName { .. }
            | E::ServiceNotFoundBySlug { .. }
            | E::ClusterMemberNotFound { .. }
            | E::NodeNotFound { .. }
    )
    .then(|| not_found().detail(error.to_string()).build())
}

/// A change refused because it would leave the service without its data
/// (#1415): a 409 with the reason and the safe manual steps in `detail`.
fn data_safety_problem(error: &crate::services::ExternalServiceError) -> Option<Problem> {
    use crate::services::ExternalServiceError as E;
    match error {
        E::DataSafetyRefusal { service_id, .. } => Some(
            conflict()
                .title("Change Would Lose Data")
                .detail(error.to_string())
                .value("error_code", "DATA_SAFETY_REFUSAL")
                .value("service_id", *service_id)
                .build(),
        ),
        // A database that belongs to the other side (a sandbox's to a
        // deployment, or the reverse) was left untouched: a 409 naming the
        // database and what to rename or remove.
        E::SandboxNamespaceConflict { service_id, .. } => Some(
            conflict()
                .title("Database Belongs To Something Else")
                .detail(error.to_string())
                .value("error_code", "SANDBOX_NAMESPACE_CONFLICT")
                .value("service_id", *service_id)
                .build(),
        ),
        // Archiving the service cannot be set up (an HA cluster): a 409
        // saying why, never a 500.
        E::ContinuousArchiveUnsupported { service_id, .. } => Some(
            conflict()
                .title("Continuous Archiving Not Available")
                .detail(error.to_string())
                .value("error_code", "CONTINUOUS_ARCHIVE_UNSUPPORTED")
                .value("service_id", *service_id)
                .build(),
        ),
        // Every other condition keeps its own classification.
        E::ServiceNameConflict { .. }
        | E::ServiceNameRestoreConflict { .. }
        | E::ServiceContainerRestoreConflict { .. }
        | E::AmbiguousServiceName { .. }
        | E::ServiceResourceConflict { .. }
        | E::ServiceContainerConflict { .. }
        | E::ServiceNotFound { .. }
        | E::ServiceNotFoundByName { .. }
        | E::ServiceNotFoundBySlug { .. }
        | E::ClusterMemberNotFound { .. }
        | E::NodeNotFound { .. }
        | E::InitializationFailed { .. }
        | E::UpgradeRejected { .. }
        | E::UpdateRefused { .. }
        | E::EncryptionFailed { .. }
        | E::DecryptionFailed { .. }
        | E::InvalidServiceType { .. }
        | E::ServiceNotLinkedToProject { .. }
        | E::SandboxAccessUnsupported { .. }
        | E::NoSandboxAccessEngine { .. }
        | E::ServiceClaimDenied { .. }
        | E::InvalidDatabaseProvisioning { .. }
        | E::ProjectNotFound { .. }
        | E::EnvironmentNotFound { .. }
        | E::DatabaseError { .. }
        | E::MonitorDropNotRecorded { .. }
        | E::ArchiveSourceDesynced { .. }
        | E::ParameterValidationFailed { .. }
        | E::ClusterDnsUnavailable { .. }
        | E::StartFailed { .. }
        | E::ClusterRestoreFailed { .. }
        | E::UpgradeInProgress { .. }
        | E::StopFailed { .. }
        | E::DeletionFailed { .. }
        | E::ServiceHasLinkedProjects { .. }
        | E::EnvironmentVariableNotFound { .. }
        | E::ParameterNotFound { .. }
        | E::ParameterNotSensitive { .. }
        | E::EncryptedVariableAccessDenied { .. }
        | E::DockerError { .. }
        | E::DuplicateServiceType { .. }
        | E::InternalError { .. }
        | E::AgentUnanswered { .. }
        | E::NodeBusy { .. }
        | E::ServiceNodeLost { .. }
        | E::DockerUnavailable(_)
        | E::LocalWorkloadsDisabled { .. }
        | E::ControlPlaneAddressRequired { .. }
        | E::ControlPlaneMemberUnreachable { .. }
        | E::ClusterPortsUnavailable { .. }
        | E::ClusterMemberLimitExceeded { .. }
        | E::InvalidHealthcheck { .. }
        | E::HealthcheckUnsupported { .. }
        | E::HealthcheckDefaultConflictsWithService { .. }
        | E::ClusterMemberProvisioning { .. }
        | E::ClusterNotSettled { .. }
        | E::ClusterBusy { .. }
        | E::SwitchoverRefused { .. }
        | E::SwitchoverFailed { .. }
        | E::ClusterMemberRemovalIncomplete { .. }
        | E::ClusterMemberRemovalUnconfirmed { .. }
        | E::ClusterClaimTakenOver { .. }
        | E::ClusterClaimUnconfirmed { .. }
        | E::LockTimeout { .. }
        | E::HealthcheckSettingsBusy { .. }
        | E::Engine { .. } => None,
    }
}

fn service_name_problem(error: &crate::services::ExternalServiceError) -> Option<Problem> {
    use crate::services::ExternalServiceError as E;
    match error {
        E::ServiceNameConflict { .. }
        | E::ServiceNameRestoreConflict { .. }
        | E::ServiceContainerRestoreConflict { .. }
        | E::AmbiguousServiceName { .. }
        | E::ServiceResourceConflict { .. }
        | E::ServiceContainerConflict { .. } => Some(
            conflict()
                .title("Service Name Conflict")
                .detail(error.to_string())
                .value("error_code", "SERVICE_NAME_CONFLICT")
                .build(),
        ),
        // Other conditions retain the worker, placement or handler classification.
        E::ServiceNotFound { .. }
        | E::ServiceNotFoundByName { .. }
        | E::ServiceNotFoundBySlug { .. }
        | E::ClusterMemberNotFound { .. }
        | E::NodeNotFound { .. }
        | E::InitializationFailed { .. }
        | E::UpgradeRejected { .. }
        | E::UpdateRefused { .. }
        | E::EncryptionFailed { .. }
        | E::DecryptionFailed { .. }
        | E::InvalidServiceType { .. }
        | E::ServiceNotLinkedToProject { .. }
        | E::ServiceClaimDenied { .. }
        | E::InvalidDatabaseProvisioning { .. }
        | E::ProjectNotFound { .. }
        | E::EnvironmentNotFound { .. }
        | E::DatabaseError { .. }
        | E::MonitorDropNotRecorded { .. }
        | E::ArchiveSourceDesynced { .. }
        | E::ParameterValidationFailed { .. }
        | E::DataSafetyRefusal { .. }
        | E::ClusterDnsUnavailable { .. }
        | E::StartFailed { .. }
        | E::ClusterRestoreFailed { .. }
        | E::UpgradeInProgress { .. }
        | E::StopFailed { .. }
        | E::DeletionFailed { .. }
        | E::ServiceHasLinkedProjects { .. }
        | E::EnvironmentVariableNotFound { .. }
        | E::ParameterNotFound { .. }
        | E::ParameterNotSensitive { .. }
        | E::EncryptedVariableAccessDenied { .. }
        | E::DockerError { .. }
        | E::DuplicateServiceType { .. }
        | E::InternalError { .. }
        | E::AgentUnanswered { .. }
        | E::NodeBusy { .. }
        | E::ServiceNodeLost { .. }
        | E::DockerUnavailable(_)
        | E::LocalWorkloadsDisabled { .. }
        | E::ControlPlaneAddressRequired { .. }
        | E::ControlPlaneMemberUnreachable { .. }
        | E::ClusterPortsUnavailable { .. }
        | E::ClusterMemberLimitExceeded { .. }
        | E::InvalidHealthcheck { .. }
        | E::HealthcheckUnsupported { .. }
        | E::ContinuousArchiveUnsupported { .. }
        | E::HealthcheckDefaultConflictsWithService { .. }
        | E::ClusterMemberProvisioning { .. }
        | E::ClusterNotSettled { .. }
        | E::ClusterBusy { .. }
        | E::SwitchoverRefused { .. }
        | E::SwitchoverFailed { .. }
        | E::ClusterMemberRemovalIncomplete { .. }
        | E::ClusterMemberRemovalUnconfirmed { .. }
        | E::ClusterClaimTakenOver { .. }
        | E::ClusterClaimUnconfirmed { .. }
        | E::LockTimeout { .. }
        | E::HealthcheckSettingsBusy { .. }
        | E::Engine { .. }
        | E::NoSandboxAccessEngine { .. }
        | E::SandboxAccessUnsupported { .. }
        | E::SandboxNamespaceConflict { .. } => None,
    }
}

/// A cluster placement the current configuration cannot serve: members on
/// worker nodes could not reach members on the control plane, or the
/// cluster's members cannot be given host ports — a 409 with the remedy in
/// `detail`. A member list larger than a cluster can hold is a 400. Never a
/// 500: nothing failed, the operator has a configuration step to take first.
fn cluster_placement_problem(error: &crate::services::ExternalServiceError) -> Option<Problem> {
    use crate::services::ExternalServiceError as E;
    // Every variant is listed, no catch-all: a new variant must be classified
    // here before it compiles, instead of silently falling through to a
    // handler's generic 500.
    let title = match error {
        E::ControlPlaneAddressRequired { .. } | E::ControlPlaneMemberUnreachable { .. } => {
            "Cluster Placement Not Reachable"
        }
        E::ClusterPortsUnavailable { .. } => "Cluster Ports Unavailable",
        E::ClusterMemberProvisioning { .. } => "Cluster Member Still Provisioning",
        E::ClusterNotSettled { .. } => "Cluster Not Ready",
        E::ClusterBusy { .. } => "Cluster Busy",
        // The monitor's state would not keep every acknowledged write:
        // nothing changed, retry once the cluster is protected.
        E::SwitchoverRefused { .. } => "Switchover Refused",
        // Stopped part way; `detail` says whether the primary is still
        // read-only and what to do.
        E::SwitchoverFailed { .. } => "Switchover Not Completed",
        // The monitor still lists the member: retrying finishes it.
        E::ClusterMemberRemovalIncomplete { .. } => "Cluster Member Removal Incomplete",
        E::ClusterMemberRemovalUnconfirmed { .. } => "Cluster Member Removal Unconfirmed",
        E::ClusterClaimTakenOver { .. } => "Cluster Taken Over",
        E::ClusterClaimUnconfirmed { .. } => "Cluster Claim Unconfirmed",
        E::LockTimeout { .. } => "Service Busy",
        E::HealthcheckSettingsBusy { .. } => "Healthcheck Settings Busy",
        // The service's container cannot resolve the overlay address its
        // backup would use: the operator recreates it, nothing failed.
        E::ClusterDnsUnavailable { .. } => "Service Container Lacks Cluster DNS",
        // A worker node at its limit of backups and restores: retry once
        // one finishes.
        E::NodeBusy { .. } => "Node Busy",
        // The node a service runs on is offline: nothing is sent to it.
        E::ServiceNodeLost { .. } => "Service Node Offline",
        // The request itself is invalid, not in conflict with any state.
        E::ClusterMemberLimitExceeded { .. } => {
            return Some(
                bad_request()
                    .title("Too Many Cluster Members")
                    .detail(error.to_string())
                    .build(),
            )
        }
        // Not placement conditions: each handler classifies these itself
        // (and `worker_node_required` owns the two "no daemon" variants).
        E::ServiceNameConflict { .. }
        | E::ServiceNameRestoreConflict { .. }
        | E::ServiceContainerRestoreConflict { .. }
        | E::AmbiguousServiceName { .. }
        | E::ServiceResourceConflict { .. }
        | E::ServiceContainerConflict { .. }
        | E::ServiceNotFound { .. }
        | E::ServiceNotFoundByName { .. }
        | E::ServiceNotFoundBySlug { .. }
        | E::ClusterMemberNotFound { .. }
        | E::NodeNotFound { .. }
        | E::InitializationFailed { .. }
        | E::UpgradeRejected { .. }
        | E::UpdateRefused { .. }
        | E::EncryptionFailed { .. }
        | E::DecryptionFailed { .. }
        | E::InvalidServiceType { .. }
        | E::ServiceNotLinkedToProject { .. }
        | E::SandboxAccessUnsupported { .. }
        | E::SandboxNamespaceConflict { .. }
        | E::NoSandboxAccessEngine { .. }
        | E::ServiceClaimDenied { .. }
        | E::InvalidDatabaseProvisioning { .. }
        | E::ProjectNotFound { .. }
        | E::EnvironmentNotFound { .. }
        | E::DatabaseError { .. }
        | E::MonitorDropNotRecorded { .. }
        | E::ArchiveSourceDesynced { .. }
        | E::ParameterValidationFailed { .. }
        | E::DataSafetyRefusal { .. }
        | E::StartFailed { .. }
        | E::ClusterRestoreFailed { .. }
        | E::UpgradeInProgress { .. }
        | E::StopFailed { .. }
        | E::DeletionFailed { .. }
        | E::ServiceHasLinkedProjects { .. }
        | E::EnvironmentVariableNotFound { .. }
        | E::ParameterNotFound { .. }
        | E::ParameterNotSensitive { .. }
        | E::EncryptedVariableAccessDenied { .. }
        | E::DockerError { .. }
        | E::DuplicateServiceType { .. }
        | E::InternalError { .. }
        | E::AgentUnanswered { .. }
        | E::DockerUnavailable(_)
        | E::LocalWorkloadsDisabled { .. }
        | E::InvalidHealthcheck { .. }
        | E::HealthcheckUnsupported { .. }
        | E::ContinuousArchiveUnsupported { .. }
        | E::HealthcheckDefaultConflictsWithService { .. }
        | E::Engine { .. } => return None,
    };
    Some(conflict().title(title).detail(error.to_string()).build())
}

/// Get available service types
#[utoipa::path(
    get,
    path = "/external-services/types",
    tag = "External Services",
    responses(
        (status = 200, description = "List of available service types", body = Vec<ServiceTypeRoute>),
        (status = 500, description = "Internal server error")
    )
)]
async fn get_service_types(RequireAuth(auth): RequireAuth) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);

    let service_types: Vec<ServiceTypeRoute> = ServiceTypeRoute::get_all();
    Ok((StatusCode::OK, Json(service_types)))
}

/// Get provider metadata (display names, icons, descriptions)
#[utoipa::path(
    get,
    path = "/external-services/providers/metadata",
    tag = "External Services",
    responses(
        (status = 200, description = "List of provider metadata", body = Vec<ProviderMetadata>),
        (status = 500, description = "Internal server error")
    )
)]
async fn get_providers_metadata(
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);

    let metadata = ProviderMetadata::get_creatable();
    Ok((StatusCode::OK, Json(metadata)))
}

/// Get metadata for a specific provider
#[utoipa::path(
    get,
    path = "/external-services/providers/metadata/{service_type}",
    tag = "External Services",
    responses(
        (status = 200, description = "Provider metadata", body = ProviderMetadata),
        (status = 404, description = "Provider not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("service_type" = String, Path, description = "Service type (mariadb, mongodb, postgres, redis, s3, kv, blob, rustfs, or legacy minio)")
    )
)]
async fn get_provider_metadata(
    RequireAuth(auth): RequireAuth,
    Path(service_type): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);

    match ServiceTypeRoute::from_str(&service_type) {
        Ok(service_type) => match ProviderMetadata::get_by_type(&service_type) {
            Some(metadata) => Ok((StatusCode::OK, Json(metadata))),
            None => Err(not_found().detail("Provider metadata not found").build()),
        },
        Err(_) => Err(not_found().detail("Invalid service type").build()),
    }
}

/// List available Docker containers that can be imported as services
#[utoipa::path(
    get,
    path = "/external-services/available-containers",
    tag = "External Services",
    responses(
        (status = 200, description = "List of available containers", body = Vec<AvailableContainerInfo>),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn list_available_containers(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);

    let containers = state
        .external_service_manager
        .list_available_containers()
        .await
        .map_err(|e| {
            error!("Failed to list available containers: {}", e);
            internal_server_error()
                .detail("Failed to list available containers")
                .build()
        })?;

    let response: Vec<AvailableContainerInfo> = containers
        .into_iter()
        .map(|c| AvailableContainerInfo {
            container_id: c.container_id,
            container_name: c.container_name,
            image: c.image,
            version: c.version,
            service_type: ServiceTypeRoute::from(c.service_type),
            is_running: c.is_running,
            exposed_ports: c.exposed_ports,
        })
        .collect();

    Ok((StatusCode::OK, Json(response)))
}

/// Import an existing Docker container as a managed external service
#[utoipa::path(
    post,
    path = "/external-services/import",
    tag = "External Services",
    request_body = ImportExternalServiceRequest,
    responses(
        (status = 201, description = "Service imported successfully", body = ExternalServiceInfo),
        (status = 409, description = "Service name, container, or volumes are already owned by another service or an active restore"),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn import_external_service(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<ImportExternalServiceRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesCreate);

    // Convert handler-layer request to service-layer request
    let service_type =
        crate::ServiceType::from_str(&request.service_type.to_string()).map_err(|e| {
            error!("Invalid service type: {}", e);
            bad_request()
                .detail(format!("Invalid service type: {}", e))
                .build()
        })?;

    let service_request = crate::services::ImportExternalServiceRequest {
        name: request.name.clone(),
        service_type,
        version: request.version,
        parameters: request.parameters.clone(),
        container_id: request.container_id.clone(),
    };

    let service = state
        .external_service_manager
        .import_service_for_user(service_request, auth.user_id())
        .await
        .map_err(|e| {
            error!("Failed to import service: {}", e);
            if let Some(problem) = engine_problem(&e).or_else(|| service_name_problem(&e)) {
                return problem;
            }
            bad_request()
                .detail(format!("Failed to import service: {}", e))
                .build()
        })?;

    // Log audit event
    let audit = ExternalServiceCreatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_id: service.id,
        name: service.name.clone(),
        service_type: service.service_type.to_string(),
        version: service.version.clone(),
    };

    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok((StatusCode::CREATED, Json(service)))
}

pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/external-services", get(list_services))
        .route("/external-services", post(create_service))
        .route(
            "/external-services/available-containers",
            get(list_available_containers),
        )
        .route("/external-services/import", post(import_external_service))
        .route("/external-services/types", get(get_service_types))
        .route(
            "/external-services/providers/metadata",
            get(get_providers_metadata),
        )
        .route(
            "/external-services/providers/metadata/{service_type}",
            get(get_provider_metadata),
        )
        .route(
            "/external-services/types/{service_type}/parameters",
            get(get_service_type_parameters),
        )
        .route("/external-services/{id}", get(get_service))
        .route("/external-services/{id}", put(update_service))
        .route("/external-services/{id}", delete(delete_service))
        .route("/external-services/{id}/health", get(check_health))
        .route(
            "/external-services/{id}/cluster-health",
            get(get_cluster_health),
        )
        .route(
            "/external-services/{id}/health-status",
            get(get_service_health_status),
        )
        .route(
            "/external-services/{id}/health-check",
            post(trigger_service_health_check),
        )
        .route(
            "/external-services/{id}/wal-health",
            get(get_postgres_wal_health),
        )
        .route(
            "/external-services/{id}/continuous-archive-source",
            post(repoint_continuous_archive_source),
        )
        .route(
            "/external-services/health-status-batch",
            get(list_service_health_statuses),
        )
        .route("/external-services/{id}/start", post(start_service))
        .route("/external-services/{id}/stop", post(stop_service))
        .route("/external-services/{id}/retry", post(retry_cluster))
        .route("/external-services/{id}/members", post(add_cluster_member))
        .route(
            "/external-services/{id}/members/{member_id}",
            get(get_cluster_member).delete(remove_cluster_member),
        )
        .route(
            "/external-services/{id}/members/{member_id}/promote",
            post(promote_cluster_member),
        )
        .route("/external-services/{id}/upgrade", post(upgrade_service))
        .route("/external-services/{id}/migrate-s3", post(migrate_s3_service))
        .route(
            "/external-services/{id}/projects",
            post(link_service_to_project),
        )
        .route(
            "/external-services/{id}/projects/{project_id}",
            delete(unlink_service_from_project),
        )
        .route(
            "/external-services/{id}/projects",
            get(list_service_projects),
        )
        .route(
            "/external-services/projects/{project_id}",
            get(list_project_services),
        )
        .route(
            "/external-services/{id}/projects/{project_id}/environment/{var_name}",
            get(get_service_environment_variable),
        )
        .route(
            "/external-services/{id}/parameters/{param_name}",
            get(reveal_service_parameter),
        )
        .route(
            "/external-services/{id}/projects/{project_id}/environment",
            get(get_service_environment_variables),
        )
        .route(
            "/external-services/{id}/projects/{project_id}/environments/{environment_id}/runtime-credentials",
            post(issue_runtime_credentials),
        )
        .route(
            "/external-services/projects/{project_id}/environment",
            get(get_project_service_environment_variables),
        )
        .route(
            "/external-services/{id}/preview-environment-names",
            get(get_service_preview_environment_variable_names),
        )
        .route(
            "/external-services/{id}/preview-environment-masked",
            get(get_service_preview_environment_variables_masked),
        )
        .route(
            "/external-services/{id}/environment",
            get(reveal_service_environment_variables),
        )
        .route(
            "/external-services/by-slug/{slug}",
            get(get_service_by_slug),
        )
        .route("/external-services/{id}/runtime", get(get_service_runtime))
        .route("/external-services/{id}/stats", get(get_service_stats))
        .route(
            "/external-services/{id}/resources",
            patch(update_service_resources),
        )
        .route(
            "/external-services/{id}/log-ingestion",
            get(get_service_log_ingestion).put(update_service_log_ingestion),
        )
        .merge(temps_auth::never_for_plugins(
            super::query_handlers::configure_query_routes(),
            "The contents of a database or bucket",
        ))
        .merge(super::metrics_handlers::configure_metrics_routes())
}

/// Get parameter schema for a specific service type
#[utoipa::path(
    get,
    path = "/external-services/types/{service_type}/parameters",
    tag = "External Services",
    responses(
        (status = 200, description = "Service type parameter schema"),
        (status = 404, description = "Service type not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("service_type" = String, Path, description = "Service type"),
        ServiceTypeParametersQuery
    )
)]
async fn get_service_type_parameters(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(service_type): Path<String>,
    Query(query): Query<ServiceTypeParametersQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);

    match ServiceTypeRoute::from_str(&service_type) {
        Ok(service_type) => match app_state
            .external_service_manager
            .get_service_type_schema_for_backend(service_type.into(), query.backend.as_deref())
            .await
        {
            Ok(schema) => Ok((StatusCode::OK, Json(schema))),
            Err(e) => Err(external_service_problem(
                &e,
                format!("Failed to get parameter schema: {}", e),
            )),
        },
        Err(_) => Err(not_found().detail("Service type not found").build()),
    }
}

/// Get all external services
#[utoipa::path(
    get,
    path = "/external-services",
    tag = "External Services",
    params(
        temps_core::PaginationParams,
    ),
    responses(
        (status = 200, description = "List of external services", body = Vec<ExternalServiceInfo>),
        (status = 500, description = "Internal server error")
    )
)]
async fn list_services(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Query(pagination): Query<temps_core::PaginationParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    // This returns every service in the fleet (unscoped). A project-bound
    // deployment token must not enumerate other tenants' services — it can use
    // GET /external-services/projects/{its_own_project_id} instead.
    deny_deployment_token!(auth);

    let (page, page_size) = pagination.normalize();

    let scope =
        resolve_external_service_list_scope(&auth, app_state.project_access_checker.as_deref())
            .await?;

    let services = match scope {
        ExternalServiceListScope::FleetWide => {
            app_state
                .external_service_manager
                .list_services_paginated(page, page_size)
                .await
        }
        ExternalServiceListScope::ProjectLinked {
            hidden_project_ids,
            creator_user_id,
        } => {
            app_state
                .external_service_manager
                .list_project_accessible_services_paginated(
                    page,
                    page_size,
                    &hidden_project_ids,
                    creator_user_id,
                )
                .await
        }
    };

    match services {
        Ok(services) => Ok((StatusCode::OK, Json(services))),
        Err(e) => {
            error!(error = %e, "Failed to list external services");
            Err(internal_server_error()
                .detail("Failed to list external services")
                .build())
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ExternalServiceListScope {
    FleetWide,
    ProjectLinked {
        hidden_project_ids: Vec<i32>,
        creator_user_id: i32,
    },
}

async fn resolve_external_service_list_scope(
    auth: &temps_auth::AuthContext,
    checker: Option<&dyn temps_core::ProjectAccessChecker>,
) -> Result<ExternalServiceListScope, Problem> {
    if auth.bypasses_project_membership() {
        return Ok(ExternalServiceListScope::FleetWide);
    }

    let Some(user_id) = auth.user_id_opt() else {
        return Err(forbidden()
            .title("Project Access Denied")
            .detail("Could not resolve caller identity")
            .build());
    };
    let Some(checker) = checker else {
        return Ok(ExternalServiceListScope::ProjectLinked {
            hidden_project_ids: Vec::new(),
            creator_user_id: user_id,
        });
    };

    checker
        .hidden_project_ids(user_id)
        .await
        .map(|hidden| ExternalServiceListScope::ProjectLinked {
            hidden_project_ids: hidden.unwrap_or_default(),
            creator_user_id: user_id,
        })
        .map_err(|error| {
            error!(user_id, error = %error, "Failed to resolve external-service list access");
            internal_server_error()
                .title("Project Access Check Failed")
                .detail("Could not verify project access; please try again")
                .build()
        })
}

/// Get external service details
#[utoipa::path(
    get,
    path = "/external-services/{id}",
    tag = "External Services",
    responses(
        (status = 200, description = "External service details", body = ExternalServiceDetails),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn get_service(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    match app_state
        .external_service_manager
        .get_service_details(id)
        .await
    {
        Ok(service) => Ok((StatusCode::OK, Json(service))),
        Err(e) => match e.to_string().as_str() {
            "Service not found" => Err(not_found().detail("Service not found").build()),
            _ => Err(external_service_problem(
                &e,
                format!("Failed to get service: {}", e),
            )),
        },
    }
}

/// Refuse a credential the AI assistant put in a service's `parameters`.
///
/// `parameters` is a free-form map, so the secret-slot layer cannot tell a
/// password in it from any other value, and one the assistant passes is one
/// the model typed. Temps generates every credential a managed service needs
/// when it is left out, so the assistant leaves them out. The error names the
/// parameters, never their values.
fn refuse_assistant_supplied_secrets(
    parameters: &HashMap<String, serde_json::Value>,
) -> Result<(), Problem> {
    let supplied =
        crate::services::ExternalServiceManager::supplied_sensitive_parameters(parameters);
    if supplied.is_empty() {
        return Ok(());
    }
    Err(temps_core::error_builder::bad_request()
        .title("Credentials Are Generated")
        .detail(format!(
            "Leave out {}: Temps generates a service's credentials, and a value the assistant \
             passes would go through the chat. The user can change them in the console \
             afterwards.",
            supplied.join(", ")
        ))
        .value("parameters", supplied)
        .build())
}

/// Create new external service
#[utoipa::path(
    post,
    path = "/external-services",
    tag = "External Services",
    description = "Create a managed external service. The `parameters` object is service-type-specific. Read `get_service_type_parameters` for the chosen `service_type` immediately before creating the service and provide every field that schema marks as required. Set `project_id` to create and link the service in one approval-gated operation.",
    request_body = CreateExternalServiceRequest,
    responses(
        (status = 201, description = "Service created successfully", body = ExternalServiceInfo),
        (status = 400, description = "Invalid request"),
        (status = 409, description = "Service name, container, or volumes are already owned by another service or an active restore"),
        (status = 500, description = "Internal server error")
    )
)]
async fn create_service(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    Json(request): Json<CreateExternalServiceRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesCreate);
    if ai_call.is_some() {
        refuse_assistant_supplied_secrets(&request.parameters)?;
    }

    if let Some(project_id) = request.project_id {
        project_permission_guard!(
            auth,
            ExternalServicesWrite,
            project_id,
            app_state.project_access_checker
        );
        project_scope_guard!(auth, project_id);
        let service_type: crate::externalsvc::ServiceType = request.service_type.clone().into();
        let engine = service_type.to_string();
        if let Err(error) = app_state
            .external_service_manager
            .validate_service_link_target(project_id, &engine)
            .await
        {
            report_service_create_failed(&app_state, &engine, service_create_failure_code(&error));
            return Err(service_link_problem(error));
        }
    }

    let target_project_id = request.project_id;
    let engine = crate::externalsvc::ServiceType::from(request.service_type.clone()).to_string();

    let service_name = request.name.clone();
    let service_config = crate::services::CreateExternalServiceRequest {
        name: request.name.clone(),
        service_type: request.service_type.into(),
        version: request.version.clone(),
        parameters: request.parameters,
        node_id: request.node_id,
        topology: request.topology,
        members: request
            .members
            .into_iter()
            .map(|m| crate::services::ClusterMemberRequest {
                role: m.role,
                node_id: m.node_id,
            })
            .collect(),
    };

    // The creation and everything that follows it (the project link, the
    // audit entry, monitoring) run in a task of their own: a client that goes
    // away -- a closed page, a dropped connection, a client timeout -- cancels
    // only this wait, never a service half created or created but unlinked
    // and unaudited (#2503).
    let creation = tokio::spawn(create_service_and_follow_up(
        app_state.clone(),
        auth.user_id(),
        metadata,
        engine,
        target_project_id,
        service_config,
    ));
    match creation.await {
        Ok(result) => result,
        Err(join_error) => Err(internal_server_error()
            .detail(format!(
                "Creating service '{}' stopped before it finished: {join_error}",
                service_name
            ))
            .build()),
    }
}

/// Create a service and do what its creation request asked for afterwards:
/// link it to `target_project_id`, audit it, set up its monitoring. Runs in a
/// task of its own (see [`create_service`]), so it finishes even when the
/// request that started it goes away.
async fn create_service_and_follow_up(
    app_state: Arc<AppState>,
    user_id: i32,
    metadata: RequestMetadata,
    engine: String,
    target_project_id: Option<i32>,
    service_config: crate::services::CreateExternalServiceRequest,
) -> Result<(StatusCode, Json<crate::services::ExternalServiceInfo>), Problem> {
    match app_state
        .external_service_manager
        .create_service_for_user(service_config, user_id)
        .await
    {
        Ok(service) => {
            if let Some(project_id) = target_project_id {
                if let Err(link_error) = app_state
                    .external_service_manager
                    .link_service_to_project(service.id, project_id)
                    .await
                {
                    report_service_create_failed(
                        &app_state,
                        &engine,
                        OperationFailureCode::classify(&link_error.to_string()),
                    );
                    return Err(rollback_unlinked_service(
                        &app_state,
                        &service,
                        AuditContext {
                            user_id,
                            ip_address: Some(metadata.ip_address.clone()),
                            user_agent: metadata.user_agent.clone(),
                        },
                        format!("could not link it to project {project_id}: {link_error}"),
                    )
                    .await);
                }

                if let Err(network_error) = reconcile_application_network(
                    app_state.application_network_reconciler.as_ref(),
                    project_id,
                )
                .await
                {
                    report_service_create_failed(
                        &app_state,
                        &engine,
                        OperationFailureCode::NetworkConnection,
                    );
                    let unlink_error = app_state
                        .external_service_manager
                        .unlink_service_from_project(service.id, project_id)
                        .await
                        .err();
                    if let Some(unlink_error) = unlink_error {
                        return Err(internal_server_error()
                            .detail(format!(
                                "Service {} was created and linked to project {}, but workspace network reconciliation failed ({network_error}) and the link could not be rolled back: {unlink_error}",
                                service.id, project_id
                            ))
                            .build());
                    }
                    return Err(rollback_unlinked_service(
                        &app_state,
                        &service,
                        AuditContext {
                            user_id,
                            ip_address: Some(metadata.ip_address.clone()),
                            user_agent: metadata.user_agent.clone(),
                        },
                        format!(
                            "workspace network reconciliation for project {project_id} failed: {network_error}"
                        ),
                    )
                    .await);
                }
            }

            // Create audit log with metadata
            let audit = ExternalServiceCreatedAudit {
                context: AuditContext {
                    user_id,
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                service_id: service.id,
                name: service.name.clone(),
                service_type: service.service_type.to_string(),
                version: service.version.clone(),
            };

            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            // Monitoring is on by default for new services (metrics_enabled is set
            // to true at creation). Wire up the supporting state here, in the handler
            // layer where api_key_service / config_service live. All side effects are
            // non-fatal — a monitoring-setup failure must not fail service creation.
            //
            // - Seed default alert rules for the engine (idempotent, all engines).
            // - For OTLP-push engines (rustfs/s3) provision the ingest key + URL and
            //   apply it. The container was just created, so this restart lands on a
            //   service that is effectively still first-booting.
            let engine = service.service_type.to_string();
            if let Err(e) =
                temps_alarms::seed_default_rules(app_state.db.as_ref(), service.id, &engine).await
            {
                error!(
                    service_id = service.id,
                    engine = %engine,
                    error = %e,
                    "Failed to seed default alert rules at creation; continuing"
                );
            }

            if matches!(engine.as_str(), "rustfs" | "s3") {
                if let Ok(model) = app_state
                    .external_service_manager
                    .get_service(service.id)
                    .await
                {
                    crate::handlers::metrics_handlers::provision_otlp_ingest_key(
                        &app_state, &model, user_id,
                    )
                    .await;
                }
            }

            app_state.telemetry.report(
                temps_core::telemetry::TelemetryEvent::new(
                    temps_core::telemetry::TelemetryEventKind::ServiceCreated,
                )
                .with("engine", service.service_type.to_string()),
            );
            if service.topology == "cluster" {
                app_state.telemetry.report(
                    temps_core::telemetry::TelemetryEvent::new(
                        temps_core::telemetry::TelemetryEventKind::ServiceClusterCreated,
                    )
                    .with("engine", service.service_type.to_string()),
                );
            }

            Ok((StatusCode::CREATED, Json(service)))
        }
        Err(e) => {
            let error_msg = e.to_string();
            info!("Failed to create service: {}", error_msg);
            report_service_create_failed(&app_state, &engine, service_create_failure_code(&e));
            // "No worker node can run this" first, via the one shared mapping,
            // so creating a service reports the condition with the same status,
            // error code and remedy as every other endpoint.
            if let Some(problem) = worker_node_required(&e) {
                return Err(problem);
            }
            // A rejected name, port or password is the caller's to fix: a
            // 400 naming the field and the rule, before any container or
            // volume was created (#2455). Matched on the variant, not on the
            // message, so a reworded error cannot turn it into a 500.
            if matches!(
                e,
                crate::services::ExternalServiceError::ParameterValidationFailed { .. }
            ) {
                return Err(bad_request().detail(&error_msg).build());
            }
            Err(external_service_problem(
                &e,
                format!("Failed to create service: {}", e),
            ))
        }
    }
}

/// Fixed telemetry label for a failed service creation. Typed variants map
/// directly; everything else is classified from the message locally, and the
/// message itself is never sent.
fn service_create_failure_code(
    error: &crate::services::ExternalServiceError,
) -> OperationFailureCode {
    use crate::services::ExternalServiceError as E;
    match error {
        E::DockerUnavailable(_) | E::LocalWorkloadsDisabled { .. } => {
            OperationFailureCode::NoEligibleNode
        }
        E::ParameterValidationFailed { .. }
        | E::InvalidServiceType { .. }
        | E::InvalidDatabaseProvisioning { .. }
        | E::ControlPlaneAddressRequired { .. }
        | E::ControlPlaneMemberUnreachable { .. }
        | E::ClusterPortsUnavailable { .. }
        | E::ClusterMemberLimitExceeded { .. } => OperationFailureCode::InvalidConfiguration,
        E::DuplicateServiceType { .. } => OperationFailureCode::Conflict,
        E::ProjectNotFound { .. } | E::EnvironmentNotFound { .. } => OperationFailureCode::NotFound,
        E::DatabaseError { .. } | E::MonitorDropNotRecorded { .. } => {
            OperationFailureCode::Database
        }
        other => OperationFailureCode::classify(&other.to_string()),
    }
}

fn report_service_create_failed(app_state: &AppState, engine: &str, code: OperationFailureCode) {
    app_state.telemetry.report(
        temps_core::telemetry::TelemetryEvent::new(
            temps_core::telemetry::TelemetryEventKind::ServiceCreateFailed,
        )
        .with("engine", engine.to_string())
        .with_failure(code),
    );
}

fn service_link_problem(error: crate::services::ExternalServiceError) -> Problem {
    match error {
        crate::services::ExternalServiceError::ProjectNotFound { .. }
        | crate::services::ExternalServiceError::ServiceNotFound { .. } => {
            not_found().detail(error.to_string()).build()
        }
        crate::services::ExternalServiceError::DuplicateServiceType { .. } => {
            conflict().detail(error.to_string()).build()
        }
        _ => external_service_problem(&error, format!("Failed to link service: {error}")),
    }
}

/// The audit entry for a deleted service, naming what its deletion left
/// behind on offline nodes. `rollback_reason` is set when a failed create
/// deleted it.
fn service_deleted_audit(
    context: AuditContext,
    service_id: i32,
    name: String,
    service_type: String,
    deletion: &crate::services::ServiceDeletion,
    rollback_reason: Option<String>,
) -> ExternalServiceDeletedAudit {
    ExternalServiceDeletedAudit {
        context,
        service_id,
        name,
        service_type,
        orphaned_containers: deletion
            .orphaned_containers
            .iter()
            .map(ToString::to_string)
            .collect(),
        unrevoked_credential_project_ids: deletion.unrevoked_credential_project_ids.clone(),
        rollback_reason,
    }
}

/// Delete a service whose create failed after it was stored. The response
/// stays the create's error; when the deletion left containers or
/// credentials behind on an offline node, it is audit-logged so they are
/// not only in the server log.
async fn rollback_unlinked_service(
    app_state: &AppState,
    service: &crate::services::ExternalServiceInfo,
    context: AuditContext,
    reason: String,
) -> Problem {
    let service_id = service.id;
    match app_state
        .external_service_manager
        .delete_service(service_id)
        .await
    {
        Ok(deletion) => {
            if !deletion.orphaned_containers.is_empty()
                || !deletion.unrevoked_credential_project_ids.is_empty()
            {
                let audit = service_deleted_audit(
                    context,
                    service_id,
                    service.name.clone(),
                    service.service_type.to_string(),
                    &deletion,
                    Some(reason.clone()),
                );
                warn!(
                    service_id,
                    orphaned = ?audit.orphaned_containers,
                    "Rolled back a service create; its node is offline, so its container was \
                     left there and recorded as orphaned"
                );
                if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
                    error!(service_id, error = %error, "failed to audit the rolled-back service deletion");
                }
            }
            internal_server_error()
                .detail(format!(
                    "Service creation was rolled back because {reason}"
                ))
                .build()
        }
        Err(cleanup_error) => internal_server_error()
            .detail(format!(
                "Service {service_id} was created, but {reason}; automatic cleanup also failed: {cleanup_error}"
            ))
            .build(),
    }
}

/// Update external service
#[utoipa::path(
    put,
    path = "/external-services/{id}",
    tag = "External Services",
    request_body = UpdateExternalServiceRequest,
    responses(
        (status = 200, description = "Service updated successfully", body = ExternalServiceInfo),
        (status = 400, description = "Invalid request"),
        (status = 404, description = "Service not found"),
        (status = 409, description = "A major upgrade is in progress, or duplicate service names prevent safe resource control"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn update_service(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateExternalServiceRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // Membership of a linked project is not enough to change the service's
    // port or image and restart it: the caller's role in that project must
    // grant the write as well.
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;

    // The manager commits the new configuration, stops the container and
    // replaces it, then the outcome is audited. A client that disconnects
    // (or a proxy that times out) during an image pull or the replacement
    // must not cut that short: the container would stay stopped while the
    // row says running, and the write would go unaudited.
    let service = run_to_completion(
        "update a service",
        id,
        update_and_audit(app_state, auth, metadata, id, request),
    )
    .await?;
    Ok((StatusCode::OK, Json(service)))
}

/// [`update_service`]'s work: update the service and audit the outcome, an
/// update that was saved but not applied included.
async fn update_and_audit(
    app_state: Arc<AppState>,
    auth: temps_auth::AuthContext,
    metadata: RequestMetadata,
    id: i32,
    request: UpdateExternalServiceRequest,
) -> Result<crate::services::ExternalServiceInfo, Problem> {
    let service_config = crate::services::UpdateExternalServiceRequest {
        parameters: request.parameters.clone(),
        name: None,
        docker_image: request.docker_image.clone(),
    };

    // The update waits for any start, recreate or other change of the
    // service to finish. The caller's access is checked again once it no
    // longer waits: a project unlinked or an API key revoked meanwhile no
    // longer grants it.
    let updated = app_state
        .external_service_manager
        .update_service_if(id, service_config, || {
            caller_may_still_change(
                id,
                &auth,
                &app_state,
                temps_auth::Permission::ExternalServicesWrite,
            )
        })
        .await?;
    match updated {
        Ok(service) => {
            let audit = ExternalServiceUpdatedAudit::for_update(
                AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                service.id,
                service.name.clone(),
                service.service_type.to_string(),
                &audited_update_parameters(&request),
                None,
            );

            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok(service)
        }
        Err(failure) => {
            log_update_failure(id, &failure);
            audit_saved_but_not_applied(
                &app_state,
                &auth,
                &metadata,
                id,
                &audited_update_parameters(&request),
                &failure,
            )
            .await;
            let e = failure.error;
            if let Some(problem) = upgrade_error_problem(&e) {
                return Err(problem);
            }
            if matches!(
                e,
                crate::services::ExternalServiceError::ParameterValidationFailed { .. }
            ) {
                Err(bad_request().detail(e.to_string()).build())
            } else {
                Err(external_service_problem(
                    &e,
                    format!("Failed to update service: {}", e),
                ))
            }
        }
    }
}

/// The parameters an update request changes, as its audit entry names them:
/// an image change (`docker_image`, outside `parameters` in the request) is
/// one of them. Only names reach the audit log.
fn audited_update_parameters(
    request: &UpdateExternalServiceRequest,
) -> std::collections::HashMap<String, serde_json::Value> {
    let mut parameters = request.parameters.clone();
    if let Some(image) = &request.docker_image {
        parameters
            .entry("docker_image".to_string())
            .or_insert_with(|| serde_json::Value::String(image.clone()));
    }
    parameters
}

/// Log why the update of service `service_id` failed. Logged here: a client
/// that left never sees the answer. The error's text is safe to log: a
/// failed replacement container is described by its classified cause, never
/// by what it printed ([`crate::externalsvc::recreate_guard::ReplacementCause`]).
fn log_update_failure(service_id: i32, failure: &crate::services::ServiceUpdateFailure) {
    warn!(
        service_id,
        committed = failure.committed,
        error = %failure,
        "Updating service {} failed",
        service_id
    );
}

/// Audit an update the manager saved and then could not apply
/// ([`crate::services::ServiceUpdateFailure::committed`]): an edited port or
/// environment overrides the container did not take, or any failure after the
/// save (an image that could not be pulled, a container that did not start).
/// The stored configuration changed, so the write is recorded, with a safe
/// summary of why it did not apply, even though the request fails. A failure
/// before the save changed nothing and is not audited. Best effort, like
/// every audit write.
async fn audit_saved_but_not_applied(
    app_state: &AppState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
    service_id: i32,
    parameters: &std::collections::HashMap<String, serde_json::Value>,
    failure: &crate::services::ServiceUpdateFailure,
) {
    // The summary, never the error's text: the full message can quote the
    // replacement's output, and audit readers need not hold SecretsRead.
    let Some(not_applied) = failure.committed_outcome() else {
        return;
    };
    let service = match app_state
        .external_service_manager
        .get_service(service_id)
        .await
    {
        Ok(service) => service,
        Err(lookup) => {
            error!(
                service_id,
                error = %lookup,
                "Could not load service {} to audit its saved but unapplied update", service_id
            );
            return;
        }
    };
    let audit = ExternalServiceUpdatedAudit::for_update(
        AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service.id,
        service.name,
        service.service_type,
        parameters,
        Some(not_applied),
    );
    if let Err(audit_error) = app_state.audit_service.create_audit_log(&audit).await {
        error!(
            service_id,
            error = %audit_error,
            "Failed to create audit log for a saved but unapplied update"
        );
    }
}

/// Reveal one sensitive service parameter. Service detail responses never
/// contain plaintext values; every successful reveal is recorded separately.
#[utoipa::path(
    get,
    path = "/external-services/{id}/parameters/{param_name}",
    tag = "External Services",
    responses(
        (status = 200, description = "Sensitive parameter value", body = SensitiveValueResponse),
        (status = 400, description = "Parameter is not sensitive"),
        (status = 403, description = "Caller cannot access a project linked to this service"),
        (status = 404, description = "Service or parameter not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("param_name" = String, Path, description = "Sensitive parameter name")
    )
)]
async fn reveal_service_parameter(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((id, param_name)): Path<(i32, String)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    permission_guard!(auth, SecretsRead);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::SecretsRead,
    )
    .await?;
    require_service_parameter_project_access(&auth, &app_state, id).await?;

    let value = app_state
        .external_service_manager
        .get_sensitive_parameter_value(id, &param_name)
        .await
        .map_err(|error| match error {
            crate::services::ExternalServiceError::ServiceNotFound { .. }
            | crate::services::ExternalServiceError::ParameterNotFound { .. } => {
                not_found().detail(error.to_string()).build()
            }
            crate::services::ExternalServiceError::ParameterNotSensitive { .. } => {
                bad_request().detail(error.to_string()).build()
            }
            _ => internal_server_error().detail(error.to_string()).build(),
        })?;

    let audit = ExternalServiceParameterRevealedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_id: id,
        parameter_name: param_name,
    };
    let audit_result = app_state.audit_service.create_audit_log(&audit).await;
    if let Err(error) = &audit_result {
        error!(service_id = id, error = %error, "Failed to audit service parameter reveal");
    }
    require_reveal_audit(
        audit_result,
        "The parameter could not be revealed because its audit record failed",
    )?;

    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(SensitiveValueResponse { value }),
    ))
}

async fn require_service_parameter_project_access(
    auth: &temps_auth::AuthContext,
    app_state: &AppState,
    service_id: i32,
) -> Result<(), Problem> {
    if auth.is_deployment_token()
        || auth.is_admin()
        || auth.has_role(&temps_auth::Role::PlatformAdmin)
        || app_state.project_access_checker.is_none()
    {
        return Ok(());
    }

    let linked_projects = app_state
        .external_service_manager
        .list_service_projects(service_id)
        .await
        .map_err(|error| {
            error!(service_id, error = %error, "Failed to resolve linked projects for credential reveal");
            internal_server_error()
                .detail("Failed to verify service project access")
                .build()
        })?;
    let project_ids = linked_projects
        .into_iter()
        .map(|link| link.project.id)
        .collect::<Vec<_>>();
    if let Some(checker) = app_state.project_access_checker.as_ref() {
        super::metrics_handlers::require_access_to_any_linked_project(
            auth.user_id(),
            &project_ids,
            checker.as_ref(),
        )
        .await
    } else {
        Ok(())
    }
}

async fn authorize_service_link_source(
    auth: &temps_auth::AuthContext,
    scope: &crate::services::ExternalServiceProjectScope,
    checker: Option<&dyn temps_core::ProjectAccessChecker>,
) -> Result<Option<i32>, Problem> {
    if auth.is_admin() || auth.has_role(&temps_auth::Role::PlatformAdmin) {
        return Ok(None);
    }
    let Some(checker) = checker else {
        return Ok(None);
    };

    if scope.project_ids.is_empty() {
        return if scope.created_by_user_id == Some(auth.user_id()) {
            Ok(Some(auth.user_id()))
        } else {
            Err(forbidden()
                .title("Service Access Denied")
                .detail("The selected database is not available to this user")
                .build())
        };
    }

    let required = temps_auth::Permission::ExternalServicesWrite.to_string();
    let permissions = checker
        .effective_project_permissions_batch(auth.user_id(), &scope.project_ids)
        .await
        .map_err(|error| {
            error!(service_id = scope.service_id, error = %error, "service link permission resolution failed closed");
            internal_server_error()
                .title("Service Authorization Failed")
                .detail("Could not verify access to the selected database")
                .build()
        })?;
    if scope
        .project_ids
        .iter()
        .any(|project_id| !permissions.contains_key(project_id))
    {
        error!(
            service_id = scope.service_id,
            project_ids = ?scope.project_ids,
            "service link permission result omitted a project"
        );
        return Err(internal_server_error()
            .title("Service Authorization Failed")
            .detail("Could not verify access to the selected database")
            .build());
    }
    if permissions.values().any(
        |permissions| matches!(permissions, Some(permissions) if permissions.contains(&required)),
    ) {
        return Ok(None);
    }

    let fallback_ids = scope
        .project_ids
        .iter()
        .copied()
        .filter(|project_id| matches!(permissions.get(project_id), Some(None)))
        .collect::<Vec<_>>();
    let coarse_access = checker
        .user_can_access_projects(auth.user_id(), &fallback_ids)
        .await
        .map_err(|error| {
            error!(service_id = scope.service_id, error = %error, "service link membership resolution failed closed");
            internal_server_error()
                .title("Service Authorization Failed")
                .detail("Could not verify access to the selected database")
                .build()
        })?;
    if fallback_ids
        .iter()
        .any(|project_id| !coarse_access.contains_key(project_id))
    {
        error!(
            service_id = scope.service_id,
            project_ids = ?fallback_ids,
            "service link membership result omitted a project"
        );
        return Err(internal_server_error()
            .title("Service Authorization Failed")
            .detail("Could not verify access to the selected database")
            .build());
    }
    if coarse_access.values().any(|allowed| *allowed) {
        return Ok(None);
    }

    Err(forbidden()
        .title("Service Access Denied")
        .detail("Your project role cannot link this database")
        .build())
}

fn require_reveal_audit(
    result: temps_core::AuditResult<()>,
    detail: &'static str,
) -> Result<(), Problem> {
    result.map_err(|_| internal_server_error().detail(detail).build())
}

/// Canonical HTTP mapping for the upgrade/guard-related `ExternalServiceError`
/// variants, shared by `update_service`, `upgrade_service`, and `start_service`
/// so the same condition can't map to different status codes across handlers
/// (notably `UpgradeInProgress` must be 409 everywhere, not 500 on some).
/// Returns `None` for variants each handler should classify itself.
pub(crate) fn upgrade_error_problem(e: &crate::services::ExternalServiceError) -> Option<Problem> {
    use crate::services::ExternalServiceError as E;
    match e {
        E::Engine { .. } => engine_problem(e),
        E::UpgradeRejected { .. } => Some(bad_request().detail(e.to_string()).build()),
        // Refused before anything was saved, with what to do instead: a
        // conflict with the service as it is, not a malformed request.
        E::UpdateRefused { id, .. } => Some(
            conflict()
                .title("Update Refused")
                .detail(e.to_string())
                .value("error_code", "UPDATE_REFUSED")
                .value("service_id", *id)
                .build(),
        ),
        E::ServiceNotFound { .. } => Some(not_found().detail(e.to_string()).build()),
        // An image or parameter the engine does not accept: the request is
        // what has to change, through `PUT` and `POST .../upgrade` alike
        // (#2555 review).
        E::ParameterValidationFailed { .. } => Some(bad_request().detail(e.to_string()).build()),
        E::UpgradeInProgress { .. } => Some(conflict().detail(e.to_string()).build()),
        // Both "no daemon" variants go through the single shared mapping, so
        // the wording, the `error_code` and the `setup_path` are identical to
        // what create/start/stop/delete return for the same condition.
        E::LocalWorkloadsDisabled { .. } | E::DockerUnavailable(_) => worker_node_required(e),
        _ => None,
    }
}

/// Audit an upgrade of service `id` that failed with `e`, when the image was
/// applied and saved all the same ([`upgraded_but_not_stopped`]). Any other
/// failure changed nothing and is not audited.
async fn audit_upgraded_but_not_stopped(
    app_state: &AppState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
    id: i32,
    e: &crate::services::ExternalServiceError,
) {
    let Some((name, not_applied)) = upgraded_but_not_stopped(e) else {
        return;
    };
    let service_type = app_state
        .external_service_manager
        .get_service(id)
        .await
        .map(|service| service.service_type)
        .unwrap_or_default();
    let audit = ExternalServiceUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_id: id,
        name,
        service_type,
        updated_parameter_names: vec!["docker_image".to_string()],
        env_override_names: Vec::new(),
        env_overrides_cleared: false,
        not_applied: Some(not_applied),
    };
    if let Err(audit_error) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", audit_error);
    }
}

/// The service name and what the audit records when an upgrade was applied
/// but its stopped service could not be stopped again; `None` for any other
/// failure, which changed nothing.
fn upgraded_but_not_stopped(e: &crate::services::ExternalServiceError) -> Option<(String, String)> {
    let crate::services::ExternalServiceError::Engine { source, .. } = e else {
        return None;
    };
    match source.as_ref() {
        crate::externalsvc::EngineError::UpgradedButNotStopped { service, container } => Some((
            service.clone(),
            format!(
                "upgrade applied, but the service could not be stopped again: its container \
                 '{container}' is running and the service is recorded running"
            ),
        )),
        _ => None,
    }
}

/// Upgrade external service to new Docker image with data migration
/// This endpoint uses service-specific upgrade procedures (e.g., pg_upgrade for PostgreSQL)
#[utoipa::path(
    post,
    path = "/external-services/{id}/upgrade",
    tag = "External Services",
    request_body = UpgradeExternalServiceRequest,
    responses(
        (status = 200, description = "Service upgraded successfully", body = ExternalServiceInfo),
        (status = 400, description = "Invalid request or upgrade not supported"),
        (status = 404, description = "Service not found"),
        (status = 409, description = "A major upgrade is already in progress, or duplicate service names prevent safe resource control"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn upgrade_service(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpgradeExternalServiceRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // As for an update: a new image replaces the project's database, which
    // needs the write in a linked project, not only membership of one.
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;

    // An upgrade stops the container, migrates the data and starts the new
    // image. A client that disconnects during it must not cut that short, as
    // for an update.
    let service = run_to_completion(
        "upgrade a service",
        id,
        upgrade_and_audit(app_state, auth, metadata, id, request),
    )
    .await?;
    Ok((StatusCode::OK, Json(service)))
}

/// [`upgrade_service`]'s work: upgrade the service and audit the outcome.
async fn upgrade_and_audit(
    app_state: Arc<AppState>,
    auth: temps_auth::AuthContext,
    metadata: RequestMetadata,
    id: i32,
    request: UpgradeExternalServiceRequest,
) -> Result<crate::services::ExternalServiceInfo, Problem> {
    // Checked again once the upgrade no longer waits for the service lock.
    let upgraded = app_state
        .external_service_manager
        .upgrade_service_if(id, request.docker_image.clone(), || {
            caller_may_still_change(
                id,
                &auth,
                &app_state,
                temps_auth::Permission::ExternalServicesWrite,
            )
        })
        .await?;
    match upgraded {
        Ok(service) => {
            let audit = ExternalServiceUpdatedAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                service_id: service.id,
                name: service.name.clone(),
                service_type: service.service_type.to_string(),
                updated_parameter_names: vec!["docker_image".to_string()],
                env_override_names: Vec::new(),
                env_overrides_cleared: false,
                not_applied: None,
            };

            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok(service)
        }
        // Shared typed mapping first (UpgradeRejected->400, ServiceNotFound->404,
        // UpgradeInProgress->409), then upgrade-specific fallthrough.
        Err(e) => {
            // Logged here: a client that left never sees the answer.
            warn!(service_id = id, error = %e, "Upgrading service {} failed", id);
            // The image was upgraded and saved, but the stopped service could
            // not be stopped again: a write that happened, audited as such
            // (#2555 review).
            audit_upgraded_but_not_stopped(&app_state, &auth, &metadata, id, &e).await;
            if let Some(problem) = upgrade_error_problem(&e) {
                return Err(problem);
            }
            Err(external_service_problem(
                &e,
                format!("Failed to upgrade service: {}", e),
            ))
        }
    }
}

/// Copy every bucket of another managed S3 service into this one
///
/// Plain S3 semantics, so data moves between any two backends (RustFS to
/// Garage and back). The source is only read and existing target objects are
/// kept. Re-run it after switching writers to pick up late writes.
#[utoipa::path(
    post,
    path = "/external-services/{id}/migrate-s3",
    tag = "External Services",
    request_body = MigrateS3ServiceRequest,
    responses(
        (status = 200, description = "Buckets copied", body = crate::services::S3MigrationReport),
        (status = 400, description = "Either service is not a migratable managed S3 service"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Target external service ID")
    ),
    security(("bearer_auth" = []))
)]
async fn migrate_s3_service(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<MigrateS3ServiceRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;
    super::metrics_handlers::assert_service_permission_for_caller(
        request.source_service_id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesRead,
    )
    .await?;

    // The copy can run for hours on large buckets. It runs on its own task so
    // a client or proxy timeout that drops this handler cannot abandon it
    // half-way, and the audit entry is written by that same task so a copy
    // that finished is never unaudited.
    let source_service_id = request.source_service_id;
    let user_id = auth.user_id();
    let task_state = app_state.clone();
    let task = tokio::spawn(async move {
        let report = task_state
            .external_service_manager
            .migrate_s3_service(id, source_service_id)
            .await
            .map_err(|e| {
                error!(
                    target_service_id = id,
                    source_service_id, "Failed to migrate S3 data: {}", e
                );
                external_service_problem(&e, format!("Failed to migrate S3 data: {}", e))
            })?;

        let target_name = match task_state
            .external_service_manager
            .get_service_details(id)
            .await
        {
            Ok(details) => details.service.name,
            Err(e) => {
                warn!(
                    service_id = id,
                    "Could not load service name for audit: {}", e
                );
                String::new()
            }
        };
        let audit = ExternalServiceS3MigratedAudit {
            context: AuditContext {
                user_id,
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            target_service_id: id,
            target_name,
            source_service_id: report.source_service_id,
            source_backend: report.source_backend.clone(),
            target_backend: report.target_backend.clone(),
            buckets: report.buckets.clone(),
        };
        if let Err(e) = task_state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log: {}", e);
        }
        Ok::<_, Problem>(report)
    });
    let report = task.await.map_err(|e| {
        error!(
            target_service_id = id,
            source_service_id, "S3 migration task did not complete: {}", e
        );
        internal_server_error()
            .title("S3 Migration Interrupted")
            .detail(format!(
                "The migration from service {} into service {} did not complete: {}",
                source_service_id, id, e
            ))
            .build()
    })??;

    Ok((StatusCode::OK, Json(report)))
}

/// Query of `DELETE /external-services/{id}`.
#[derive(Debug, Default, serde::Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeleteServiceQuery {
    /// Also unlink the service from every project it is linked to, in the
    /// same transaction. Needs `external_services:write` on each of those
    /// projects (what unlinking one requires). Without it a linked service
    /// is refused with 400.
    #[serde(default)]
    pub unlink: bool,
}

/// Delete external service
///
/// A linked service is refused unless `unlink=true`, which removes its
/// project links in the same transaction as the service and needs
/// `external_services:write` on every linked project.
#[utoipa::path(
    delete,
    path = "/external-services/{id}",
    tag = "External Services",
    responses(
        (status = 204, description = "Service deleted successfully"),
        (status = 400, description = "Cannot delete: service is still linked to projects (pass unlink=true)"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Insufficient permission to delete this service, or to unlink it from a linked project"),
        (status = 409, description = "An active restore uses this service, or duplicate service names prevent safe resource control"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        DeleteServiceQuery
    )
)]
async fn delete_service(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Query(query): Query<DeleteServiceQuery>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesDelete);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesDelete,
    )
    .await?;

    // Unlinking a project as part of the delete is authorized exactly like
    // `DELETE /external-services/{id}/projects/{project_id}`, for every
    // linked project: access to one of them is not enough.
    let unlinked_projects = if query.unlink {
        let project_ids = app_state
            .external_service_manager
            .linked_project_ids(id)
            .await
            .map_err(|e| {
                external_service_problem(
                    &e,
                    format!("Failed to list the projects of service {}: {}", id, e),
                )
            })?;
        for project_id in &project_ids {
            let project_id = *project_id;
            project_permission_guard!(
                auth,
                ExternalServicesWrite,
                project_id,
                app_state.project_access_checker
            );
            project_scope_guard!(auth, project_id);
        }
        project_ids
    } else {
        Vec::new()
    };

    let service_details = app_state
        .external_service_manager
        .get_service_details(id)
        .await
        .map_err(|e| {
            external_service_problem(&e, format!("Failed to get service details: {}", e))
        })?;
    let user_id = auth.user_id();
    run_to_completion(
        "delete a service",
        id,
        delete_and_reconcile(
            app_state,
            service_details.service,
            query.unlink,
            unlinked_projects,
            user_id,
            metadata,
        ),
    )
    .await
}

/// The answer to a deletion refused because the service's open down alarms
/// could not record it first: nothing was deleted, and a retry may succeed.
fn deletion_not_prepared(service_id: i32) -> Problem {
    ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
        .title("Service Deletion Not Prepared")
        .detail(format!(
            "Could not record service {service_id} in its open down alarms before deleting it, \
             so they could not be closed once it is gone. Nothing was deleted; retry the deletion."
        ))
        .build()
}

/// Delete the service (and its links, if `unlink`), audit it and take it off
/// the networks of the projects it was linked to.
async fn delete_and_reconcile(
    app_state: Arc<AppState>,
    service: crate::services::ExternalServiceInfo,
    unlink: bool,
    unlinked_projects: Vec<i32>,
    user_id: i32,
    metadata: RequestMetadata,
) -> Result<StatusCode, Problem> {
    let id = service.id;
    // So its down alarms can be matched to it after the deletion clears
    // their `service_id` (see `resolve_deleted_service_alarms`). Refused,
    // with nothing deleted, when that fails: an alarm left without it would
    // stay open with no service to close it.
    if let Some(monitor) = app_state.health_monitor.as_ref() {
        if !monitor.prepare_service_deletion(id).await {
            return Err(deletion_not_prepared(id));
        }
    }
    let deleted = if unlink {
        app_state
            .external_service_manager
            .delete_service_and_links(id, &unlinked_projects)
            .await
    } else {
        app_state.external_service_manager.delete_service(id).await
    };
    let deletion = match deleted {
        Ok(deletion) => deletion,
        Err(e @ crate::services::ExternalServiceError::ServiceHasLinkedProjects { .. }) => {
            let hint = if unlink {
                ""
            } else {
                "; pass unlink=true to unlink it from them in the same call"
            };
            return Err(bad_request().detail(format!("{e}{hint}")).build());
        }
        Err(e) => {
            return Err(external_service_problem(
                &e,
                format!("Failed to delete service: {}", e),
            ))
        }
    };
    let context = AuditContext {
        user_id,
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    let audit = service_deleted_audit(
        context.clone(),
        id,
        service.name.clone(),
        service.service_type.to_string(),
        &deletion,
        None,
    );
    if !audit.orphaned_containers.is_empty() {
        warn!(
            service_id = id,
            orphaned = %audit.orphaned_containers.join("; "),
            "Service deleted; containers on offline nodes were left in place and recorded as \
             orphaned. If those hosts still exist, remove them there with `docker rm -f`"
        );
    }

    for project_id in &unlinked_projects {
        let audit = ExternalServiceProjectUnlinkedAudit {
            context: context.clone(),
            service_id: id,
            service_name: service.name.clone(),
            project_id: *project_id,
        };
        if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
            error!(service_id = id, project_id, error = %error, "failed to audit service unlink");
        }
    }
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }
    // Its down alarms (a lost-node one tells the operator to delete it)
    // describe a service that no longer exists, and no probe will close
    // them now. Only after the deletion succeeded; a failure is logged.
    if let Some(monitor) = app_state.health_monitor.as_ref() {
        monitor.resolve_deleted_service_alarms(id).await;
    }

    // As after an unlink: the projects' application networks lose the service.
    // Every project is reconciled even when an earlier one fails: the service
    // and its links are already gone, so a retried delete answers 404 and
    // could never reach the projects skipped here.
    reconcile_unlinked_projects(
        app_state.application_network_reconciler.as_ref(),
        id,
        &unlinked_projects,
    )
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Reconcile the application network of every project service `service_id`
/// was unlinked from, attempting each one. Each project fails closed on its
/// own (its workspaces are stopped when revocation cannot be confirmed); the
/// error names every project whose reconciliation failed.
async fn reconcile_unlinked_projects(
    reconciler: Option<&Arc<dyn temps_core::ApplicationDataNetworkReconciler>>,
    service_id: i32,
    unlinked_projects: &[i32],
) -> Result<(), Problem> {
    let mut failures = Vec::new();
    for project_id in unlinked_projects {
        if let Err(error) = reconcile_application_network(reconciler, *project_id).await {
            failures.push(format!("project {project_id}: {error}"));
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    Err(internal_server_error()
        .detail(format!(
            "Service {service_id} was deleted and unlinked from projects {unlinked_projects:?}, but network revocation could not be confirmed for {}, so their application workspaces were stopped: {}",
            if failures.len() == 1 { "one project" } else { "several projects" },
            failures.join("; ")
        ))
        .build())
}

/// Check service health
#[utoipa::path(
    get,
    path = "/external-services/{id}/health",
    tag = "External Services",
    responses(
        (status = 200, description = "Health check result", body = bool),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn check_health(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    match app_state
        .external_service_manager
        .check_service_health(id)
        .await
    {
        Ok(health) => Ok((StatusCode::OK, Json(health))),
        Err(e) => Err(service_health_problem(e)),
    }
}

/// Per-member health for a Postgres HA cluster.
///
/// Reads pg_auto_failover's `pgautofailover.node` table from the cluster's
/// monitor (TLS, autoctl_node) and joins each member with its
/// `pg_stat_replication` row from the current primary. Returns one row per
/// data member with role/state, sync state, and replay lag.
///
/// Returns `200` with `monitor_error` set when the monitor is briefly
/// unreachable (UI surfaces it as a banner above the table); the table
/// itself is empty in that case. Returns `400` for non-cluster services.
#[utoipa::path(
    get,
    path = "/external-services/{id}/cluster-health",
    tag = "External Services",
    responses(
        (status = 200, description = "Per-member cluster health report", body = ClusterHealthReportResponse),
        (status = 400, description = "Service is not a cluster"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    ),
    security(("bearer_auth" = []))
)]
async fn get_cluster_health(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    // Fetch the underlying row to (a) confirm existence, (b) check topology.
    let service = match app_state.external_service_manager.get_service(id).await {
        Ok(s) => s,
        Err(e) => match e.to_string().as_str() {
            "Service not found" => {
                return Err(not_found()
                    .detail(format!("External service {} not found", id))
                    .build())
            }
            _ => {
                return Err(external_service_problem(
                    &e,
                    format!("Failed to load service {}: {}", id, e),
                ))
            }
        },
    };

    if service.topology != "cluster" {
        return Err(bad_request()
            .detail(format!(
                "Service {} is not a cluster (topology = {:?}); cluster-health is only \
                 defined for HA clusters",
                id, service.topology
            ))
            .build());
    }

    let report = app_state
        .external_service_manager
        .cluster_health(&service)
        .await;
    let mut body: ClusterHealthReportResponse = report.into();
    let (switchover, fenced_members) = app_state
        .external_service_manager
        .switchover_status(service.id);
    body.switchover = switchover;
    body.fenced_members = fenced_members;
    Ok((StatusCode::OK, Json(body)))
}

/// Build the health response, adding the down-alert state once the failure
/// streak has reached the alert threshold.
async fn service_health_response(
    app_state: &AppState,
    snap: crate::services::ServiceHealthSnapshot,
) -> ServiceHealthResponse {
    let service_id = snap.service_id;
    let reached_threshold =
        snap.consecutive_failures >= crate::health_monitor::CONSECUTIVE_FAILURES_BEFORE_ALERT;
    let alarm = snap.down_alarm.clone();
    let mut response = ServiceHealthResponse::from(snap);
    if reached_threshold {
        let severity = crate::health_monitor::DOWN_ALERT_SEVERITY.as_str();
        let destinations = match app_state
            .notification_service
            .destination_count(severity)
            .await
        {
            Ok(count) => count,
            Err(e) => {
                warn!(
                    "Could not count {} notification destinations for service {} health status: {}",
                    severity, service_id, e
                );
                None
            }
        };
        response.down_alert = Some(ServiceDownAlertResponse::new(
            alarm.as_ref(),
            severity,
            destinations,
            chrono::Utc::now(),
        ));
    }
    response
}

/// Persisted health status for an external service
///
/// Returns the latest health probe result recorded by
/// `ExternalServiceHealthMonitor`, plus recent check history for sparklines
/// and a 24-hour uptime percentage. Safe to poll from the UI every 30s.
#[utoipa::path(
    get,
    path = "/external-services/{id}/health-status",
    tag = "External Services",
    responses(
        (status = 200, description = "Current health + recent history", body = ServiceHealthResponse),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error"),
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("limit" = Option<u64>, Query, description = "Max number of recent checks (default 50, max 200)"),
    )
)]
async fn get_service_health_status(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    let limit = params
        .get("limit")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(50);

    match app_state
        .external_service_manager
        .get_health_snapshot(id, limit)
        .await
    {
        Ok(snap) => Ok((
            StatusCode::OK,
            Json(service_health_response(&app_state, snap).await),
        )),
        Err(crate::services::ExternalServiceError::ServiceNotFound { .. }) => {
            Err(not_found().detail("Service not found").build())
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to load service health: {}", e),
        )),
    }
}

/// Run a health check for one service right now
///
/// Triggers the same engine-specific probe as the background monitor, writes
/// a history row, updates the denormalized fields on `external_services`, and
/// fires alerts on the Nth consecutive failure (so consecutive-failure state
/// stays honest). Returns the fresh snapshot the UI can display immediately.
#[utoipa::path(
    post,
    path = "/external-services/{id}/health-check",
    tag = "External Services",
    responses(
        (status = 200, description = "Fresh health snapshot after probing", body = ServiceHealthResponse),
        (status = 404, description = "Service not found"),
        (status = 503, description = "Health monitor not running on this node"),
        (status = 500, description = "Internal server error"),
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
    )
)]
async fn trigger_service_health_check(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;

    let Some(monitor) = app_state.health_monitor.as_ref() else {
        return Err(ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Health Monitor Unavailable")
            .detail(
                "Health monitor is not running on this node. Manual checks are only \
                 available on the control plane.",
            )
            .build());
    };

    match monitor.run_check_for(id).await {
        Ok(()) => {}
        Err(crate::health_monitor::HealthMonitorError::ServiceNotFound { .. }) => {
            return Err(not_found().detail("Service not found").build());
        }
        Err(e) => {
            return Err(internal_server_error()
                .detail(format!("Manual health check failed: {}", e))
                .build());
        }
    }

    // Audit — manual probes are a write action. Log failure, don't propagate.
    let audit = ServiceHealthChecked {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_id: id,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log for manual health check: {}", e);
    }

    // Return the fresh snapshot (same shape as GET /health-status).
    match app_state
        .external_service_manager
        .get_health_snapshot(id, 50)
        .await
    {
        Ok(snap) => Ok((
            StatusCode::OK,
            Json(service_health_response(&app_state, snap).await),
        )),
        Err(crate::services::ExternalServiceError::ServiceNotFound { .. }) => {
            Err(not_found().detail("Service not found").build())
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to load service health: {}", e),
        )),
    }
}

/// Problem type of a `/wal-health` 404 whose last check could not run.
pub const WAL_HEALTH_NOT_CHECKED_TYPE: &str = "https://temps.sh/probs/wal-health-not-checked";

/// Postgres WAL & archive health snapshot
///
/// Returns the latest WAL/archive health snapshot recorded by the background
/// health monitor for a Postgres external service. Powers the warning banner
/// on the service detail page when the disk is filling up due to stale
/// replication slots, archive backlog, or misconfigured `archive_command`.
///
/// Returns 404 when no snapshot exists yet (probe hasn't run, or the service
/// isn't Postgres). When the last check could not run (a database on a
/// worker whose agent predates the WAL probe, or cannot be reached), the 404
/// has type `https://temps.sh/probs/wal-health-not-checked` and carries
/// `reason` and `checked_at`, so the page can say the check is not happening.
#[utoipa::path(
    get,
    path = "/external-services/{id}/wal-health",
    operation_id = "getPostgresWalHealth",
    tag = "External Services",
    responses(
        (status = 200, description = "Latest WAL health snapshot", body = crate::externalsvc::postgres_wal_health::PostgresWalHealth),
        (status = 404, description = "Service not found, or no WAL snapshot available. Type `https://temps.sh/probs/wal-health-not-checked` with `reason` and `checked_at` when the last check could not run"),
        (status = 500, description = "Internal server error"),
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
    )
)]
async fn get_postgres_wal_health(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    match app_state
        .external_service_manager
        .get_postgres_wal_health_reading(id)
        .await
    {
        Ok(crate::services::WalHealthReading::Snapshot(snapshot)) => {
            Ok((StatusCode::OK, Json(snapshot)))
        }
        Ok(crate::services::WalHealthReading::Unchecked(unchecked)) => {
            Err(ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_(WAL_HEALTH_NOT_CHECKED_TYPE)
                .title("WAL Health Not Checked")
                .detail(unchecked.reason.clone())
                .value("reason", &unchecked.reason)
                .value("checked_at", unchecked.checked_at)
                .build())
        }
        Ok(crate::services::WalHealthReading::Missing) => Err(not_found()
            .detail(format!(
                "No WAL health snapshot available for service {}",
                id
            ))
            .build()),
        Err(crate::services::ExternalServiceError::ServiceNotFound { .. }) => {
            Err(not_found().detail("Service not found").build())
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to load WAL health: {}", e),
        )),
    }
}

/// Repoint a service's continuous archive source
///
/// Deliberately, explicitly moves where a service's continuous, standing
/// archiving process writes: Postgres/Timescale's WAL-G `archive_command`,
/// or MariaDB's binlog shipper. Both need everything written under one S3
/// prefix to stay restorable — data archived before this call lives under
/// the *previous* source and will no longer be verifiable or replayable
/// once archiving points at the new one.
///
/// This exists because a backup schedule that requests a different S3
/// source than the one archiving is currently pinned to is refused, not
/// silently honoured (see `ExternalServiceManager::repoint_continuous_archive_source`
/// for the incident this prevents). Call this endpoint to deliberately move
/// the pin instead — for example, to switch a service from an operator's
/// own S3 source onto Temps Cloud's managed one.
#[utoipa::path(
    post,
    path = "/external-services/{id}/continuous-archive-source",
    operation_id = "repointContinuousArchiveSource",
    tag = "External Services",
    request_body = RepointContinuousArchiveSourceRequest,
    responses(
        (status = 200, description = "Continuous archive source repointed", body = ContinuousArchiveSourceResponse),
        (status = 400, description = "Service type does not support continuous archiving, or the requested S3 source does not exist"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error"),
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
    )
)]
async fn repoint_continuous_archive_source(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<RepointContinuousArchiveSourceRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;

    // `assert_service_owned_by_caller` only proves the caller may manage
    // `id` -- it says nothing about whether they may use
    // `request.new_s3_source_id`. Unlike `external_services`, `s3_sources`
    // carries no project scoping at all (see its entity definition), so
    // every other endpoint that touches one (`list_s3_sources`,
    // `create_s3_source`, `get_s3_source`, `update_s3_source` in
    // `temps-backup`) gates on "instance admin, or no team-access checker is
    // registered at all" instead. Without the same gate here, a Teams
    // project admin with only `ExternalServicesWrite` on their own project
    // could name the ID of an S3 source they were never granted and redirect
    // this service's WAL straight into it.
    if !auth.is_instance_admin()
        && !(auth.project_id().is_none() && app_state.project_access_checker.is_none())
    {
        return Err(forbidden()
            .title("Insufficient Permissions")
            .detail("Only an administrator may repoint a continuous archive source")
            .build());
    }

    let previous_s3_source_id = match app_state.external_service_manager.get_service(id).await {
        Ok(service) => service.continuous_archive_s3_source_id,
        Err(crate::services::ExternalServiceError::ServiceNotFound { .. }) => {
            return Err(not_found().detail("Service not found").build());
        }
        Err(e) => {
            return Err(external_service_problem(
                &e,
                format!("Failed to load service: {}", e),
            ))
        }
    };

    match app_state
        .external_service_manager
        .repoint_continuous_archive_source(id, request.new_s3_source_id)
        .await
    {
        Ok(service) => {
            let audit = ContinuousArchiveSourceRepointedAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                service_id: service.id,
                name: service.name.clone(),
                previous_s3_source_id,
                new_s3_source_id: request.new_s3_source_id,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            let Some(pinned_at) = service.continuous_archive_pinned_at else {
                return Err(internal_server_error()
                    .detail("Repoint succeeded but the service has no pin timestamp")
                    .build());
            };
            Ok((
                StatusCode::OK,
                Json(ContinuousArchiveSourceResponse {
                    service_id: service.id,
                    continuous_archive_s3_source_id: request.new_s3_source_id,
                    continuous_archive_pinned_at: pinned_at.to_rfc3339(),
                }),
            ))
        }
        Err(crate::services::ExternalServiceError::ServiceNotFound { .. }) => {
            Err(not_found().detail("Service not found").build())
        }
        Err(e @ crate::services::ExternalServiceError::InvalidServiceType { .. }) => {
            Err(bad_request().detail(e.to_string()).build())
        }
        Err(e @ crate::services::ExternalServiceError::ParameterValidationFailed { .. }) => {
            Err(bad_request().detail(e.to_string()).build())
        }
        // Distinct from a plain 500: the DB persist failed after retries, so
        // retrying this same request once the database is reachable is the
        // correct recovery action. For Postgres/Timescale the container was
        // already physically repointed (genuine desync); for MariaDB nothing
        // moved (pin update is the entire repoint, so a retry is safe and
        // idempotent). Either way the caller needs to know to retry, not just
        // "something went wrong, investigate the logs" -- a client that only
        // sees a generic 500 has no way to tell those two situations apart.
        // `e.to_string()` surfaces the engine-accurate detail from the error.
        Err(e @ crate::services::ExternalServiceError::ArchiveSourceDesynced { .. }) => {
            Err(ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
                .title("Archive Source Pin Desynchronized")
                .detail(e.to_string())
                .build())
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to repoint continuous archive source: {}", e),
        )),
    }
}

/// Current health status for many services at once
///
/// Powers the status dot on the Storage list page. Pass a comma-separated
/// list of service IDs via `?ids=1,2,3`. Omit to get every service.
#[utoipa::path(
    get,
    path = "/external-services/health-status-batch",
    tag = "External Services",
    responses(
        (status = 200, description = "Batch of current health statuses", body = ServiceHealthStatusBatchResponse),
        (status = 500, description = "Internal server error"),
    ),
    params(
        ("ids" = Option<String>, Query, description = "Comma-separated service IDs. Omit for all services."),
    )
)]
async fn list_service_health_statuses(
    State(app_state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    // When `ids` is omitted this reports health for the whole fleet. A
    // project-bound deployment token must not enumerate foreign services.
    deny_deployment_token!(auth);

    let ids: Vec<i32> = params
        .get("ids")
        .map(|raw| {
            raw.split(',')
                .filter_map(|s| s.trim().parse::<i32>().ok())
                .collect()
        })
        .unwrap_or_default();

    // When `ids` is omitted, fall back to every service the user can see.
    let ids = if ids.is_empty() {
        match app_state.external_service_manager.list_services().await {
            Ok(svcs) => svcs.into_iter().map(|s| s.id).collect::<Vec<_>>(),
            Err(e) => {
                return Err(external_service_problem(
                    &e,
                    format!("Failed to list services: {}", e),
                ))
            }
        }
    } else {
        ids
    };

    match app_state
        .external_service_manager
        .list_health_statuses(&ids)
        .await
    {
        Ok(entries) => Ok((
            StatusCode::OK,
            Json(ServiceHealthStatusBatchResponse {
                statuses: entries
                    .into_iter()
                    .map(ServiceHealthStatusEntryResponse::from)
                    .collect(),
            }),
        )),
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to load health statuses: {}", e),
        )),
    }
}

/// Start an external service
#[utoipa::path(
    post,
    path = "/external-services/{id}/start",
    tag = "External Services",
    responses(
        (status = 200, description = "Service started successfully", body = ExternalServiceInfo),
        (status = 400, description = "The service's stored configuration cannot be used to start it"),
        (status = 404, description = "Service not found"),
        (status = 409, description = "A Postgres major upgrade is in progress, duplicate service names prevent safe resource control, another cluster action is in progress, the cluster or one of its members is still being provisioned, or the cluster's provisioning failed"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn start_service(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;
    // The start, its status write and its audit run on a task of their
    // own: a client that disconnects after the container started must not
    // leave the row and the audit log behind what runs.
    let service = run_to_completion(
        "start a service",
        id,
        start_and_audit(app_state, auth, metadata, id),
    )
    .await?;
    Ok((StatusCode::OK, Json(service)))
}

/// [`start_service`]'s work: start the service once the caller may still
/// change it, then audit it.
async fn start_and_audit(
    app_state: Arc<AppState>,
    auth: temps_auth::AuthContext,
    metadata: RequestMetadata,
    id: i32,
) -> Result<crate::services::ExternalServiceInfo, Problem> {
    match app_state
        .external_service_manager
        .get_service_details(id)
        .await
    {
        Ok(service_details) => {
            // Waits for any other change of the service; the caller's
            // access is checked again once it no longer waits.
            match app_state
                .external_service_manager
                .start_service_if(service_details.service.id, || {
                    caller_may_still_change(
                        id,
                        &auth,
                        &app_state,
                        temps_auth::Permission::ExternalServicesWrite,
                    )
                })
                .await?
            {
                Ok(service) => {
                    // Create audit log with metadata
                    let audit = ExternalServiceStatusChangedAudit {
                        context: AuditContext {
                            user_id: auth.user_id(),
                            ip_address: Some(metadata.ip_address.clone()),
                            user_agent: metadata.user_agent.clone(),
                        },
                        service_id: service.id,
                        name: service.name.clone(),
                        service_type: service.service_type.to_string(),
                        new_status: "started".to_string(),
                    };

                    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                        error!("Failed to create audit log: {}", e);
                    }

                    Ok(service)
                }
                Err(e) => {
                    error!("Failed to start service: {}", e);
                    if let Some(problem) = upgrade_error_problem(&e) {
                        return Err(problem);
                    }
                    Err(external_service_problem(
                        &e,
                        format!("Failed to start service: {}", e),
                    ))
                }
            }
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to get service details: {}", e),
        )),
    }
}

/// Retry a failed cluster service initialization.
///
/// Cleans up any leftover containers from the previous attempt and
/// re-runs cluster initialization with the provided member specifications.
#[utoipa::path(
    post,
    path = "/external-services/{id}/retry",
    tag = "External Services",
    request_body = RetryClusterRequest,
    responses(
        (status = 200, description = "Cluster retry initiated", body = ExternalServiceInfo),
        (status = 400, description = "Service is not a failed cluster"),
        (status = 403, description = "Insufficient permissions or deployment-token caller"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn retry_cluster(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<RetryClusterRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // Cluster topology changes are operator actions on shared infrastructure;
    // a project-scoped deployment token never needs them, even for a service
    // linked to its own project.
    deny_deployment_token!(auth);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;

    let members: Vec<crate::services::ClusterMemberRequest> = request
        .members
        .into_iter()
        .map(|m| crate::services::ClusterMemberRequest {
            role: m.role,
            node_id: m.node_id,
        })
        .collect();

    match app_state
        .external_service_manager
        .retry_cluster(id, &members)
        .await
    {
        Ok(service) => {
            let audit = ExternalServiceStatusChangedAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                service_id: service.id,
                name: service.name.clone(),
                service_type: service.service_type.to_string(),
                new_status: "retry".to_string(),
            };

            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok((StatusCode::OK, Json(service)))
        }
        Err(e) => {
            error!("Failed to retry cluster service {}: {}", id, e);
            Err(cluster_operation_problem(&e, "retry cluster"))
        }
    }
}

/// Begin adding a single new member to a running cluster.
///
/// Currently only `replica` members can be added at runtime. The
/// response is **202 Accepted** as soon as the validation passes and
/// the placeholder `service_members` row is inserted. The actual
/// container provisioning + DNS registration runs in the background;
/// poll `GET /external-services/{id}/members/{member_id}` to watch
/// `provisioning_step` advance through the phases.
#[utoipa::path(
    post,
    path = "/external-services/{id}/members",
    tag = "External Services",
    request_body = AddClusterMemberRequest,
    responses(
        (status = 202, description = "Cluster member provisioning started", body = ServiceMemberInfo),
        (status = 400, description = "Validation failed (wrong topology, status, or role)"),
        (status = 403, description = "Insufficient permissions or deployment-token caller"),
        (status = 404, description = "Service or requested node not found"),
        (status = 409, description = "The member cannot be placed as requested, or this process has no local Docker daemon"),
        (status = 500, description = "Internal server error")
    ),
    params(("id" = i32, Path, description = "External service ID")),
    security(("bearer_auth" = []))
)]
async fn add_cluster_member(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<AddClusterMemberRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // Cluster topology changes are operator actions on shared infrastructure;
    // a project-scoped deployment token never needs them, even for a service
    // linked to its own project.
    deny_deployment_token!(auth);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;

    match app_state
        .external_service_manager
        .add_cluster_member(id, &request.role, request.node_id)
        .await
    {
        Ok(member) => {
            let service = match app_state.external_service_manager.get_service(id).await {
                Ok(s) => Some(s),
                Err(e) => {
                    error!("Failed to load service {} for audit: {}", id, e);
                    None
                }
            };

            let audit = ExternalServiceClusterMemberAddedAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                service_id: id,
                service_name: service.as_ref().map(|s| s.name.clone()).unwrap_or_default(),
                member_id: member.id,
                role: member.role.clone(),
                ordinal: member.ordinal,
                node_id: member.node_id,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            let wire: ServiceMemberInfo = member.into();
            Ok((StatusCode::ACCEPTED, Json(wire)))
        }
        Err(e) => {
            error!("Failed to add cluster member to service {}: {}", id, e);
            Err(cluster_operation_problem(&e, "add cluster member"))
        }
    }
}

/// Get a single cluster member's current state.
///
/// Used by the add-member page to poll the row every second while the
/// background provisioning task walks through its phases. The
/// `provisioning_step` field advances through `inserting_row` →
/// `provisioning_container` → `registering_dns` → `done` (or `failed`
/// with `provisioning_error` set).
#[utoipa::path(
    get,
    path = "/external-services/{id}/members/{member_id}",
    tag = "External Services",
    responses(
        (status = 200, description = "Cluster member details", body = ServiceMemberInfo),
        (status = 404, description = "Service or member not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("member_id" = i32, Path, description = "Cluster member ID")
    ),
    security(("bearer_auth" = []))
)]
async fn get_cluster_member(
    State(app_state): State<Arc<AppState>>,
    Path((id, member_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    match app_state
        .external_service_manager
        .get_cluster_member(id, member_id)
        .await
    {
        Ok(member) => {
            let wire: ServiceMemberInfo = member.into();
            Ok((StatusCode::OK, Json(wire)))
        }
        Err(e) => Err(cluster_operation_problem(&e, "load cluster member")),
    }
}

/// Remove a single member from a running cluster.
///
/// Refuses to remove the monitor (singleton), the current primary
/// (failover first), or any member if the cluster would drop below the
/// 2-data-member quorum required for HA. Stops + removes the container,
/// deletes the row, and drops the Tier-2 DNS record.
#[utoipa::path(
    delete,
    path = "/external-services/{id}/members/{member_id}",
    tag = "External Services",
    responses(
        (status = 204, description = "Cluster member removed"),
        (status = 400, description = "Validation failed (monitor, primary, or quorum violation)"),
        (status = 403, description = "Insufficient permissions or deployment-token caller"),
        (status = 404, description = "Service or member not found"),
        (status = 409, description = "The member is still being provisioned"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("member_id" = i32, Path, description = "Cluster member ID")
    ),
    security(("bearer_auth" = []))
)]
async fn remove_cluster_member(
    State(app_state): State<Arc<AppState>>,
    Path((id, member_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // Cluster topology changes are operator actions on shared infrastructure;
    // a project-scoped deployment token never needs them, even for a service
    // linked to its own project.
    deny_deployment_token!(auth);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;

    match app_state
        .external_service_manager
        .remove_cluster_member(id, member_id)
        .await
    {
        Ok(removal) => {
            let service_name = match app_state.external_service_manager.get_service(id).await {
                Ok(s) => s.name,
                Err(_) => String::new(),
            };

            let audit = ExternalServiceClusterMemberRemovedAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                service_id: id,
                service_name,
                member_id,
                orphaned_container: removal.orphaned_container.map(|c| c.to_string()),
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok(StatusCode::NO_CONTENT)
        }
        Err(e) => {
            error!(
                "Failed to remove cluster member {} from service {}: {}",
                member_id, id, e
            );
            Err(cluster_operation_problem(&e, "remove cluster member"))
        }
    }
}

/// Promote a replica to primary: a planned switchover that keeps every
/// acknowledged write. Refused unless the failover monitor shows the primary
/// replicating synchronously and the member a healthy, caught-up standby.
/// The primary is then made read-only, the member waits until it has flushed
/// the primary's last write, and the monitor is asked to promote it. Answers
/// once the promotion was requested (within seconds, never a minute): if the
/// monitor's answer was lost, `detail` says so. The switchover runs on if
/// the client disconnects; its outcome shows in the cluster health report's
/// `switchover`.
#[utoipa::path(
    post,
    path = "/external-services/{id}/members/{member_id}/promote",
    tag = "External Services",
    responses(
        (status = 202, description = "The promotion was requested, not yet confirmed: the old primary is read-only, and `detail` says whether the monitor's answer was lost. Follow the outcome in the cluster health report's `switchover`", body = SwitchoverStatus),
        (status = 400, description = "Validation failed (monitor, already primary, not running, etc.)"),
        (status = 403, description = "Insufficient permissions or deployment-token caller"),
        (status = 404, description = "Service or member not found"),
        (status = 409, description = "Switchover refused because the cluster is not in a state that keeps every acknowledged write (nothing changed), or it stopped part way (`detail` says whether the primary is writable), or the member's node stayed busy and ran nothing: retry"),
        (status = 500, description = "Internal error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("member_id" = i32, Path, description = "Cluster member ID")
    ),
    security(("bearer_auth" = []))
)]
async fn promote_cluster_member(
    State(app_state): State<Arc<AppState>>,
    Path((id, member_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // Cluster topology changes are operator actions on shared infrastructure;
    // a project-scoped deployment token never needs them, even for a service
    // linked to its own project.
    deny_deployment_token!(auth);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;

    match app_state
        .external_service_manager
        .promote_cluster_member(id, member_id)
        .await
    {
        Ok(status) => {
            // Pull the member name for the audit log; failure here is
            // non-fatal (we already promoted, the audit row just won't
            // include the container name).
            let (service_name, container_name) = match (
                app_state.external_service_manager.get_service(id).await,
                app_state
                    .external_service_manager
                    .get_cluster_member(id, member_id)
                    .await,
            ) {
                (Ok(svc), Ok(m)) => (svc.name, m.container_name),
                _ => (String::new(), String::new()),
            };

            let audit = ExternalServiceClusterMemberPromotedAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                service_id: id,
                service_name,
                member_id,
                container_name,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok((StatusCode::ACCEPTED, Json(status)))
        }
        Err(e) => {
            error!(
                "Failed to promote cluster member {} on service {}: {}",
                member_id, id, e
            );
            Err(cluster_operation_problem(&e, "promote cluster member"))
        }
    }
}

/// Stop an external service
#[utoipa::path(
    post,
    path = "/external-services/{id}/stop",
    tag = "External Services",
    responses(
        (status = 200, description = "Service stopped successfully", body = ExternalServiceInfo),
        (status = 400, description = "The service's stored configuration cannot be used to stop it"),
        (status = 404, description = "Service not found"),
        (status = 409, description = "Duplicate service names prevent safe resource control, another cluster action is in progress, or the cluster or one of its members is still being provisioned"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn stop_service(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;
    // The stop, its status write and its audit run on a task of their own:
    // a client that disconnects after Docker stopped the container must not
    // leave the row saying running, unaudited.
    let service = run_to_completion(
        "stop a service",
        id,
        stop_and_audit(app_state, auth, metadata, id),
    )
    .await?;
    Ok((StatusCode::OK, Json(service)))
}

/// [`stop_service`]'s work: stop the service once the caller may still
/// change it, then audit it.
async fn stop_and_audit(
    app_state: Arc<AppState>,
    auth: temps_auth::AuthContext,
    metadata: RequestMetadata,
    id: i32,
) -> Result<crate::services::ExternalServiceInfo, Problem> {
    match app_state
        .external_service_manager
        .get_service_details(id)
        .await
    {
        Ok(service_details) => {
            // Waits for any other change of the service; the caller's
            // access is checked again once it no longer waits.
            match app_state
                .external_service_manager
                .stop_service_if(service_details.service.id, || {
                    caller_may_still_change(
                        id,
                        &auth,
                        &app_state,
                        temps_auth::Permission::ExternalServicesWrite,
                    )
                })
                .await?
            {
                Ok(service) => {
                    // Create audit log with metadata
                    let audit = ExternalServiceStatusChangedAudit {
                        context: AuditContext {
                            user_id: auth.user_id(),
                            ip_address: Some(metadata.ip_address.clone()),
                            user_agent: metadata.user_agent.clone(),
                        },
                        service_id: service.id,
                        name: service.name.clone(),
                        service_type: service.service_type.to_string(),
                        new_status: "stopped".to_string(),
                    };

                    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                        error!("Failed to create audit log: {}", e);
                    }

                    Ok(service)
                }
                Err(e) => {
                    error!("Failed to stop service: {}", e);
                    match e.to_string().as_str() {
                        "Service not found" => Err(not_found().detail("Service not found").build()),
                        _ => Err(external_service_problem(
                            &e,
                            format!("Failed to stop service: {}", e),
                        )),
                    }
                }
            }
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to get service details: {}", e),
        )),
    }
}

/// Link service to project
#[utoipa::path(
    post,
    path = "/external-services/{id}/projects",
    tag = "External Services",
    request_body = LinkServiceRequest,
    responses(
        (status = 201, description = "Service linked to project successfully", body = ProjectServiceInfo),
        (status = 400, description = "Invalid database provisioning configuration"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Insufficient permission to link this service"),
        (status = 404, description = "Service or project not found"),
        (status = 409, description = "Project already has a database of this type"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn link_service_to_project(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<LinkServiceRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        ExternalServicesWrite,
        request.project_id,
        app_state.project_access_checker
    );
    project_scope_guard!(auth, request.project_id);

    let claim_user_id = if auth.is_deployment_token() {
        super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;
        None
    } else {
        let scope = app_state
            .external_service_manager
            .project_scopes_for_services(&[id])
            .await
            .map_err(|error| match error {
                crate::services::ExternalServiceError::ServiceNotFound { .. } => {
                    not_found().detail("Service not found").build()
                }
                _ => internal_server_error()
                    .detail("Failed to authorize service link")
                    .build(),
            })?
            .into_iter()
            .next()
            .ok_or_else(|| not_found().detail("Service not found").build())?;
        authorize_service_link_source(&auth, &scope, app_state.project_access_checker.as_deref())
            .await?
    };

    crate::services::validate_env_aliases(id, request.project_id, &request.env_aliases).map_err(
        |error| {
            bad_request()
                .title("Invalid Variable Aliases")
                .detail(error.to_string())
                .build()
        },
    )?;

    match app_state
        .external_service_manager
        .link_service_to_project_with_provisioning(
            id,
            request.project_id,
            claim_user_id,
            DatabaseProvisioningConfig {
                mode: request.database_provisioning_mode,
                custom_database_name: request.custom_database_name,
            },
            request.env_aliases.clone(),
        )
        .await
    {
        Ok(info) => {
            let service_name = app_state
                .external_service_manager
                .get_service(id)
                .await
                .map(|service| service.name)
                .unwrap_or_default();
            let audit = ExternalServiceProjectLinkedAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent,
                },
                service_id: id,
                service_name,
                project_id: request.project_id,
                database_provisioning_mode: info.database_provisioning_mode,
                custom_database_name: info.custom_database_name.clone(),
                env_aliases: request.env_aliases.clone(),
            };
            if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
                error!(service_id = id, project_id = request.project_id, error = %error, "failed to audit service link");
            }
            reconcile_application_network(
                app_state.application_network_reconciler.as_ref(),
                request.project_id,
            )
            .await
            .map_err(|error| {
                internal_server_error()
                    .detail(format!(
                        "Service was linked, but application workspace network reconciliation failed closed: {error}"
                    ))
                    .build()
            })?;
            Ok((StatusCode::CREATED, Json(info)))
        }
        Err(e) => match e {
            crate::services::ExternalServiceError::ServiceNotFound { .. }
            | crate::services::ExternalServiceError::ProjectNotFound { .. } => {
                Err(not_found().detail(e.to_string()).build())
            }
            crate::services::ExternalServiceError::ServiceClaimDenied { .. } => Err(forbidden()
                .title("Service Claim Expired")
                .detail("This database has already been claimed by another project")
                .build()),
            crate::services::ExternalServiceError::DuplicateServiceType { .. } => {
                Err(conflict().detail(e.to_string()).build())
            }
            crate::services::ExternalServiceError::InvalidDatabaseProvisioning { .. } => {
                Err(bad_request().detail(e.to_string()).build())
            }
            _ => Err(external_service_problem(
                &e,
                format!("Failed to link service: {}", e),
            )),
        },
    }
}

/// Unlink service from project
#[utoipa::path(
    delete,
    path = "/external-services/{id}/projects/{project_id}",
    tag = "External Services",
    responses(
        (status = 204, description = "Service unlinked from project successfully"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Insufficient permission to unlink this service"),
        (status = 404, description = "Service link not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("project_id" = i32, Path, description = "Project ID")
    )
)]
async fn unlink_service_from_project(
    State(app_state): State<Arc<AppState>>,
    Path((id, project_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        ExternalServicesWrite,
        project_id,
        app_state.project_access_checker
    );
    project_scope_guard!(auth, project_id);

    let user_id = auth.user_id();
    run_to_completion(
        "unlink a service from a project",
        id,
        unlink_and_reconcile(app_state, id, project_id, user_id, metadata),
    )
    .await
}

/// Unlink the service, audit it and take it off the project's networks.
async fn unlink_and_reconcile(
    app_state: Arc<AppState>,
    id: i32,
    project_id: i32,
    user_id: i32,
    metadata: RequestMetadata,
) -> Result<StatusCode, Problem> {
    match app_state
        .external_service_manager
        .unlink_service_from_project(id, project_id)
        .await
    {
        Ok(_) => {
            let service_name = app_state
                .external_service_manager
                .get_service(id)
                .await
                .map(|service| service.name)
                .unwrap_or_default();
            let audit = ExternalServiceProjectUnlinkedAudit {
                context: AuditContext {
                    user_id,
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent,
                },
                service_id: id,
                service_name,
                project_id,
            };
            if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
                error!(service_id = id, project_id, error = %error, "failed to audit service unlink");
            }
            reconcile_application_network(
                app_state.application_network_reconciler.as_ref(),
                project_id,
            )
            .await
            .map_err(|error| {
                internal_server_error()
                    .detail(format!(
                        "Service was unlinked and affected application workspaces were stopped because network revocation could not be confirmed: {error}"
                    ))
                    .build()
            })?;
            Ok(StatusCode::NO_CONTENT)
        }
        Err(e) => match e {
            crate::services::ExternalServiceError::ServiceNotFound { .. }
            | crate::services::ExternalServiceError::ServiceNotLinkedToProject { .. } => {
                Err(not_found().detail(e.to_string()).build())
            }
            _ => Err(external_service_problem(
                &e,
                format!("Failed to unlink service: {}", e),
            )),
        },
    }
}

/// Run `work` on service `service_id` in a task of its own, so it ends even
/// when the request does not wait for it. Revoking access follows a committed
/// change that a retried request could not make again, so a client that
/// disconnects must not cancel it.
async fn run_to_completion<T: Send + 'static>(
    operation: &'static str,
    service_id: i32,
    work: impl std::future::Future<Output = Result<T, Problem>> + Send + 'static,
) -> Result<T, Problem> {
    tokio::spawn(work).await.map_err(|error| {
        error!(service_id, operation, error = %error, "service operation stopped unexpectedly");
        internal_server_error()
            .detail(format!(
                "Could not finish to {operation} (service {service_id}): {error}"
            ))
            .build()
    })?
}

/// Check, once a queued change of service `service_id` no longer waits for
/// the service lock, that the caller may still make it. The request was
/// authorized on what its caller held when it arrived; meanwhile an API key
/// can be disabled, expire or lose its owner, its owner can be demoted, and a
/// signed-in user can be deleted, signed out or demoted. The caller's grant is
/// rebuilt from what holds now (`ApiKeyService::current_grant`, which caps a
/// key by its owner's current role, as every request is), and the change
/// runs only if that grant still holds `required`, in a project the service
/// is linked to. The original context is checked too, after it: it may carry
/// a narrower plugin grant the rebuilt one does not.
pub(super) async fn caller_may_still_change(
    service_id: i32,
    auth: &temps_auth::AuthContext,
    app_state: &AppState,
    required: temps_auth::Permission,
) -> Result<(), Problem> {
    let now = app_state
        .api_key_service
        .current_grant(auth)
        .await
        .map_err(|error| {
            error!(service_id, user_id = ?auth.user_id_opt(), error = %error, "Could not recheck the caller before changing service {service_id}");
            internal_server_error()
                .detail(format!(
                    "Could not confirm the caller may still change service {service_id}; nothing was changed"
                ))
                .build()
        })?;
    let Some(now) = now else {
        return Err(unauthorized()
            .detail(format!(
                "The credential of this request was revoked, expired or lost its user before the change of service {service_id} could run; nothing was changed"
            ))
            .build());
    };
    if !now.has_permission(&required) {
        return Err(forbidden()
            .detail(format!(
                "The caller no longer holds {required} after its role changed, so the change of service {service_id} did not run; nothing was changed"
            ))
            .build());
    }
    super::metrics_handlers::assert_service_permission_for_caller(
        service_id, &now, app_state, required,
    )
    .await?;
    super::metrics_handlers::assert_service_permission_for_caller(
        service_id, auth, app_state, required,
    )
    .await
}

async fn reconcile_application_network(
    reconciler: Option<&Arc<dyn temps_core::ApplicationDataNetworkReconciler>>,
    project_id: i32,
) -> Result<(), String> {
    match reconciler {
        Some(reconciler) => reconciler
            .project_topology_changed(project_id)
            .await
            .map_err(|error| error.to_string()),
        None => Ok(()),
    }
}

/// List projects linked to service
#[utoipa::path(
    get,
    path = "/external-services/{id}/projects",
    tag = "External Services",
    responses(
        (status = 200, description = "List of linked projects", body = Vec<ProjectServiceInfo>),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Insufficient permission to view this service"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        temps_core::PaginationParams,
    )
)]
async fn list_service_projects(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Query(pagination): Query<temps_core::PaginationParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    let (page, page_size) = pagination.normalize();
    let hidden_project_ids = if auth.bypasses_project_membership() {
        Vec::new()
    } else if let Some(checker) = app_state.project_access_checker.as_ref() {
        checker
            .hidden_project_ids(auth.user_id())
            .await
            .map_err(|error| {
                error!(service_id = id, error = %error, "failed to filter service projects");
                internal_server_error()
                    .detail("Failed to filter service projects")
                    .build()
            })?
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    match app_state
        .external_service_manager
        .list_service_projects_paginated(id, page, page_size, &hidden_project_ids)
        .await
    {
        Ok(projects) => Ok((StatusCode::OK, Json(projects))),
        Err(e) => match e {
            crate::services::ExternalServiceError::ServiceNotFound { .. } => {
                Err(not_found().detail("Service not found").build())
            }
            _ => Err(external_service_problem(
                &e,
                format!("Failed to list projects: {}", e),
            )),
        },
    }
}

/// List services linked to a project
#[utoipa::path(
    get,
    path = "/external-services/projects/{project_id}",
    tag = "External Services",
    responses(
        (status = 200, description = "List of services linked to project", body = Vec<ProjectServiceInfo>),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        temps_core::PaginationParams,
    )
)]
async fn list_project_services(
    State(app_state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Query(pagination): Query<temps_core::PaginationParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker);

    let (page, page_size) = pagination.normalize();

    match app_state
        .external_service_manager
        .list_project_services_paginated(project_id, page, page_size)
        .await
    {
        Ok(services) => Ok((StatusCode::OK, Json(services))),
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to list services: {}", e),
        )),
    }
}

/// Get specific environment variable for a service-project pair
#[utoipa::path(
    get,
    path = "/external-services/{id}/projects/{project_id}/environment/{var_name}",
    tag = "External Services",
    responses(
        (status = 200, description = "Environment variable value", body = EnvironmentVariableInfo),
        (status = 400, description = "The service's stored configuration cannot be used to build its variables"),
        (status = 403, description = "Plaintext secret access is not permitted"),
        (status = 404, description = "Service, project, or variable not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("project_id" = i32, Path, description = "Project ID"),
        ("var_name" = String, Path, description = "Environment variable name")
    )
)]
async fn get_service_environment_variable(
    State(app_state): State<Arc<AppState>>,
    Path((id, project_id, var_name)): Path<(i32, i32, String)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    permission_guard!(auth, SecretsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    match app_state
        .external_service_manager
        .get_service_environment_variable(id, project_id, &var_name)
        .await
    {
        Ok(var_info) => {
            let audit = ExternalServiceEnvironmentVariableRevealedAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                service_id: id,
                project_id,
                variable_name: var_name,
            };
            let audit_result = app_state.audit_service.create_audit_log(&audit).await;
            if let Err(error) = &audit_result {
                error!(
                    service_id = id,
                    project_id,
                    error = %error,
                    "Failed to audit service environment-variable reveal"
                );
            }
            require_reveal_audit(
                audit_result,
                "The environment variable could not be revealed because its audit record failed",
            )?;
            Ok((
                StatusCode::OK,
                [(header::CACHE_CONTROL, "no-store")],
                Json(var_info),
            ))
        }
        Err(e @ crate::services::ExternalServiceError::EncryptedVariableAccessDenied { .. }) => {
            Err(forbidden().detail(e.to_string()).build())
        }
        Err(e @ crate::services::ExternalServiceError::EnvironmentVariableNotFound { .. }) => {
            Err(not_found().detail(e.to_string()).build())
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to get environment variable: {e}"),
        )),
    }
}

/// Issue live connection credentials for a service in an environment
///
/// Provisions the per-tenant database if it does not exist yet, then returns
/// the connection variables in plaintext — the same values a deployment gets
/// injected at runtime.
///
/// **This is a POST because it is not a read.** It creates a database as a
/// side effect, and its response is a live credential: a GET would be
/// prefetchable, cacheable, and liable to end up in a proxy access log with
/// the whole connection in the URL's neighbourhood. Nothing about it is safe
/// or idempotent in the HTTP sense.
///
/// Intended for callers that need to *connect* an application to a managed
/// service — the console's own deploy path does this in-process; external
/// plugins reach it here. For inspecting configuration, use the masked bulk
/// read or the single-variable reveal instead.
#[utoipa::path(
    post,
    path = "/external-services/{id}/projects/{project_id}/environments/{environment_id}/runtime-credentials",
    tag = "External Services",
    responses(
        (status = 200, description = "Connection credentials issued", body = RuntimeCredentialsResponse),
        (status = 400, description = "The service type or its stored configuration cannot issue connection credentials"),
        (status = 403, description = "Plaintext secret access is not permitted"),
        (status = 404, description = "Service, project, or environment not found"),
        (status = 409, description = "Service is not linked to the project"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    security(("bearer_auth" = []))
)]
async fn issue_runtime_credentials(
    State(app_state): State<Arc<AppState>>,
    Path((id, project_id, environment_id)): Path<(i32, i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    // Same gate as the single-variable reveal, plus a write permission: this
    // one provisions. A caller that may only read must not be able to create
    // a database by asking for its credentials.
    permission_guard!(auth, ExternalServicesWrite);
    permission_guard!(auth, SecretsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    let variables = app_state
        .external_service_manager
        .get_runtime_env_vars(id, project_id, environment_id)
        .await
        .map_err(runtime_credentials_problem)?;

    let mut variable_names: Vec<String> = variables.keys().cloned().collect();
    variable_names.sort();

    let audit = ExternalServiceRuntimeCredentialsIssuedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_id: id,
        project_id,
        environment_id,
        variable_names,
    };
    let audit_result = app_state.audit_service.create_audit_log(&audit).await;
    if let Err(error) = &audit_result {
        error!(
            service_id = id,
            project_id,
            environment_id,
            error = %error,
            "Failed to audit runtime-credential issuance"
        );
    }
    // No credential leaves the process without a durable record of who got
    // it. Same rule the single-variable reveal applies, and the reason it is
    // a hard failure rather than a warning: an unaudited credential handout
    // is indistinguishable afterwards from one that never happened.
    require_reveal_audit(
        audit_result,
        "The connection credentials could not be issued because the audit record failed",
    )?;

    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(RuntimeCredentialsResponse { variables }),
    ))
}

/// HTTP mapping for credential issuance.
///
/// "Not linked" is a 409 rather than a 404: the service and the project both
/// exist, and the fix is to link them — a 404 would send the caller looking
/// for a missing record.
fn runtime_credentials_problem(e: crate::services::ExternalServiceError) -> Problem {
    use crate::services::ExternalServiceError as E;
    match e {
        E::ServiceNotFound { .. } | E::EnvironmentNotFound { .. } => {
            not_found().detail(e.to_string()).build()
        }
        E::ServiceNotLinkedToProject { .. } => conflict().detail(e.to_string()).build(),
        E::InvalidServiceType { .. } => bad_request().detail(e.to_string()).build(),
        _ => external_service_problem(&e, format!("Failed to issue connection credentials: {e}")),
    }
}

/// Get all environment variables for a service-project pair
///
/// Returns an object mapping each variable name the service provides to the
/// project to `***`: this bulk read never returns values. Read one value
/// through `GET /external-services/{id}/projects/{project_id}/environment/{var_name}`,
/// which is audit-logged and says whether the variable is sensitive.
#[utoipa::path(
    get,
    path = "/external-services/{id}/projects/{project_id}/environment",
    tag = "External Services",
    responses(
        (status = 200, description = "Map of variable name to its masked value (`***`)", body = HashMap<String, String>, example = json!({"POSTGRES_HOST": "***", "POSTGRES_PASSWORD": "***"})),
        (status = 400, description = "The service's stored configuration cannot be used to build its variables"),
        (status = 404, description = "Service or project not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("project_id" = i32, Path, description = "Project ID")
    )
)]
async fn get_service_environment_variables(
    State(app_state): State<Arc<AppState>>,
    Path((id, project_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    let options = EnvironmentVariableOptions {
        include_docker: false,
        include_runtime: false,
        // Bulk reads are always masked. Plaintext is available only through
        // the audited single-variable reveal endpoint.
        mask_sensitive: true,
        names_only: false,
    };

    match app_state
        .external_service_manager
        .get_environment_variables(id, Some(project_id), None, options)
        .await
    {
        Ok(response) => Ok((StatusCode::OK, Json(response.variables))),
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to get environment variables: {}", e),
        )),
    }
}

/// Get all environment variables for all services linked to a project
#[utoipa::path(
    get,
    path = "/external-services/projects/{project_id}/environment",
    tag = "External Services",
    responses(
        (status = 200, description = "Map of service IDs to their environment variables", body = HashMap<i32, HashMap<String, String>>),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID")
    )
)]
async fn get_project_service_environment_variables(
    State(app_state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker);

    match app_state
        .external_service_manager
        .get_project_service_environment_variables(project_id)
        .await
    {
        Ok(mut variables) => {
            for service_variables in variables.values_mut() {
                crate::services::ExternalServiceManager::mask_environment_variable_values(
                    service_variables,
                );
            }
            Ok((StatusCode::OK, Json(variables)))
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to get environment variables: {}", e),
        )),
    }
}

/// Get external service details by slug
#[utoipa::path(
    get,
    path = "/external-services/by-slug/{slug}",
    tag = "External Services",
    responses(
        (status = 200, description = "External service details", body = ExternalServiceDetails),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("slug" = String, Path, description = "External service slug")
    )
)]
async fn get_service_by_slug(
    State(app_state): State<Arc<AppState>>,
    Path(slug): Path<String>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    // No project_id/service-id to scope against here; a deployment token has no
    // business resolving services by global slug. Require user/API-key auth.
    deny_deployment_token!(auth);
    let service = match app_state
        .external_service_manager
        .get_service_by_slug(&slug)
        .await
    {
        Ok(service) => service,
        Err(e) => {
            return Err(not_found()
                .detail(format!("Service not found: {}", e))
                .build());
        }
    };
    // .ok_or_else(|| (StatusCode::NOT_FOUND, Json("Service not found")).into_response());
    match app_state
        .external_service_manager
        .get_service_details_by_slug(service)
        .await
    {
        Ok(service) => Ok((StatusCode::OK, Json(service))),
        Err(e) => match e.to_string().as_str() {
            "Service not found" => Err(not_found().detail("Service not found").build()),
            _ => Err(external_service_problem(
                &e,
                format!("Failed to get service: {}", e),
            )),
        },
    }
}

/// Get environment variable names preview (safe - no sensitive values)
#[utoipa::path(
    get,
    path = "/external-services/{id}/preview-environment-names",
    tag = "External Services",
    responses(
        (status = 200, description = "List of environment variable names that would be provided", body = Vec<String>),
        (status = 400, description = "The service's stored configuration cannot be used to build its variables"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn get_service_preview_environment_variable_names(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    match app_state
        .external_service_manager
        .get_service_preview_environment_variable_names(id)
        .await
    {
        Ok(variable_names) => Ok((StatusCode::OK, Json(variable_names))),
        Err(e) => match e.to_string().as_str() {
            "Service not found" => Err(not_found().detail("Service not found").build()),
            _ => Err(external_service_problem(
                &e,
                format!("Failed to get preview environment variable names: {}", e),
            )),
        },
    }
}

/// Get environment variables preview with masked sensitive values
#[utoipa::path(
    get,
    path = "/external-services/{id}/preview-environment-masked",
    tag = "External Services",
    responses(
        (status = 200, description = "Preview of environment variables with sensitive values masked as ***", body = HashMap<String, String>),
        (status = 400, description = "The service's stored configuration cannot be used to build its variables"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn get_service_preview_environment_variables_masked(
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    let options = EnvironmentVariableOptions {
        include_docker: false,
        include_runtime: false,
        mask_sensitive: true,
        names_only: false,
    };

    match app_state
        .external_service_manager
        .get_environment_variables(id, None, None, options)
        .await
    {
        Ok(response) => Ok((StatusCode::OK, Json(response.variables))),
        Err(e) => match e.to_string().as_str() {
            "Service not found" => Err(not_found().detail("Service not found").build()),
            _ => Err(external_service_problem(
                &e,
                format!("Failed to get preview environment variables: {}", e),
            )),
        },
    }
}

/// Reveal a service's basic environment variables in plaintext, before it is
/// linked to any project. Used by the new-project wizard to fill a detected
/// variable (e.g. `DATABASE_URL`) from a service the user just picked or
/// created — every successful reveal is recorded, matching the audited
/// single-variable reveal used once a service is project-linked.
#[utoipa::path(
    get,
    path = "/external-services/{id}/environment",
    tag = "External Services",
    responses(
        (status = 200, description = "Service environment variables in plaintext", body = HashMap<String, String>),
        (status = 400, description = "The service's stored configuration cannot be used to build its variables"),
        (status = 403, description = "Caller cannot access a project linked to this service"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn reveal_service_environment_variables(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    permission_guard!(auth, SecretsRead);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::SecretsRead,
    )
    .await?;
    require_service_parameter_project_access(&auth, &app_state, id).await?;

    let options = EnvironmentVariableOptions {
        include_docker: false,
        include_runtime: false,
        mask_sensitive: false,
        names_only: false,
    };

    let response = match app_state
        .external_service_manager
        .get_environment_variables(id, None, None, options)
        .await
    {
        Ok(response) => response,
        Err(e) => {
            return match e.to_string().as_str() {
                "Service not found" => Err(not_found().detail("Service not found").build()),
                _ => Err(external_service_problem(
                    &e,
                    format!("Failed to get environment variables: {}", e),
                )),
            }
        }
    };

    let audit = ExternalServiceEnvironmentVariablesRevealedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_id: id,
    };
    let audit_result = app_state.audit_service.create_audit_log(&audit).await;
    if let Err(error) = &audit_result {
        error!(service_id = id, error = %error, "Failed to audit service environment variables reveal");
    }
    require_reveal_audit(
        audit_result,
        "The environment variables could not be revealed because their audit record failed",
    )?;

    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(response.variables),
    ))
}

// ---------------------------------------------------------------------------
// Container runtime + stats + resource limits.
//
// These three endpoints exist so operators can:
//   - see why a database is restarting (RestartCount, OOMKilled),
//   - watch live CPU/memory pressure,
//   - opt in to hard cgroup limits (with the OOM warning surfaced in the UI).
// They are intentionally read-mostly: PATCH .../resources only updates the
// stored config; new caps take effect on the next container recreate.
// ---------------------------------------------------------------------------

/// Inspect a service's container(s): status, restart count, OOM-killed flag,
/// exit code, and the cgroup limits actually applied.
#[utoipa::path(
    get,
    path = "/external-services/{id}/runtime",
    tag = "External Services",
    responses(
        (status = 200, description = "Container runtime snapshot", body = crate::services::ServiceRuntimeReport),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn get_service_runtime(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    match app_state
        .external_service_manager
        .get_service_runtime(id)
        .await
    {
        Ok(report) => Ok((StatusCode::OK, Json(report))),
        Err(crate::services::ExternalServiceError::ServiceNotFound { .. }) => {
            Err(not_found().detail("Service not found").build())
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to load service runtime: {}", e),
        )),
    }
}

/// Sample current CPU/memory usage from each of a service's containers.
/// One-shot sample, no streaming. Cheap to call (single Docker round-trip
/// per member) so the UI can poll on a 5–10s interval.
#[utoipa::path(
    get,
    path = "/external-services/{id}/stats",
    tag = "External Services",
    responses(
        (status = 200, description = "Container stats snapshot", body = crate::services::ServiceStatsReport),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn get_service_stats(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    match app_state
        .external_service_manager
        .get_service_stats(id)
        .await
    {
        Ok(report) => Ok((StatusCode::OK, Json(report))),
        Err(crate::services::ExternalServiceError::ServiceNotFound { .. }) => {
            Err(not_found().detail("Service not found").build())
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to load service stats: {}", e),
        )),
    }
}

/// Update a service's resource limits (memory, CPU caps).
///
/// Persists the new caps to the encrypted config AND live-applies them
/// via Docker's update API. Memory and CPU can be hot-changed without a
/// restart on running containers; stopped containers also accept the
/// update and pick up the new caps on next start.
///
/// Pass `null` (or omit) any field to leave it unlimited. A request where
/// every field is `null` removes any existing limits.
///
/// The response includes a per-container `applied[]` list so the caller
/// can tell which members got the update and which were skipped (e.g.,
/// container not yet created, or `docker update` rejected because the
/// new memory cap is below current usage).
#[utoipa::path(
    patch,
    path = "/external-services/{id}/resources",
    tag = "External Services",
    request_body = crate::externalsvc::ServiceResourceLimits,
    responses(
        (status = 200, description = "Updated resource limits", body = crate::services::ResourceLimitsUpdateResponse),
        (status = 400, description = "Invalid resource limits"),
        (status = 404, description = "Service not found"),
        (status = 409, description = "A major upgrade is in progress"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "External service ID")
    )
)]
async fn update_service_resources(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<crate::externalsvc::ServiceResourceLimits>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;

    // A shared-memory change replaces the container under the guard and
    // records the new limits: a client that disconnects mid-replacement must
    // not cut that short (the rollback would run while the saved limits
    // stay), and the outcome must still be audited.
    let response = run_to_completion(
        "update resource limits",
        id,
        update_resources_and_audit(app_state, auth, metadata, id, request),
    )
    .await?;
    Ok((StatusCode::OK, Json(response)))
}

/// [`update_service_resources`]'s work: apply the limits and audit them.
async fn update_resources_and_audit(
    app_state: Arc<AppState>,
    auth: temps_auth::AuthContext,
    metadata: RequestMetadata,
    id: i32,
    request: crate::externalsvc::ServiceResourceLimits,
) -> Result<crate::services::ResourceLimitsUpdateResponse, Problem> {
    // The change waits for any update, upgrade or start of the service, and
    // may replace its container (a shared-memory change): the caller's
    // access is checked again once it no longer waits.
    match app_state
        .external_service_manager
        .update_service_resource_limits_if(id, request, || {
            caller_may_still_change(
                id,
                &auth,
                &app_state,
                temps_auth::Permission::ExternalServicesWrite,
            )
        })
        .await?
    {
        Ok(response) => {
            // Look up the service for context fields the audit log needs.
            // If this fails, log but don't fail the response — the limits
            // are already saved.
            if let Ok(service) = app_state.external_service_manager.get_service(id).await {
                let audit = ExternalServiceUpdatedAudit {
                    context: AuditContext {
                        user_id: auth.user_id(),
                        ip_address: Some(metadata.ip_address.clone()),
                        user_agent: metadata.user_agent.clone(),
                    },
                    service_id: service.id,
                    name: service.name.clone(),
                    service_type: service.service_type.clone(),
                    updated_parameter_names: vec![
                        "cpu_shares".to_string(),
                        "memory_mb".to_string(),
                        "memory_swap_mb".to_string(),
                        "nano_cpus".to_string(),
                    ],
                    env_override_names: Vec::new(),
                    env_overrides_cleared: false,
                    not_applied: None,
                };
                if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                    error!("Failed to create audit log for resource update: {}", e);
                }
            }

            Ok(response)
        }
        Err(crate::services::ExternalServiceError::ServiceNotFound { .. }) => {
            Err(not_found().detail("Service not found").build())
        }
        Err(crate::services::ExternalServiceError::ParameterValidationFailed {
            reason, ..
        }) => Err(bad_request().detail(reason).build()),
        Err(e @ crate::services::ExternalServiceError::UpgradeInProgress { .. }) => {
            Err(conflict().detail(e.to_string()).build())
        }
        Err(e) => Err(external_service_problem(
            &e,
            format!("Failed to update resource limits: {}", e),
        )),
    }
}

/// A managed service's container log ingestion budget.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ServiceLogIngestionResponse {
    pub service_id: i32,
    /// Lines/s per container; absent/null = platform default, 0 = unlimited.
    pub log_ingest_lines_per_sec: Option<i32>,
    /// KiB/s per container; absent/null = platform default, 0 = unlimited.
    pub log_ingest_kib_per_sec: Option<i32>,
}

impl ServiceLogIngestionResponse {
    fn new(service_id: i32, settings: crate::services::ServiceLogIngestion) -> Self {
        Self {
            service_id,
            log_ingest_lines_per_sec: settings.log_ingest_lines_per_sec,
            log_ingest_kib_per_sec: settings.log_ingest_kib_per_sec,
        }
    }
}

fn log_ingestion_problem(error: crate::services::ExternalServiceError) -> Problem {
    match error {
        crate::services::ExternalServiceError::ServiceNotFound { .. } => not_found()
            .title("Service Not Found")
            .detail(error.to_string())
            .build(),
        crate::services::ExternalServiceError::ParameterValidationFailed { .. } => bad_request()
            .title("Invalid Log Ingestion Budget")
            .detail(error.to_string())
            .build(),
        other => external_service_problem(
            &other,
            format!("Failed to update log ingestion budget: {}", other),
        ),
    }
}

/// Get this service's own container log ingestion budget.
///
/// Both fields null means the service uses the platform budget from
/// Settings → Monitoring → Container log ingestion.
#[utoipa::path(
    get,
    path = "/external-services/{id}/log-ingestion",
    tag = "External Services",
    responses(
        (status = 200, description = "Current override", body = ServiceLogIngestionResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(("id" = i32, Path, description = "External service ID")),
    security(("bearer_auth" = []))
)]
async fn get_service_log_ingestion(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;

    let settings = app_state
        .external_service_manager
        .get_log_ingestion(id)
        .await
        .map_err(log_ingestion_problem)?;
    Ok(Json(ServiceLogIngestionResponse::new(id, settings)))
}

/// Replace this service's container log ingestion budget.
///
/// Send null for a field to return to the platform default, 0 to lift the
/// limit. Applied to running containers within a minute; nothing restarts.
#[utoipa::path(
    put,
    path = "/external-services/{id}/log-ingestion",
    tag = "External Services",
    request_body = crate::services::ServiceLogIngestion,
    responses(
        (status = 200, description = "Override saved", body = ServiceLogIngestionResponse),
        (status = 400, description = "Value out of range"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error")
    ),
    params(("id" = i32, Path, description = "External service ID")),
    security(("bearer_auth" = []))
)]
async fn update_service_log_ingestion(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<crate::services::ServiceLogIngestion>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // Membership of a linked project is not enough to change its budget: the
    // caller's role in that project must grant the write as well.
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;

    let update = app_state
        .external_service_manager
        .set_log_ingestion(id, request)
        .await
        .map_err(log_ingestion_problem)?;

    let audit = ExternalServiceLogIngestionUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_id: update.service_id,
        service_name: update.service_name.clone(),
        previous_lines_per_sec: update.previous.log_ingest_lines_per_sec,
        previous_kib_per_sec: update.previous.log_ingest_kib_per_sec,
        lines_per_sec: update.current.log_ingest_lines_per_sec,
        kib_per_sec: update.current.log_ingest_kib_per_sec,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for log ingestion update on service {}: {}",
            id, e
        );
    }

    Ok(Json(ServiceLogIngestionResponse::new(id, update.current)))
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_service_types,
        get_providers_metadata,
        get_provider_metadata,
        get_service_type_parameters,
        list_services,
        get_service,
        reveal_service_parameter,
        create_service,
        list_available_containers,
        import_external_service,
        update_service,
        upgrade_service,
        migrate_s3_service,
        delete_service,
        start_service,
        stop_service,
        retry_cluster,
        add_cluster_member,
        get_cluster_member,
        remove_cluster_member,
        promote_cluster_member,
        link_service_to_project,
        unlink_service_from_project,
        list_service_projects,
        list_project_services,
        get_service_environment_variable,
        issue_runtime_credentials,
        get_service_environment_variables,
        get_project_service_environment_variables,
        get_service_preview_environment_variable_names,
        get_service_preview_environment_variables_masked,
        reveal_service_environment_variables,
        get_service_by_slug,
        get_service_health_status,
        trigger_service_health_check,
        get_postgres_wal_health,
        repoint_continuous_archive_source,
        list_service_health_statuses,
        get_cluster_health,
        get_service_runtime,
        get_service_stats,
        update_service_resources,
        get_service_log_ingestion,
        update_service_log_ingestion,
        super::query_handlers::check_explorer_support,
        super::query_handlers::list_root_containers,
        super::query_handlers::list_containers_at_path,
        super::query_handlers::get_container_info,
        super::query_handlers::list_entities,
        super::query_handlers::get_entity_info,
        super::query_handlers::query_data,
        super::query_handlers::read_entity_rows,
        super::query_handlers::download_object,
        super::metrics_handlers::get_service_metrics_range,
        super::metrics_handlers::get_service_metrics_latest,
        super::metrics_handlers::get_service_metrics_status,
        super::metrics_handlers::get_service_metrics_by_database,
        super::metrics_handlers::list_service_alert_rules,
        super::metrics_handlers::create_service_alert_rule,
        super::metrics_handlers::update_service_alert_rule,
        super::metrics_handlers::delete_service_alert_rule,
        super::metrics_handlers::toggle_service_metrics,
        super::metrics_handlers::get_deployment_metrics_range,
        super::metrics_handlers::get_deployment_metrics_latest,
        super::metrics_handlers::toggle_deployment_metrics,
        super::metrics_handlers::get_node_metrics_range,
        super::metrics_handlers::get_node_metrics_latest,
        super::metrics_handlers::get_node_disk_health,
        super::metrics_handlers::get_cluster_metrics_range,
        super::metrics_handlers::get_cluster_metrics_latest,
        super::metrics_handlers::get_node_metrics_reporting,
        super::metrics_handlers::list_node_alert_rules,
        super::metrics_handlers::get_node_alert_rule,
        super::metrics_handlers::create_node_alert_rule,
        super::metrics_handlers::update_node_alert_rule,
        super::metrics_handlers::delete_node_alert_rule,
    ),
    components(schemas(
        ServiceTypeInfo,
        ServiceTypeRoute,
        ServiceParameter,
        ProviderMetadata,
        ExternalServiceDetails,
        ExternalServiceInfo,
        crate::readiness::ServiceReadiness,
        crate::readiness::ReadinessPhase,
        crate::readiness::InitializationFailure,
        crate::readiness::InitializationFailureKind,
        crate::readiness::ReadinessNextAction,
        CreateExternalServiceRequest,
        UpdateExternalServiceRequest,
        UpgradeExternalServiceRequest,
        MigrateS3ServiceRequest,
        crate::services::S3MigrationReport,
        RepointContinuousArchiveSourceRequest,
        ContinuousArchiveSourceResponse,
        RetryClusterRequest,
        AddClusterMemberRequest,
        ServiceMemberInfo,
        ImportExternalServiceRequest,
        AvailableContainerInfo,
        LinkServiceRequest,
        ProjectServiceInfo,
        EnvironmentVariableInfo,
        SensitiveValueResponse,
        ServiceHealthResponse,
        ServiceDownAlertResponse,
        HealthCheckEntryResponse,
        ServiceHealthStatusBatchResponse,
        ServiceHealthStatusEntryResponse,
        ClusterHealthReportResponse,
        ClusterMemberHealthResponse,
        crate::services::SwitchoverStatus,
        crate::services::SwitchoverPhase,
        crate::services::FencedMemberStatus,
        super::types::ClusterProtectionResponse,
        crate::services::ClusterProtectionState,
        crate::externalsvc::ServiceResourceLimits,
        crate::externalsvc::postgres_wal_health::PostgresWalHealth,
        crate::externalsvc::postgres_wal_health::ArchiveMode,
        crate::externalsvc::postgres_wal_health::StaleSlot,
        crate::externalsvc::postgres_wal_health::WalWarning,
        crate::externalsvc::postgres_wal_health::WalWarningSeverity,
        crate::services::ContainerRuntimeInfo,
        crate::services::ServiceRuntimeReport,
        crate::services::ContainerStatsSample,
        crate::services::ServiceStatsReport,
        crate::services::ResourceLimitApplyResult,
        crate::services::ResourceLimitsUpdateResponse,
        crate::services::ServiceLogIngestion,
        ServiceLogIngestionResponse,
        super::query_handlers::ExplorerSupportResponse,
        super::query_handlers::ContainerResponse,
        super::query_handlers::EntityResponse,
        super::query_handlers::PaginatedEntitiesResponse,
        super::query_handlers::ListEntitiesQuery,
        super::query_handlers::EntityInfoResponse,
        super::query_handlers::FieldResponse,
        super::query_handlers::QueryDataRequest,
        super::query_handlers::QueryDataResponse,
        super::query_handlers::ReadRowsQuery,
        super::metrics_handlers::MetricDataPoint,
        super::metrics_handlers::MetricsRangeQuery,
        super::metrics_handlers::ClusterMetricsRangeQuery,
        super::metrics_handlers::ClusterMetricsLatestQuery,
        super::metrics_handlers::NodeMetricsReportingStatus,
        super::metrics_handlers::MetricsStatusResponse,
        super::metrics_handlers::DatabaseMetricsRow,
        super::metrics_handlers::DatabaseMetricsResponse,
        super::metrics_handlers::NodeDiskHealthResponse,
        super::metrics_handlers::RaidArrayHealth,
        super::metrics_handlers::DriveHealthRow,
        super::metrics_handlers::AlertRuleResponse,
        super::metrics_handlers::CreateAlertRuleRequest,
        super::metrics_handlers::UpdateAlertRuleRequest,
        super::metrics_handlers::CreateNodeAlertRuleRequest,
        super::metrics_handlers::ToggleServiceMetricsRequest,
        super::metrics_handlers::ToggleDeploymentMetricsRequest,
    )),
    info(
        title = "External Services API",
        description = "API endpoints for managing external service integrations. \
        Handles configuration, authentication, and interaction with third-party services. \
        Includes query capabilities for browsing and querying data from external services.",
        version = "1.0.0"
    ),
    tags(
        (name = "External Services", description = "External service integration endpoints"),
        (name = "External Services - Query", description = "Data querying and exploration endpoints"),
        (name = "Metrics", description = "Time-series metrics and alert rule endpoints")
    )
)]
pub struct ExternalServiceApiDoc;

#[cfg(test)]
mod tests {
    /// The bulk environment read returns a name-to-value map; the published
    /// schema used to declare an array of `{name, sensitive, value}`, so
    /// clients generated from it failed to decode the response.
    #[test]
    fn service_environment_response_is_declared_as_a_map() {
        use utoipa::OpenApi;
        let doc = serde_json::to_value(ExternalServiceApiDoc::openapi()).expect("doc serializes");
        let schema = &doc["paths"]["/external-services/{id}/projects/{project_id}/environment"]
            ["get"]["responses"]["200"]["content"]["application/json"]["schema"];
        assert_eq!(schema["type"], "object", "{schema}");
        assert_eq!(schema["additionalProperties"]["type"], "string", "{schema}");
    }

    use super::super::metrics_handlers::require_access_to_any_linked_project;
    use super::*;
    use axum::response::IntoResponse;
    use sea_orm::MockDatabase;
    use std::sync::Mutex;
    use temps_entities::{external_services, project_services};

    /// CodeRabbit on #2287: a deletion on an offline node (including the
    /// rollback of a failed create) audits what it left there: the orphaned
    /// containers and the projects whose credentials were not revoked. A
    /// clean deletion audits neither field.
    #[test]
    fn a_deletion_audit_names_what_an_offline_node_kept() {
        let context = AuditContext {
            user_id: 1,
            ip_address: None,
            user_agent: "test".to_string(),
        };
        let deletion = crate::services::ServiceDeletion {
            orphaned_containers: vec![crate::services::OrphanedServiceContainer {
                node_id: 4,
                node_name: "worker-4".to_string(),
                container_name: "s3-assets".to_string(),
                legacy_container_name: None,
            }],
            unrevoked_credential_project_ids: vec![3],
        };
        let audit = service_deleted_audit(
            context.clone(),
            11,
            "assets".to_string(),
            "s3".to_string(),
            &deletion,
            Some("could not link it to project 3".to_string()),
        );
        let json = serde_json::to_value(&audit).expect("audit serializes");
        assert_eq!(
            json["orphaned_containers"][0],
            "'s3-assets' on node 'worker-4' (id 4)"
        );
        assert_eq!(json["unrevoked_credential_project_ids"][0], 3);
        assert_eq!(json["rollback_reason"], "could not link it to project 3");

        let clean = service_deleted_audit(
            context,
            11,
            "assets".to_string(),
            "s3".to_string(),
            &crate::services::ServiceDeletion::default(),
            None,
        );
        let json = serde_json::to_value(&clean).expect("audit serializes");
        for field in [
            "orphaned_containers",
            "unrevoked_credential_project_ids",
            "rollback_reason",
        ] {
            assert!(json.get(field).is_none(), "{field} omitted: {json}");
        }
    }

    /// A password the assistant passes in `parameters` is one the model typed;
    /// it is refused by name, without the value, and Temps generates it.
    #[test]
    fn assistant_supplied_service_credentials_are_refused_by_name() {
        let parameters = HashMap::from([
            ("password".to_string(), serde_json::json!("typed-in-chat")),
            ("database".to_string(), serde_json::json!("app")),
        ]);
        let problem = refuse_assistant_supplied_secrets(&parameters)
            .expect_err("a supplied password is refused");
        assert_eq!(problem.status_code, axum::http::StatusCode::BAD_REQUEST);
        let body = serde_json::to_string(&problem.body).expect("problem body serializes");
        assert!(body.contains("password"), "{body}");
        assert!(!body.contains("typed-in-chat"), "{body}");
        let without = HashMap::from([("database".to_string(), serde_json::json!("app"))]);
        assert!(refuse_assistant_supplied_secrets(&without).is_ok());
    }

    /// These handlers reach an engine call whose bad-input or unsupported
    /// error `external_service_problem` answers with a 400.
    #[test]
    fn handlers_that_can_answer_an_engine_400_declare_it() {
        let spec = serde_json::to_value(<ExternalServiceApiDoc as OpenApi>::openapi())
            .expect("the API document serializes");
        for (method, path) in [
            ("post", "/external-services/{id}/start"),
            ("post", "/external-services/{id}/stop"),
            (
                "get",
                "/external-services/{id}/projects/{project_id}/environment/{var_name}",
            ),
            (
                "get",
                "/external-services/{id}/projects/{project_id}/environment",
            ),
            ("get", "/external-services/{id}/preview-environment-names"),
            ("get", "/external-services/{id}/preview-environment-masked"),
            ("get", "/external-services/{id}/environment"),
            (
                "post",
                "/external-services/{id}/projects/{project_id}/environments/{environment_id}/runtime-credentials",
            ),
        ] {
            let responses = &spec["paths"][path][method]["responses"];
            assert!(
                responses.is_object(),
                "{method} {path} is not in the API document"
            );
            assert!(
                responses.get("400").is_some(),
                "{method} {path} does not declare a 400"
            );
        }
    }

    #[test]
    fn a_missing_project_or_service_is_a_404_whatever_the_caller_was_doing() {
        use crate::services::ExternalServiceError as E;
        for error in [
            E::ProjectNotFound { id: 999 },
            E::ServiceNotFound { id: 999 },
            E::ServiceNotFoundByName {
                name: "999".to_string(),
            },
            E::ServiceNotFoundBySlug {
                slug: "999".to_string(),
            },
        ] {
            let problem = external_service_problem(&error, "Failed to list services".to_string());
            assert_eq!(problem.status_code, StatusCode::NOT_FOUND, "{error}");
            let body = serde_json::to_string(&problem.body).unwrap();
            assert!(body.contains("999"), "{body}");
        }
    }

    #[derive(Clone, Default)]
    struct RecordingAuditLogger {
        operations: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .push(operation.operation_type());
            Ok(())
        }
    }

    struct TestProjectAccessChecker {
        allowed_project_ids: Vec<i32>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for TestProjectAccessChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            if self.fail {
                return Err("project access database unavailable".into());
            }
            Ok(self.allowed_project_ids.contains(&project_id))
        }
    }

    struct NarrowedServiceAccessChecker;

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for NarrowedServiceAccessChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(matches!(project_id, 7 | 99))
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(Some(vec![if project_id == 7 {
                temps_auth::Permission::ExternalServicesWrite.to_string()
            } else {
                temps_auth::Permission::ExternalServicesRead.to_string()
            }]))
        }
    }

    struct RecordingNetworkReconciler {
        project_ids: Mutex<Vec<i32>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl temps_core::ApplicationDataNetworkReconciler for RecordingNetworkReconciler {
        async fn project_topology_changed(
            &self,
            project_id: i32,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            self.project_ids
                .lock()
                .expect("network reconciler mutex should not be poisoned")
                .push(project_id);
            if self.fail {
                Err("application data network unavailable".into())
            } else {
                Ok(())
            }
        }
    }

    /// A delete that unlinked several projects reconciles every one of them,
    /// even when an earlier one fails: the service is already gone, so a
    /// retried delete could never reach a project skipped here.
    #[tokio::test]
    async fn a_failed_reconciliation_still_reconciles_every_other_unlinked_project() {
        let recorder = Arc::new(RecordingNetworkReconciler {
            project_ids: Mutex::new(Vec::new()),
            fail: true,
        });
        let reconciler: Arc<dyn temps_core::ApplicationDataNetworkReconciler> = recorder.clone();

        let problem = super::reconcile_unlinked_projects(Some(&reconciler), 7, &[99, 100])
            .await
            .expect_err("a failed reconciliation is reported");

        assert_eq!(
            *recorder.project_ids.lock().unwrap(),
            vec![99, 100],
            "the second project is reconciled after the first failed"
        );
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("project 99") && detail.contains("project 100"),
            "{detail}"
        );
    }

    /// An unlink revokes network access after its change is committed, and a
    /// retry answers 404, so a client that disconnects must not cancel it.
    #[tokio::test]
    async fn a_revocation_ends_although_its_request_went_away() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        let request = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            super::run_to_completion("unlink a service from a project", 7, async move {
                let _ = released.await;
                let _ = done.send(());
                Ok(())
            }),
        )
        .await;
        assert!(request.is_err(), "the request gives up first");

        release.send(()).expect("the work still waits");
        tokio::time::timeout(std::time::Duration::from_secs(5), finished)
            .await
            .expect("the work ends without its request")
            .expect("the work was not cancelled");
    }

    #[tokio::test]
    async fn work_that_panics_is_a_500_naming_the_service() {
        let problem =
            super::run_to_completion::<()>("delete a service", 7, async { panic!("boom") })
                .await
                .expect_err("reported");
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("delete a service") && detail.contains('7'),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn service_topology_change_reconciles_application_data_network() {
        let recorder = Arc::new(RecordingNetworkReconciler {
            project_ids: Mutex::new(Vec::new()),
            fail: false,
        });
        let reconciler: Arc<dyn temps_core::ApplicationDataNetworkReconciler> = recorder.clone();

        reconcile_application_network(Some(&reconciler), 17)
            .await
            .expect("network reconciliation should succeed");

        assert_eq!(
            recorder
                .project_ids
                .lock()
                .expect("network reconciler mutex should not be poisoned")
                .as_slice(),
            [17]
        );
    }

    #[tokio::test]
    async fn service_topology_change_propagates_network_failure() {
        let reconciler: Arc<dyn temps_core::ApplicationDataNetworkReconciler> =
            Arc::new(RecordingNetworkReconciler {
                project_ids: Mutex::new(Vec::new()),
                fail: true,
            });

        let error = reconcile_application_network(Some(&reconciler), 17)
            .await
            .expect_err("network failure must fail the service-link request");

        assert!(error.contains("application data network unavailable"));
    }

    #[test]
    fn service_link_errors_keep_not_found_and_duplicate_types_actionable() {
        let missing =
            service_link_problem(crate::services::ExternalServiceError::ProjectNotFound { id: 17 });
        assert_eq!(missing.into_response().status(), StatusCode::NOT_FOUND);

        let duplicate = service_link_problem(
            crate::services::ExternalServiceError::DuplicateServiceType {
                project_id: 17,
                service_type: "postgres".to_string(),
            },
        );
        assert_eq!(duplicate.into_response().status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn linking_service_requires_write_access_to_an_existing_service_project() {
        let now = chrono::Utc::now();
        let service = external_services::Model {
            id: 17,
            name: "tenant-database".to_string(),
            service_type: "postgres".to_string(),
            version: Some("18".to_string()),
            status: "running".to_string(),
            created_at: now,
            updated_at: now,
            slug: Some("tenant-database".to_string()),
            config: None,
            node_id: None,
            topology: "standalone".to_string(),
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: false,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: Some(1),
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            workload_mode: Default::default(),
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            healthcheck_interval_secs: None,
            healthcheck_start_interval_secs: None,
            healthcheck_start_period_secs: None,
            healthcheck_timeout_secs: None,
            healthcheck_retries: None,
            claim_token: None,
            claim_heartbeat_at: None,
        };
        let linked_service = project_services::Model {
            id: 1,
            database_provisioning_mode: "project_environment".to_string(),
            custom_database_name: None,
            env_aliases: serde_json::json!({}),
            project_id: 99,
            service_id: 17,
            created_at: now,
            updated_at: now,
        };
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![service]])
                .append_query_results([vec![linked_service]])
                .into_connection(),
        );
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "service-link-authorization-test",
        ));
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .expect("Docker client configuration should be available"),
        );
        let manager = Arc::new(crate::services::ExternalServiceManager::new(
            db.clone(),
            encryption_service,
            docker,
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        ));
        let network_reconciler = Arc::new(RecordingNetworkReconciler {
            project_ids: Mutex::new(Vec::new()),
            fail: false,
        });
        let state = Arc::new(AppState {
            external_service_manager: manager.clone(),
            data_import_service: crate::handlers::types::test_support::data_import_service(
                manager.clone(),
                db.clone(),
            ),
            sensitive_action_authorizer:
                crate::handlers::types::test_support::allow_sensitive_actions(),
            audit_service: Arc::new(RecordingAuditLogger::default()),
            query_service: Arc::new(crate::QueryService::new(manager)),
            health_monitor: None,
            metrics_store: None,
            worker_metrics_status: None,
            db: db.clone(),
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(db)),
            config_service: None,
            telemetry: Arc::new(temps_core::NoopTelemetryReporter),
            project_access_checker: Some(Arc::new(NarrowedServiceAccessChecker)),
            application_network_reconciler: Some(network_reconciler.clone()),
            notification_service: Arc::new(crate::handlers::types::StaticNotificationService {
                destinations: Some(0),
            }),
        });

        let result = link_service_to_project(
            State(state),
            Path(17),
            RequireAuth(test_auth_context_with_role(temps_auth::Role::User)),
            Extension(test_request_metadata()),
            Json(LinkServiceRequest {
                project_id: 7,
                database_provisioning_mode: Default::default(),
                custom_database_name: None,
                env_aliases: Default::default(),
            }),
        )
        .await;
        let error = match result {
            Ok(_) => panic!("a service from a read-only project must not be linked"),
            Err(error) => error,
        };

        assert_eq!(error.into_response().status(), StatusCode::FORBIDDEN);
        assert!(network_reconciler
            .project_ids
            .lock()
            .expect("network reconciler mutex should not be poisoned")
            .is_empty());
    }

    /// The service's linked project grants this member only
    /// #2454: an edited port the container could not take is saved before
    /// `init` refuses it, so the 409 update is still audited as an update;
    /// a failure that saved nothing is not.
    #[tokio::test]
    async fn a_saved_but_unapplied_update_is_audited() {
        let now = chrono::Utc::now();
        let service = external_services::Model {
            id: 17,
            name: "orders".to_string(),
            service_type: "postgres".to_string(),
            version: Some("18".to_string()),
            status: "running".to_string(),
            created_at: now,
            updated_at: now,
            slug: Some("orders".to_string()),
            config: None,
            node_id: None,
            topology: "standalone".to_string(),
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: false,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: Some(1),
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            healthcheck_interval_secs: None,
            healthcheck_start_interval_secs: None,
            healthcheck_start_period_secs: None,
            healthcheck_timeout_secs: None,
            healthcheck_retries: None,
            claim_token: None,
            claim_heartbeat_at: None,
            workload_mode: Default::default(),
        };
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![service]])
                .into_connection(),
        );
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .expect("Docker client configuration should be available"),
        );
        let manager = Arc::new(crate::services::ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "saved-but-unapplied-audit-test",
            )),
            docker,
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        ));
        let audit = Arc::new(RecordingAuditLogger::default());
        let state = AppState {
            external_service_manager: manager.clone(),
            data_import_service: crate::handlers::types::test_support::data_import_service(
                manager.clone(),
                db.clone(),
            ),
            sensitive_action_authorizer:
                crate::handlers::types::test_support::allow_sensitive_actions(),
            audit_service: audit.clone(),
            query_service: Arc::new(crate::QueryService::new(manager)),
            health_monitor: None,
            metrics_store: None,
            worker_metrics_status: None,
            db: db.clone(),
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(db)),
            config_service: None,
            telemetry: Arc::new(temps_core::NoopTelemetryReporter),
            project_access_checker: None,
            application_network_reconciler: None,
            notification_service: Arc::new(crate::handlers::types::StaticNotificationService {
                destinations: Some(0),
            }),
        };
        let auth = test_auth_context_with_role(temps_auth::Role::Admin);
        let metadata = test_request_metadata();
        let parameters =
            std::collections::HashMap::from([("port".to_string(), serde_json::json!("5599"))]);
        let recorded = || {
            audit
                .operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .clone()
        };

        // Refused before anything was saved: nothing to audit, and the
        // service is not even looked up (the mock has one row to give).
        let refused = crate::services::ExternalServiceError::ParameterValidationFailed {
            service_id: 17,
            reason: "port out of range".to_string(),
        };
        audit_saved_but_not_applied(&state, &auth, &metadata, 17, &parameters, &refused.into())
            .await;
        assert!(recorded().is_empty(), "{:?}", recorded());

        let unapplied = crate::services::ExternalServiceError::Engine {
            service_id: Some(17),
            source: Box::new(crate::externalsvc::EngineError::HostPortNotApplied {
                service: "orders".to_string(),
                container: "postgres-orders".to_string(),
                ports: "host port for 5432/tcp is 5433, not 5599".to_string(),
                reason: "the replacement failed and the original was restored".to_string(),
            }),
        };
        let unapplied = crate::services::ServiceUpdateFailure::after_commit(unapplied);
        audit_saved_but_not_applied(&state, &auth, &metadata, 17, &parameters, &unapplied).await;
        assert_eq!(recorded(), vec!["EXTERNAL_SERVICE_UPDATED".to_string()]);
    }

    /// Review of #2555: an upgrade of a stopped service whose replacement
    /// could not be stopped again reported success. It fails now, and since
    /// the image was applied and saved, the failure is audited as the update
    /// it was; a failure that changed nothing is not.
    #[tokio::test]
    async fn an_upgrade_applied_to_a_service_that_could_not_be_stopped_is_audited() {
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![
                    crate::services::test_support::encrypted_service_model(
                        17,
                        serde_json::json!({ "port": "5432" }),
                    ),
                ]])
                .into_connection(),
        );
        let manager = Arc::new(crate::services::ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "upgrade-not-stopped-audit-test",
            )),
            Arc::new(
                bollard::Docker::connect_with_http(
                    "http://127.0.0.1:1",
                    1,
                    bollard::API_DEFAULT_VERSION,
                )
                .expect("an HTTP Docker client is built without connecting"),
            ),
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        ));
        let audit = Arc::new(RecordingAuditLogger::default());
        let state = AppState {
            external_service_manager: manager.clone(),
            data_import_service: crate::handlers::types::test_support::data_import_service(
                manager.clone(),
                db.clone(),
            ),
            sensitive_action_authorizer:
                crate::handlers::types::test_support::allow_sensitive_actions(),
            audit_service: audit.clone(),
            query_service: Arc::new(crate::QueryService::new(manager)),
            health_monitor: None,
            metrics_store: None,
            worker_metrics_status: None,
            db: db.clone(),
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(db)),
            config_service: None,
            telemetry: Arc::new(temps_core::NoopTelemetryReporter),
            project_access_checker: None,
            application_network_reconciler: None,
            notification_service: Arc::new(crate::handlers::types::StaticNotificationService {
                destinations: Some(0),
            }),
        };
        let auth = test_auth_context_with_role(temps_auth::Role::Admin);
        let metadata = test_request_metadata();
        let recorded = || {
            audit
                .operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .clone()
        };

        let rejected = crate::services::ExternalServiceError::UpgradeRejected {
            id: 17,
            reason: "same image".to_string(),
        };
        audit_upgraded_but_not_stopped(&state, &auth, &metadata, 17, &rejected).await;
        assert!(recorded().is_empty(), "{:?}", recorded());

        let not_stopped = crate::services::ExternalServiceError::Engine {
            service_id: Some(17),
            source: Box::new(crate::externalsvc::EngineError::UpgradedButNotStopped {
                service: "postgres-test".to_string(),
                container: "postgres-postgres-test".to_string(),
            }),
        };
        let problem = upgrade_error_problem(&not_stopped).expect("a typed problem");
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        audit_upgraded_but_not_stopped(&state, &auth, &metadata, 17, &not_stopped).await;
        assert_eq!(recorded(), vec!["EXTERNAL_SERVICE_UPDATED".to_string()]);
    }

    /// Review of #2555: a port edit that was saved and then failed with an
    /// error that is not an unapplied port (an image that could not be
    /// pulled before the container was replaced) used to go unaudited, as
    /// the audit inferred "saved" from two error kinds. The manager now says
    /// whether the configuration was saved, and every saved update that
    /// failed is audited.
    #[tokio::test]
    async fn a_saved_update_that_failed_for_any_reason_is_audited() {
        let now = chrono::Utc::now();
        let service = external_services::Model {
            id: 17,
            name: "orders".to_string(),
            service_type: "s3".to_string(),
            version: None,
            status: "running".to_string(),
            created_at: now,
            updated_at: now,
            slug: Some("orders".to_string()),
            config: None,
            node_id: None,
            topology: "standalone".to_string(),
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: false,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: Some(1),
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            healthcheck_interval_secs: None,
            healthcheck_start_interval_secs: None,
            healthcheck_start_period_secs: None,
            healthcheck_timeout_secs: None,
            healthcheck_retries: None,
            claim_token: None,
            claim_heartbeat_at: None,
            workload_mode: Default::default(),
        };
        let (state, audit) = read_only_project_state();
        let Ok(state) = Arc::try_unwrap(state) else {
            panic!("the fresh test state has one owner");
        };
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![service]])
                .into_connection(),
        );
        let manager = Arc::new(crate::services::ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "saved-update-audit-test",
            )),
            Arc::new(
                bollard::Docker::connect_with_local_defaults()
                    .expect("Docker client configuration should be available"),
            ),
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        ));
        let state = AppState {
            external_service_manager: manager,
            db,
            ..state
        };
        let auth = test_auth_context_with_role(temps_auth::Role::Admin);
        let parameters =
            std::collections::HashMap::from([("port".to_string(), serde_json::json!("9100"))]);
        let pull_failed = crate::services::ServiceUpdateFailure::after_commit(
            crate::services::ExternalServiceError::InitializationFailed {
                id: 17,
                reason: "pulling image failed: registry answered 'synthetic-token-4832'"
                    .to_string(),
            },
        );

        audit_saved_but_not_applied(
            &state,
            &auth,
            &test_request_metadata(),
            17,
            &parameters,
            &pull_failed,
        )
        .await;
        assert_eq!(
            audit
                .operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .clone(),
            vec!["EXTERNAL_SERVICE_UPDATED".to_string()]
        );
        let outcome = pull_failed
            .committed_outcome()
            .expect("a saved update has an outcome");
        assert_eq!(outcome, crate::services::COMMITTED_BUT_NOT_APPLIED);
        assert!(!outcome.contains("synthetic-token"), "{outcome}");
    }

    /// Review of #2555: an update whose image change failed in its
    /// replacement container logged the whole failure, and with it what the
    /// container printed. The guard keeps only a classified cause, so the
    /// log line names the service, the container and why, never the output.
    #[test]
    fn a_failed_image_change_never_logs_the_container_output() {
        use crate::externalsvc::recreate_guard::{
            ManagedEngine, RecreateGuardError, ReplacementCause,
        };
        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let printed = "exporter credential 'synthetic-token-4832'";
        let failure = crate::services::ServiceUpdateFailure::after_commit(
            crate::externalsvc::EngineError::from(RecreateGuardError::ReplacementFailed {
                engine: ManagedEngine::Redis,
                service: "cache".to_string(),
                container: "redis-cache".to_string(),
                operation: "changing its image".to_string(),
                cause: ReplacementCause::classify(&format!(
                    "Redis container failed to become healthy: {printed}"
                )),
                rollback: "The original container was restored".to_string(),
                original_in_place: true,
            })
            .into(),
        );

        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || log_update_failure(17, &failure));
        let logged = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();

        assert!(logged.contains("redis-cache"), "{logged}");
        assert!(
            logged.contains(&ReplacementCause::DidNotStart.to_string()),
            "{logged}"
        );
        assert!(!logged.contains("synthetic-token"), "{logged}");
    }

    /// A service (17) linked only to project 99, where the caller's role
    /// grants `external_services:read` and nothing else, and the audit log
    /// that would record a write.
    fn read_only_project_state() -> (Arc<AppState>, Arc<RecordingAuditLogger>) {
        project_state_with(|db, _| db)
    }

    /// [`read_only_project_state`], with `more` appended to the database
    /// after the permission check's two reads; it gets the service row with
    /// an encrypted (empty) configuration.
    fn project_state_with(
        more: impl FnOnce(MockDatabase, external_services::Model) -> MockDatabase,
    ) -> (Arc<AppState>, Arc<RecordingAuditLogger>) {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "log-ingestion-authorization-test",
        ));
        let now = chrono::Utc::now();
        let service = external_services::Model {
            id: 17,
            name: "tenant-database".to_string(),
            service_type: "postgres".to_string(),
            version: Some("18".to_string()),
            status: "running".to_string(),
            created_at: now,
            updated_at: now,
            slug: Some("tenant-database".to_string()),
            config: None,
            node_id: None,
            topology: "standalone".to_string(),
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: false,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: Some(1),
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            healthcheck_interval_secs: None,
            healthcheck_start_interval_secs: None,
            healthcheck_start_period_secs: None,
            healthcheck_timeout_secs: None,
            healthcheck_retries: None,
            claim_token: None,
            claim_heartbeat_at: None,
            workload_mode: Default::default(),
        };
        let linked_service = project_services::Model {
            id: 1,
            database_provisioning_mode: "project_environment".to_string(),
            custom_database_name: None,
            env_aliases: serde_json::json!({}),
            // `NarrowedServiceAccessChecker` grants only read in project 99.
            project_id: 99,
            service_id: 17,
            created_at: now,
            updated_at: now,
        };
        let configured = external_services::Model {
            config: Some(
                encryption_service
                    .encrypt_string("{}")
                    .expect("encrypt an empty configuration"),
            ),
            ..service.clone()
        };
        let db = Arc::new(
            more(
                MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results([vec![service]])
                    .append_query_results([vec![linked_service]]),
                configured,
            )
            .into_connection(),
        );
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .expect("Docker client configuration should be available"),
        );
        let manager = Arc::new(crate::services::ExternalServiceManager::new(
            db.clone(),
            encryption_service,
            docker,
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        ));
        let audit = Arc::new(RecordingAuditLogger::default());
        let state = Arc::new(AppState {
            external_service_manager: manager.clone(),
            data_import_service: crate::handlers::types::test_support::data_import_service(
                manager.clone(),
                db.clone(),
            ),
            sensitive_action_authorizer:
                crate::handlers::types::test_support::allow_sensitive_actions(),
            audit_service: audit.clone(),
            query_service: Arc::new(crate::QueryService::new(manager)),
            health_monitor: None,
            metrics_store: None,
            worker_metrics_status: None,
            db: db.clone(),
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(db)),
            config_service: None,
            telemetry: Arc::new(temps_core::NoopTelemetryReporter),
            project_access_checker: Some(Arc::new(NarrowedServiceAccessChecker)),
            application_network_reconciler: None,
            notification_service: Arc::new(crate::handlers::types::StaticNotificationService {
                destinations: Some(0),
            }),
        });

        (state, audit)
    }

    /// `external_services:read`: the instance-level write permission must not
    /// let them change the service's log ingestion budget.
    #[tokio::test]
    async fn log_ingestion_update_requires_write_in_a_linked_project() {
        let (state, audit) = read_only_project_state();
        let result = update_service_log_ingestion(
            RequireAuth(test_auth_context_with_role(temps_auth::Role::User)),
            State(state),
            Path(17),
            Extension(test_request_metadata()),
            Json(crate::services::ServiceLogIngestion {
                log_ingest_lines_per_sec: Some(10_000),
                log_ingest_kib_per_sec: None,
            }),
        )
        .await;
        let error = match result {
            Ok(_) => panic!("a read-only project role must not change the budget"),
            Err(error) => error,
        };

        assert_eq!(error.into_response().status(), StatusCode::FORBIDDEN);
        assert!(
            audit
                .operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .is_empty(),
            "a denied update writes nothing and audits nothing"
        );
    }

    /// Review of #2555: membership of the service's project was enough to
    /// change its port or image, and with it restart the project's
    /// database. A role that only reads the project's services is refused,
    /// for an update and an image upgrade alike, before anything is queued.
    #[tokio::test]
    async fn a_read_only_project_role_cannot_change_or_delete_a_service() {
        let (state, audit) = read_only_project_state();
        let updated = update_service(
            RequireAuth(test_auth_context_with_role(temps_auth::Role::User)),
            State(state),
            Path(17),
            Extension(test_request_metadata()),
            Json(UpdateExternalServiceRequest {
                parameters: std::collections::HashMap::from([(
                    "port".to_string(),
                    serde_json::json!("5599"),
                )]),
                docker_image: None,
            }),
        )
        .await;
        let error = match updated {
            Ok(_) => panic!("a read-only project role must not change the port"),
            Err(error) => error,
        };
        assert_eq!(error.into_response().status(), StatusCode::FORBIDDEN);

        let (state, upgrade_audit) = read_only_project_state();
        let upgraded = upgrade_service(
            RequireAuth(test_auth_context_with_role(temps_auth::Role::User)),
            State(state),
            Path(17),
            Extension(test_request_metadata()),
            Json(UpgradeExternalServiceRequest {
                docker_image: "postgres:18".to_string(),
            }),
        )
        .await;
        let error = match upgraded {
            Ok(_) => panic!("a read-only project role must not change the image"),
            Err(error) => error,
        };
        assert_eq!(error.into_response().status(), StatusCode::FORBIDDEN);

        let mut audits = vec![audit, upgrade_audit];
        for (operation, (state, audit)) in [
            ("stop", read_only_project_state()),
            ("start", read_only_project_state()),
            ("delete", read_only_project_state()),
            ("resources", read_only_project_state()),
        ] {
            let auth = RequireAuth(test_auth_context_with_role(temps_auth::Role::User));
            let metadata = Extension(test_request_metadata());
            let status = match operation {
                "stop" => stop_service(State(state), Path(17), auth, metadata)
                    .await
                    .map(|_| ()),
                "start" => start_service(State(state), Path(17), auth, metadata)
                    .await
                    .map(|_| ()),
                "delete" => delete_service(
                    State(state),
                    Path(17),
                    Query(DeleteServiceQuery::default()),
                    auth,
                    metadata,
                )
                .await
                .map(|_| ()),
                _ => update_service_resources(
                    auth,
                    State(state),
                    Path(17),
                    metadata,
                    Json(crate::externalsvc::ServiceResourceLimits {
                        memory_mb: Some(256),
                        ..Default::default()
                    }),
                )
                .await
                .map(|_| ()),
            };
            let error = match status {
                Ok(()) => panic!("a read-only project role must not {operation} the service"),
                Err(error) => error,
            };
            assert_eq!(
                error.into_response().status(),
                StatusCode::FORBIDDEN,
                "{operation} by a read-only project role"
            );
            audits.push(audit);
        }

        for audit in audits {
            assert!(
                audit
                    .operations
                    .lock()
                    .expect("recording audit mutex should not be poisoned")
                    .is_empty(),
                "a denied change writes nothing and audits nothing"
            );
        }
    }

    /// Review of #2555: start and stop awaited the lifecycle action in the
    /// request future, so a client that disconnected after Docker stopped
    /// (or started) the container but before the status write left the row
    /// saying the opposite, unaudited. Both run on a task of their own:
    /// still queued on the service's lock after their request went away,
    /// they take it next.
    #[tokio::test]
    async fn a_start_or_stop_outlives_its_request() {
        for operation in ["start", "stop"] {
            // The permission check's reads, then the service details
            // (info, parameters) and, for a stop, the service and the
            // duplicate-name check before the lock.
            let (state, _audit) = project_state_with(|db, service| {
                db.append_query_results([vec![service.clone()]])
                    .append_query_results([vec![service.clone()]])
                    .append_query_results([vec![service]])
                    .append_query_results([Vec::<external_services::Model>::new()])
            });
            let lock = state
                .external_service_manager
                .service_lock_for_test(17)
                .await;
            let held = lock.lock().await;
            let auth = RequireAuth(test_auth_context_with_role(temps_auth::Role::Admin));
            let metadata = Extension(test_request_metadata());
            let request = tokio::time::timeout(std::time::Duration::from_millis(200), async {
                match operation {
                    "start" => start_service(State(state.clone()), Path(17), auth, metadata)
                        .await
                        .map(|_| ()),
                    _ => stop_service(State(state.clone()), Path(17), auth, metadata)
                        .await
                        .map(|_| ()),
                }
            })
            .await;
            assert!(
                request.is_err(),
                "the {operation} request gives up while it waits: {:?}",
                request.map(|result| result.map_err(|problem| problem.body))
            );

            drop(held);
            // The lock goes to the first waiter: the action the request left
            // behind, not this check.
            assert!(
                lock.try_lock().is_err(),
                "the {operation} still waits for the lock after its request went away"
            );
        }
    }

    /// Review of #2555: an update that only changed the image was audited
    /// with no parameter names at all.
    #[test]
    fn an_image_only_update_is_audited_as_an_image_change() {
        let request = UpdateExternalServiceRequest {
            parameters: std::collections::HashMap::new(),
            docker_image: Some("postgres:18".to_string()),
        };
        let mut names: Vec<String> = audited_update_parameters(&request).into_keys().collect();
        names.sort();
        assert_eq!(names, vec!["docker_image".to_string()]);

        let request = UpdateExternalServiceRequest {
            parameters: std::collections::HashMap::from([(
                "port".to_string(),
                serde_json::json!("5599"),
            )]),
            docker_image: None,
        };
        let names: Vec<String> = audited_update_parameters(&request).into_keys().collect();
        assert_eq!(names, vec!["port".to_string()]);
    }

    /// Review of #2555: PATCH /resources awaited its change in the request
    /// future, so a client that hung up while it waited for the service's
    /// lock, or during a shared-memory replacement, cut it short: the
    /// replacement rolled back while the saved limits stayed, unaudited. The
    /// change runs on a task of its own: still queued on the lock after its
    /// request went away, it takes the lock next.
    #[tokio::test]
    async fn a_resource_change_outlives_its_request() {
        let (state, _audit) = read_only_project_state();
        let lock = state
            .external_service_manager
            .service_lock_for_test(17)
            .await;
        let held = lock.lock().await;
        let request = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            update_service_resources(
                RequireAuth(test_auth_context_with_role(temps_auth::Role::Admin)),
                State(state.clone()),
                Path(17),
                Extension(test_request_metadata()),
                Json(crate::externalsvc::ServiceResourceLimits {
                    memory_mb: Some(256),
                    ..Default::default()
                }),
            ),
        )
        .await;
        assert!(
            request.is_err(),
            "the request gives up while the change waits"
        );

        drop(held);
        // The lock goes to the first waiter: the change the request left
        // behind, not this check.
        assert!(
            lock.try_lock().is_err(),
            "the change still waits for the lock after its request went away"
        );
    }

    /// A change that waited behind the service lock rechecks the API key it
    /// was authenticated with: one disabled meanwhile no longer carries it.
    #[tokio::test]
    async fn a_queued_change_stops_when_its_api_key_was_revoked_meanwhile() {
        let (state, _audit) = read_only_project_state();
        let Ok(state) = Arc::try_unwrap(state) else {
            panic!("the fresh test state has one owner");
        };
        // The key lookup finds no active key with that id.
        let keys = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([Vec::<temps_entities::api_keys::Model>::new()])
                .into_connection(),
        );
        let state = AppState {
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(keys)),
            ..state
        };
        let session = test_auth_context_with_role(temps_auth::Role::Admin);
        let Some(user) = session.user.clone() else {
            panic!("a session context carries its user");
        };
        let api_key = temps_auth::AuthContext::new_api_key(
            user,
            Some(temps_auth::Role::Admin),
            None,
            "deploy-bot".to_string(),
            7,
        );

        let Err(problem) = caller_may_still_change(
            17,
            &api_key,
            &state,
            temps_auth::Permission::ExternalServicesWrite,
        )
        .await
        else {
            panic!("a revoked API key must not carry a queued change");
        };
        assert_eq!(problem.status_code, StatusCode::UNAUTHORIZED);
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("revoked") && detail.contains("service 17"),
            "{detail}"
        );
    }

    /// Review of #2555: an admin key's change queued behind the service lock
    /// used to be checked again on the admin role it arrived with, so it
    /// skipped project membership after its owner was demoted. The recheck
    /// runs on the key's grant capped by the owner's role now: the demoted
    /// owner holds only read in project 99, the one project the service is
    /// linked to, and the change is refused.
    #[tokio::test]
    async fn a_queued_change_of_a_demoted_owners_admin_key_is_held_to_the_project() {
        let (state, audit) = read_only_project_state();
        let Ok(state) = Arc::try_unwrap(state) else {
            panic!("the fresh test state has one owner");
        };
        let session = test_auth_context_with_role(temps_auth::Role::Admin);
        let Some(owner) = session.user.clone() else {
            panic!("a session context carries its user");
        };
        let now = chrono::Utc::now();
        let key = temps_entities::api_keys::Model {
            id: 7,
            name: "deploy-bot".to_string(),
            key_hash: "hash".to_string(),
            key_prefix: "tk_00000".to_string(),
            user_id: owner.id,
            created_by_user_id: Some(owner.id),
            role_type: "admin".to_string(),
            permissions: None,
            is_active: true,
            expires_at: Some(now + chrono::Duration::days(1)),
            last_used_at: None,
            created_at: now,
            updated_at: now,
            service_id: None,
            project_id: None,
            environment_id: None,
        };
        // The key, its owner, and the owner's admin grants: none any more.
        let keys = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![key]])
                .append_query_results([vec![owner.clone()]])
                .append_query_results([vec![std::collections::BTreeMap::from([(
                    "num_items".to_string(),
                    sea_orm::Value::BigInt(Some(0)),
                )])]])
                .into_connection(),
        );
        let state = AppState {
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(keys)),
            ..state
        };
        let queued = temps_auth::AuthContext::new_api_key(
            owner,
            Some(temps_auth::Role::Admin),
            None,
            "deploy-bot".to_string(),
            7,
        );
        assert!(queued.is_admin(), "authorized as an admin when it arrived");

        let Err(problem) = caller_may_still_change(
            17,
            &queued,
            &state,
            temps_auth::Permission::ExternalServicesWrite,
        )
        .await
        else {
            panic!("a demoted owner's key must not skip project membership");
        };
        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
        assert!(
            audit
                .operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .is_empty(),
            "a refused change audits nothing"
        );
    }

    /// A signed-in user deleted while their change waited behind the
    /// service lock no longer carries it.
    #[tokio::test]
    async fn a_queued_change_stops_when_its_signed_in_user_was_deleted_meanwhile() {
        let (state, _audit) = read_only_project_state();
        let Ok(state) = Arc::try_unwrap(state) else {
            panic!("the fresh test state has one owner");
        };
        // The user lookup finds no user that was not deleted.
        let users = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([Vec::<temps_entities::users::Model>::new()])
                .into_connection(),
        );
        let state = AppState {
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(users)),
            ..state
        };
        let session = test_auth_context_with_role(temps_auth::Role::Admin);

        let Err(problem) = caller_may_still_change(
            17,
            &session,
            &state,
            temps_auth::Permission::ExternalServicesWrite,
        )
        .await
        else {
            panic!("a deleted user must not carry a queued change");
        };
        assert_eq!(problem.status_code, StatusCode::UNAUTHORIZED);
    }

    struct ListProjectAccessChecker {
        hidden_project_ids: Vec<i32>,
        fail: bool,
        calls: Mutex<usize>,
    }

    struct BatchProjectAccessChecker {
        permission_batch_calls: Mutex<usize>,
        access_batch_calls: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for BatchProjectAccessChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            panic!("service-link authorization must use the batch access method")
        }

        async fn user_can_access_projects(
            &self,
            _user_id: i32,
            project_ids: &[i32],
        ) -> Result<std::collections::BTreeMap<i32, bool>, Box<dyn std::error::Error + Send + Sync>>
        {
            *self
                .access_batch_calls
                .lock()
                .expect("access batch counter mutex") += 1;
            Ok(project_ids
                .iter()
                .copied()
                .map(|project_id| (project_id, project_id == 11))
                .collect())
        }

        async fn effective_project_permissions_batch(
            &self,
            _user_id: i32,
            project_ids: &[i32],
        ) -> Result<
            std::collections::BTreeMap<i32, Option<Vec<String>>>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            *self
                .permission_batch_calls
                .lock()
                .expect("permission batch counter mutex") += 1;
            Ok(project_ids
                .iter()
                .copied()
                .map(|project_id| (project_id, None))
                .collect())
        }
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for ListProjectAccessChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(false)
        }

        async fn hidden_project_ids(
            &self,
            _user_id: i32,
        ) -> Result<Option<Vec<i32>>, Box<dyn std::error::Error + Send + Sync>> {
            *self
                .calls
                .lock()
                .expect("list checker mutex should not be poisoned") += 1;
            if self.fail {
                Err("project access database unavailable".into())
            } else {
                Ok(Some(self.hidden_project_ids.clone()))
            }
        }
    }

    fn test_auth_context() -> temps_auth::AuthContext {
        test_auth_context_with_role(temps_auth::Role::Admin)
    }

    fn test_auth_context_with_role(role: temps_auth::Role) -> temps_auth::AuthContext {
        let now = chrono::Utc::now();
        let user = temps_entities::users::Model {
            id: 42,
            name: "Credential Auditor".to_string(),
            email: "auditor@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        };
        temps_auth::AuthContext::new_session(user, role)
    }

    #[tokio::test]
    async fn external_service_list_restricts_non_admin_to_project_linked_scope() {
        let checker = ListProjectAccessChecker {
            hidden_project_ids: vec![10, 11],
            fail: false,
            calls: Mutex::new(0),
        };
        let auth = test_auth_context_with_role(temps_auth::Role::Reader);

        let scope = resolve_external_service_list_scope(&auth, Some(&checker))
            .await
            .expect("restricted caller access should resolve");

        assert_eq!(
            scope,
            ExternalServiceListScope::ProjectLinked {
                hidden_project_ids: vec![10, 11],
                creator_user_id: auth.user_id(),
            }
        );
        assert_eq!(*checker.calls.lock().expect("calls mutex"), 1);
    }

    #[tokio::test]
    async fn external_service_list_keeps_admin_fleet_wide() {
        let checker = ListProjectAccessChecker {
            hidden_project_ids: vec![10, 11],
            fail: true,
            calls: Mutex::new(0),
        };
        let auth = test_auth_context_with_role(temps_auth::Role::Admin);

        let scope = resolve_external_service_list_scope(&auth, Some(&checker))
            .await
            .expect("admin list scope should bypass project access filtering");

        assert_eq!(scope, ExternalServiceListScope::FleetWide);
        assert_eq!(*checker.calls.lock().expect("calls mutex"), 0);
    }

    #[tokio::test]
    async fn external_service_list_fails_closed_when_access_lookup_fails() {
        let checker = ListProjectAccessChecker {
            hidden_project_ids: Vec::new(),
            fail: true,
            calls: Mutex::new(0),
        };
        let auth = test_auth_context_with_role(temps_auth::Role::User);

        let problem = resolve_external_service_list_scope(&auth, Some(&checker))
            .await
            .expect_err("access-check failure must not fall back to fleet-wide listing");

        assert_eq!(
            problem.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(*checker.calls.lock().expect("calls mutex"), 1);
    }

    fn test_request_metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "127.0.0.1".to_string(),
            user_agent: "credential-reveal-test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        }
    }

    /// A cluster operation whose node turned the exec away (nothing ran)
    /// is a 409 "Node Busy" naming the node and why, never a 500.
    #[test]
    fn a_busy_member_node_is_a_retryable_conflict_not_a_500() {
        let error = crate::services::ExternalServiceError::NodeBusy {
            node: "worker-1".to_string(),
            route: "/agent/services/exec".to_string(),
            detail: "Cannot execute command in 'postgres-orders-1': another operation already owns that container".to_string(),
        };
        let problem = cluster_operation_problem(&error, "promote cluster member");
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["title"], "Node Busy");
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("worker-1"), "{detail}");
        assert!(detail.contains("already owns that container"), "{detail}");
    }

    #[test]
    fn service_name_errors_return_actionable_conflict() {
        let error = crate::services::ExternalServiceError::ServiceNameConflict {
            name: "app-db".to_string(),
            existing_service_id: 7,
        };
        let problem = external_service_problem(&error, "fallback".to_string());
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert!(problem.body["detail"]
            .as_str()
            .unwrap()
            .contains("Choose a unique name"));
    }

    /// Reported: re-pointing an HA cluster's archive source answered 500.
    #[test]
    fn continuous_archiving_a_cluster_is_a_conflict_not_a_server_error() {
        let error = crate::services::ExternalServiceError::ContinuousArchiveUnsupported {
            service_id: 9,
            name: "orders".to_string(),
            reason: "it is an HA cluster".to_string(),
        };
        let problem = external_service_problem(&error, "fallback".to_string());
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["error_code"], "CONTINUOUS_ARCHIVE_UNSUPPORTED");
        assert_eq!(problem.body["service_id"], 9);
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("'orders'"), "{detail}");
        assert!(detail.contains("HA cluster"), "{detail}");
    }

    #[test]
    fn a_database_that_belongs_to_the_other_side_is_a_conflict() {
        let error = crate::services::ExternalServiceError::SandboxNamespaceConflict {
            service_id: 7,
            conflict: crate::sandbox_engines::SandboxNamespaceConflict::SandboxOwnedDatabase {
                engine: "PostgreSQL",
                database: "shop_sandbox".to_string(),
                sandbox_user: "sbx_shop_sandbox".to_string(),
                evidence: "it is owned by the sandbox role 'sbx_shop_sandbox'".to_string(),
            },
        };
        let problem = external_service_problem(&error, "fallback".to_string());
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["error_code"], "SANDBOX_NAMESPACE_CONFLICT");
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("Service 7"), "{detail}");
        assert!(detail.contains("'shop_sandbox'"), "{detail}");
    }

    // Guards the shared error->status mapping used by update_service /
    // upgrade_service / start_service. The exact bug this class of test exists
    // for (a dead `e.to_string() == "Service not found"` arm returning 500
    // instead of 404) shipped precisely because no test asserted the status.
    #[test]
    fn upgrade_error_problem_maps_shared_variants_to_canonical_status() {
        use crate::services::ExternalServiceError as E;
        let cases = [
            (
                E::UpgradeRejected {
                    id: 1,
                    reason: "nope".to_string(),
                },
                StatusCode::BAD_REQUEST,
            ),
            (E::ServiceNotFound { id: 1 }, StatusCode::NOT_FOUND),
            (
                E::ParameterValidationFailed {
                    service_id: 1,
                    reason: "image 'postgres:18' cannot be used".to_string(),
                },
                StatusCode::BAD_REQUEST,
            ),
            (
                E::UpgradeInProgress {
                    id: 1,
                    upgrade_id: 2,
                    phase: "dump".to_string(),
                },
                StatusCode::CONFLICT,
            ),
        ];
        for (err, want) in cases {
            let problem = upgrade_error_problem(&err)
                .unwrap_or_else(|| panic!("variant should map to a Problem: {err}"));
            assert_eq!(
                problem.into_response().status(),
                want,
                "wrong status for {err}"
            );
        }
        // Variants outside the shared set are left for the handler to classify.
        assert!(upgrade_error_problem(&E::ServiceNotFoundByName {
            name: "n".to_string()
        })
        .is_none());
    }

    /// Review of #2555: an image the engine refuses (`postgres:18`, which
    /// has none of the backup tooling the managed image carries) was a 400
    /// through `PUT`, but a 500 through `POST .../upgrade`, whose handler
    /// never classified `ParameterValidationFailed`. The shared mapping does.
    #[tokio::test]
    async fn an_upgrade_to_an_image_the_engine_refuses_is_a_400() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let service = crate::services::test_support::encrypted_service_model(
            7,
            serde_json::json!({
                "host": "localhost",
                "port": "5432",
                "database": "postgres",
                "username": "postgres",
                "password": "service-admin-password",
                "docker_image": "gotempsh/postgres-walg:17-bookworm",
            }),
        );
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(
                    [Vec::<temps_entities::postgres_major_upgrades::Model>::new()],
                )
                .append_query_results([vec![service.clone()], Vec::new(), vec![service.clone()]])
                .into_connection(),
        );
        let manager = crate::services::ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "service-parameter-reveal-test",
            )),
            Arc::new(fake.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        );

        let error = manager
            .upgrade_service(7, "postgres:18".to_string())
            .await
            .expect_err("the engine refuses the image");
        assert!(
            matches!(
                error,
                crate::services::ExternalServiceError::ParameterValidationFailed { .. }
            ),
            "{error:?}"
        );
        let problem = upgrade_error_problem(&error).expect("the shared mapping classifies it");
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        assert!(
            fake.calls()
                .iter()
                .all(|call| !call.path.ends_with("/stop")),
            "nothing is stopped: {:?}",
            fake.calls()
        );
    }

    /// Both "this host cannot run containers" variants must produce the one
    /// shared 409, with the machine-readable code and the setup path — never
    /// a 500 from a handler's catch-all, and never a differently-worded 409.
    #[test]
    fn docker_unavailable_variants_share_one_actionable_problem() {
        use crate::services::ExternalServiceError as E;

        let unavailable = E::DockerUnavailable(temps_core::DockerUnavailable {
            profile: temps_core::PROFILE_CONTROL_PLANE,
            reason: temps_core::CONTROL_PLANE_DOCKER_REASON.to_string(),
        });
        let disabled = E::LocalWorkloadsDisabled {
            name: "pg-a1b2".to_string(),
        };

        for error in [&unavailable, &disabled] {
            // Reached through a handler's generic 500 path, it must still be
            // classified: that catch-all is what produced the original bug.
            let problem = external_service_problem(error, "Failed to do a thing".to_string());
            assert_eq!(problem.status_code, StatusCode::CONFLICT, "{error}");
            assert_eq!(
                problem.body.get("error_code").and_then(|v| v.as_str()),
                Some(temps_core::WORKER_NODE_REQUIRED_ERROR_CODE),
                "{error}"
            );
            assert_eq!(
                problem.body.get("setup_path").and_then(|v| v.as_str()),
                Some(temps_core::WORKER_NODE_SETUP_PATH),
                "{error}"
            );
            let detail = problem
                .body
                .get("detail")
                .and_then(|v| v.as_str())
                .expect("detail is always set");
            assert!(
                detail.ends_with(temps_core::WORKER_NODE_REQUIRED_REMEDY),
                "the remedy must travel with the error: {detail}"
            );
            // The shared upgrade/start/stop mapping must agree with it.
            let shared = upgrade_error_problem(error).expect("shared mapping classifies it");
            assert_eq!(shared.body.get("detail"), problem.body.get("detail"));
        }
    }

    /// A cluster whose worker members could not reach its control-plane
    /// members is a configuration conflict with a remedy — a 409 carrying the
    /// cluster name and the fix, through every handler's generic path, and
    /// classified as invalid configuration for telemetry.
    #[test]
    fn unreachable_cluster_placement_is_an_actionable_conflict() {
        use crate::services::ExternalServiceError as E;

        let no_address = E::ControlPlaneAddressRequired {
            name: "ha-pg".to_string(),
            reason: "no control-plane private address is configured".to_string(),
        };
        let loopback_only = E::ControlPlaneMemberUnreachable {
            name: "ha-pg".to_string(),
            container_name: "postgres-ha-pg-monitor".to_string(),
            port: 6090,
            address: "10.52.0.10".to_string(),
        };

        let no_ports = E::ClusterPortsUnavailable {
            service_id: 6001,
            reason: "member ordinal 10 is outside the cluster's 10-port block".to_string(),
        };

        for (error, remedy) in [
            (&no_address, "--private-address"),
            (&loopback_only, "recreate it"),
            (&no_ports, "10-port block"),
        ] {
            let problem = external_service_problem(error, "Failed to do a thing".to_string());
            assert_eq!(problem.status_code, StatusCode::CONFLICT, "{error}");
            let detail = problem
                .body
                .get("detail")
                .and_then(|v| v.as_str())
                .expect("detail is always set");
            assert!(
                detail.contains("ha-pg") || detail.contains("6001"),
                "the error must name the cluster: {detail}"
            );
            assert!(detail.contains(remedy), "{detail}");
            assert_eq!(
                service_create_failure_code(error),
                OperationFailureCode::InvalidConfiguration
            );
        }
    }

    /// Too many members is a bad request on every endpoint (create, retry),
    /// never a generic 500.
    #[test]
    fn too_many_cluster_members_is_a_bad_request() {
        let error = crate::services::ExternalServiceError::ClusterMemberLimitExceeded {
            name: "ha-pg".to_string(),
            requested: 11,
            max: 10,
        };
        let problem = external_service_problem(&error, "Failed to retry cluster".to_string());
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        let detail = problem
            .body
            .get("detail")
            .and_then(|v| v.as_str())
            .expect("detail is always set");
        assert!(
            detail.contains("ha-pg") && detail.contains("at most 10"),
            "{detail}"
        );
        assert_eq!(
            service_create_failure_code(&error),
            OperationFailureCode::InvalidConfiguration
        );
    }

    /// #1353: stopping a cluster while a member is provisioning is a 409
    /// naming the member, not a Docker 404 surfaced as a 500.
    #[test]
    fn cluster_member_provisioning_is_a_conflict() {
        let error = crate::services::ExternalServiceError::ClusterMemberProvisioning {
            service_id: 7,
            action: "stop",
            container_name: "postgres-ha-3".to_string(),
            status: "creating".to_string(),
        };
        let problem = external_service_problem(&error, "Failed to stop service".to_string());
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let detail = problem.body.get("detail").and_then(|v| v.as_str()).unwrap();
        assert!(detail.contains("postgres-ha-3"), "{detail}");
    }

    /// Greptile on #1366: a lifecycle action on a cluster another one is
    /// changing is refused at once with a 409, never queued on a database
    /// connection.
    #[test]
    fn cluster_busy_is_a_conflict() {
        let error = crate::services::ExternalServiceError::ClusterBusy {
            service_id: 7,
            action: "stop",
        };
        let problem = external_service_problem(&error, "Failed to stop service".to_string());
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let detail = problem.body.get("detail").and_then(|v| v.as_str()).unwrap();
        assert!(
            detail.contains("service 7") && detail.contains("in progress"),
            "{detail}"
        );
    }

    fn engine_error(
        source: crate::externalsvc::EngineError,
    ) -> crate::services::ExternalServiceError {
        crate::services::ExternalServiceError::Engine {
            service_id: Some(7),
            source: Box::new(source),
        }
    }

    /// An engine's verdict reaches the client with its own status and the
    /// service ID, not as the handler's generic 500.
    #[test]
    fn engine_errors_keep_their_status_through_the_shared_mapping() {
        use crate::externalsvc::EngineError;
        for (source, expected) in [
            (
                EngineError::invalid_input("orders", "Missing port parameter"),
                StatusCode::BAD_REQUEST,
            ),
            (
                EngineError::not_found("orders", "Imported container 'pg' not found"),
                StatusCode::NOT_FOUND,
            ),
            (
                EngineError::conflict("orders", "already exists"),
                StatusCode::CONFLICT,
            ),
        ] {
            let problem =
                external_service_problem(&engine_error(source), "generic detail".to_string());
            assert_eq!(problem.status_code, expected);
            assert_eq!(
                problem.body.get("service_id").and_then(|v| v.as_i64()),
                Some(7)
            );
            assert_ne!(
                problem.body.get("detail").and_then(|v| v.as_str()),
                Some("generic detail")
            );
        }
    }

    /// `upgrade_service` used to find this case by matching on the message.
    #[test]
    fn an_upgrade_the_engine_does_not_implement_is_a_400() {
        let error = engine_error(crate::externalsvc::EngineError::unsupported(
            "orders",
            crate::ServiceType::Redis,
            "Upgrade",
        ));
        let problem = upgrade_error_problem(&error).expect("mapped");
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn a_health_check_on_a_missing_service_is_a_404() {
        let problem =
            service_health_problem(crate::services::ExternalServiceError::ServiceNotFound {
                id: 7,
            });
        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
        let problem =
            service_health_problem(crate::services::ExternalServiceError::InternalError {
                reason: "boom".to_string(),
            });
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// Everything else keeps the caller's context and its 500.
    #[test]
    fn unrelated_errors_keep_their_context_and_status() {
        let error = crate::services::ExternalServiceError::InternalError {
            reason: "disk full".to_string(),
        };
        let problem = external_service_problem(&error, "Failed to load service".to_string());
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            problem.body.get("detail").and_then(|v| v.as_str()),
            Some("Failed to load service")
        );
    }

    #[test]
    fn credential_reveal_fails_closed_when_audit_write_fails() {
        assert!(require_reveal_audit(Ok(()), "audit failed").is_ok());
        let problem = require_reveal_audit(
            Err(temps_core::AuditError::write(
                "SERVICE_PARAMETER_REVEALED",
                "database unavailable",
            )),
            "audit failed",
        )
        .expect_err("reveal must fail when its audit cannot be written");
        assert_eq!(problem.body["detail"], "audit failed");
        assert!(!serde_json::to_string(&problem.body)
            .unwrap()
            .contains("database unavailable"));
        assert_eq!(
            problem.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn service_parameter_reveal_rejects_cross_project_user() {
        let checker = TestProjectAccessChecker {
            allowed_project_ids: vec![99],
            fail: false,
        };

        let problem = require_access_to_any_linked_project(42, &[10, 11], &checker)
            .await
            .expect_err("user without access to a linked project must be denied");

        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn service_parameter_reveal_allows_access_to_any_linked_project() {
        let checker = TestProjectAccessChecker {
            allowed_project_ids: vec![11],
            fail: false,
        };

        require_access_to_any_linked_project(42, &[10, 11], &checker)
            .await
            .expect("access to one linked project should authorize reveal");
    }

    #[tokio::test]
    async fn service_parameter_reveal_fails_closed_on_access_check_error() {
        let checker = TestProjectAccessChecker {
            allowed_project_ids: Vec::new(),
            fail: true,
        };

        let problem = require_access_to_any_linked_project(42, &[10], &checker)
            .await
            .expect_err("access-check infrastructure failure must deny reveal");

        assert_eq!(
            problem.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn unlinked_service_creator_gets_one_time_link_claim() {
        let auth = test_auth_context_with_role(temps_auth::Role::Reader);
        let checker = TestProjectAccessChecker {
            allowed_project_ids: Vec::new(),
            fail: false,
        };
        let scope = crate::services::ExternalServiceProjectScope {
            service_id: 7,
            project_ids: Vec::new(),
            created_by_user_id: Some(auth.user_id()),
        };

        assert_eq!(
            authorize_service_link_source(&auth, &scope, Some(&checker))
                .await
                .expect("creator should be able to claim an unlinked service"),
            Some(auth.user_id())
        );
    }

    #[tokio::test]
    async fn creator_marker_does_not_bypass_linked_project_access() {
        let auth = test_auth_context_with_role(temps_auth::Role::Reader);
        let checker = TestProjectAccessChecker {
            allowed_project_ids: vec![99],
            fail: false,
        };
        let scope = crate::services::ExternalServiceProjectScope {
            service_id: 7,
            project_ids: vec![10],
            created_by_user_id: Some(auth.user_id()),
        };

        let problem = authorize_service_link_source(&auth, &scope, Some(&checker))
            .await
            .expect_err("creator must use linked-project authorization after first claim");
        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn linked_service_authorization_batches_project_access_checks() {
        let auth = test_auth_context_with_role(temps_auth::Role::Reader);
        let checker = BatchProjectAccessChecker {
            permission_batch_calls: Mutex::new(0),
            access_batch_calls: Mutex::new(0),
        };
        let scope = crate::services::ExternalServiceProjectScope {
            service_id: 7,
            project_ids: vec![10, 11],
            created_by_user_id: None,
        };

        authorize_service_link_source(&auth, &scope, Some(&checker))
            .await
            .expect("coarse access to one linked project should authorize the link");
        assert_eq!(
            *checker
                .permission_batch_calls
                .lock()
                .expect("permission batch counter mutex"),
            1
        );
        assert_eq!(
            *checker
                .access_batch_calls
                .lock()
                .expect("access batch counter mutex"),
            1
        );
    }

    #[tokio::test]
    async fn credential_reveal_returns_no_store_response_and_writes_audit() {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "service-handler-reveal-test",
        ));
        let encrypted_config = encryption_service
            .encrypt_string(
                &serde_json::json!({
                    "password": "handler-secret",
                    "max_connections": 100
                })
                .to_string(),
            )
            .expect("test service config encryption should succeed");
        let model = external_services::Model {
            id: 17,
            name: "postgres-test".to_string(),
            service_type: "postgres".to_string(),
            version: Some("18".to_string()),
            status: "running".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            slug: Some("postgres-test".to_string()),
            config: Some(encrypted_config),
            node_id: None,
            topology: "standalone".to_string(),
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: false,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: None,
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            workload_mode: Default::default(),
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            healthcheck_interval_secs: None,
            healthcheck_start_interval_secs: None,
            healthcheck_start_period_secs: None,
            healthcheck_timeout_secs: None,
            healthcheck_retries: None,
            claim_token: None,
            claim_heartbeat_at: None,
        };
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // 1: assert_service_owned_by_caller's existence check
                .append_query_results([vec![model.clone()]])
                // 2: assert_service_owned_by_caller's linked-projects lookup
                // (empty — irrelevant here since project_access_checker is
                // None, which fails open regardless of the project list)
                .append_query_results([Vec::<temps_entities::project_services::Model>::new()])
                // 3: get_sensitive_parameter_value's own fetch
                .append_query_results([vec![model]])
                .into_connection(),
        );
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .expect("Docker client configuration should be available"),
        );
        let manager = Arc::new(crate::services::ExternalServiceManager::new(
            db.clone(),
            encryption_service,
            docker,
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        ));
        let audit_logger = RecordingAuditLogger::default();
        let state = Arc::new(AppState {
            external_service_manager: manager.clone(),
            data_import_service: crate::handlers::types::test_support::data_import_service(
                manager.clone(),
                db.clone(),
            ),
            sensitive_action_authorizer:
                crate::handlers::types::test_support::allow_sensitive_actions(),
            audit_service: Arc::new(audit_logger.clone()),
            query_service: Arc::new(crate::QueryService::new(manager)),
            health_monitor: None,
            metrics_store: None,
            worker_metrics_status: None,
            db: db.clone(),
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(db)),
            config_service: None,
            telemetry: Arc::new(temps_core::NoopTelemetryReporter),
            project_access_checker: None,
            application_network_reconciler: None,
            notification_service: Arc::new(crate::handlers::types::StaticNotificationService {
                destinations: Some(0),
            }),
        });

        let response = reveal_service_parameter(
            RequireAuth(test_auth_context()),
            State(state),
            Extension(test_request_metadata()),
            Path((17, "password".to_string())),
        )
        .await
        .expect("authorized reveal should succeed")
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&axum::http::HeaderValue::from_static("no-store"))
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("reveal response body should be readable");
        let revealed: SensitiveValueResponse =
            serde_json::from_slice(&body).expect("reveal response should be JSON");
        assert_eq!(revealed.value, "handler-secret");
        assert_eq!(
            audit_logger
                .operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .as_slice(),
            ["EXTERNAL_SERVICE_PARAMETER_REVEALED"]
        );
    }

    #[test]
    fn service_create_failures_map_typed_errors_to_fixed_codes() {
        use crate::services::ExternalServiceError as E;
        assert_eq!(
            service_create_failure_code(&E::ParameterValidationFailed {
                service_id: 0,
                reason: "port must be a number".to_string(),
            }),
            OperationFailureCode::InvalidConfiguration
        );
        assert_eq!(
            service_create_failure_code(&E::DuplicateServiceType {
                project_id: 3,
                service_type: "postgres".to_string(),
            }),
            OperationFailureCode::Conflict
        );
        assert_eq!(
            service_create_failure_code(&E::DockerError {
                id: 7,
                reason: "Error response from daemon: pull access denied for private/db".to_string(),
            }),
            OperationFailureCode::ImagePull
        );
    }

    /// Both env-preview reads expose data derived from a service's
    /// credentials, so each must confirm the caller can reach the service
    /// through one of its linked projects, not just hold
    /// `ExternalServicesRead`.
    #[test]
    fn service_env_previews_check_ownership() {
        let source = include_str!("handlers.rs");
        for handler_name in [
            "get_service_preview_environment_variable_names",
            "get_service_preview_environment_variables_masked",
        ] {
            let fn_start = source
                .find(&format!("async fn {handler_name}("))
                .unwrap_or_else(|| panic!("{handler_name} handler not found in source"));
            let after_start = &source[fn_start + 1..];
            let next_fn_offset = after_start.find("async fn ").unwrap_or(after_start.len());
            let body = &source[fn_start..fn_start + 1 + next_fn_offset];
            assert!(
                body.contains("assert_service_owned_by_caller(id, &auth, &app_state)"),
                "{handler_name} must verify the caller can access service {{id}}"
            );
        }
    }

    /// A Postgres service (id 17) linked to project 99, whose config is
    /// encrypted with `encryption_service`.
    fn preview_service(
        encryption_service: &temps_core::EncryptionService,
    ) -> (external_services::Model, project_services::Model) {
        let now = chrono::Utc::now();
        let config = encryption_service
            .encrypt_string(
                &serde_json::json!({
                    "database": "app",
                    "username": "app_user",
                    "password": "preview-secret",
                })
                .to_string(),
            )
            .expect("test service config encryption should succeed");
        let service = external_services::Model {
            id: 17,
            name: "preview-database".to_string(),
            service_type: "postgres".to_string(),
            version: Some("18".to_string()),
            status: "running".to_string(),
            created_at: now,
            updated_at: now,
            slug: Some("preview-database".to_string()),
            config: Some(config),
            node_id: None,
            topology: "standalone".to_string(),
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: false,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: None,
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            workload_mode: Default::default(),
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            healthcheck_interval_secs: None,
            healthcheck_start_interval_secs: None,
            healthcheck_start_period_secs: None,
            healthcheck_timeout_secs: None,
            healthcheck_retries: None,
            claim_token: None,
            claim_heartbeat_at: None,
        };
        let link = project_services::Model {
            id: 1,
            database_provisioning_mode: "project_environment".to_string(),
            custom_database_name: None,
            env_aliases: serde_json::json!({}),
            project_id: 99,
            service_id: 17,
            created_at: now,
            updated_at: now,
        };
        (service, link)
    }

    /// A 404 in RFC 7807 shape, naming what was looked for.
    fn assert_not_found_problem(problem: Problem, expected_detail: &str) {
        assert_eq!(
            problem.status_code,
            axum::http::StatusCode::NOT_FOUND,
            "{problem:?}"
        );
        assert_eq!(
            problem.body.get("detail").and_then(|v| v.as_str()),
            Some(expected_detail)
        );
        assert!(problem.body.contains_key("title"), "{problem:?}");
        let response = problem.into_response();
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/problem+json")
        );
    }

    /// Query results in order: the ownership guard's two lookups for an
    /// existing cluster service, then `rest`, which the route under test reads.
    fn cluster_route_state<const N: usize>(rest: [Vec<sea_orm::MockRow>; N]) -> Arc<AppState> {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "cluster-route-not-found-test",
        ));
        let (mut service, link) = preview_service(&encryption_service);
        service.topology = "cluster".to_string();
        let mut mock = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![service]])
            .append_query_results([vec![link]]);
        for rows in rest {
            mock = mock.append_query_results([rows]);
        }
        preview_state(
            Arc::new(mock.into_connection()),
            encryption_service,
            vec![99],
        )
    }

    fn cluster_service_row() -> sea_orm::MockRow {
        let encryption_service = temps_core::EncryptionService::new_from_password("row");
        let (mut service, _) = preview_service(&encryption_service);
        service.topology = "cluster".to_string();
        sea_orm::IntoMockRow::into_mock_row(service)
    }

    fn admin() -> RequireAuth {
        RequireAuth(test_auth_context_with_role(temps_auth::Role::Admin))
    }

    #[tokio::test]
    async fn retry_cluster_on_a_missing_service_is_a_404_problem() {
        let result = retry_cluster(
            State(cluster_route_state([Vec::new()])),
            Path(17),
            admin(),
            Extension(test_request_metadata()),
            Json(RetryClusterRequest {
                members: Vec::new(),
            }),
        )
        .await;
        let Err(problem) = result else {
            panic!("a missing service cannot be retried");
        };
        assert_not_found_problem(problem, "Service 17 not found");
    }

    #[tokio::test]
    async fn add_cluster_member_on_a_missing_service_is_a_404_problem() {
        let result = add_cluster_member(
            State(cluster_route_state([Vec::new()])),
            Path(17),
            admin(),
            Extension(test_request_metadata()),
            Json(AddClusterMemberRequest {
                role: "replica".to_string(),
                node_id: None,
            }),
        )
        .await;
        let Err(problem) = result else {
            panic!("a missing service cannot gain a member");
        };
        assert_not_found_problem(problem, "Service 17 not found");
    }

    #[tokio::test]
    async fn get_cluster_member_with_a_missing_member_is_a_404_problem() {
        let result = get_cluster_member(
            State(cluster_route_state([Vec::new()])),
            Path((17, 404)),
            admin(),
        )
        .await;
        let Err(problem) = result else {
            panic!("a missing member cannot be read");
        };
        assert_not_found_problem(problem, "Cluster member 404 not found in service 17");
    }

    #[tokio::test]
    async fn remove_cluster_member_with_a_missing_member_is_a_404_problem() {
        let result = remove_cluster_member(
            State(cluster_route_state([
                vec![cluster_service_row()],
                Vec::new(),
            ])),
            Path((17, 404)),
            admin(),
            Extension(test_request_metadata()),
        )
        .await;
        let Err(problem) = result else {
            panic!("a missing member cannot be removed");
        };
        assert_not_found_problem(problem, "Cluster member 404 not found in service 17");
    }

    #[tokio::test]
    async fn promote_cluster_member_with_a_missing_member_is_a_404_problem() {
        let result = promote_cluster_member(
            State(cluster_route_state([
                vec![cluster_service_row()],
                Vec::new(),
            ])),
            Path((17, 404)),
            admin(),
            Extension(test_request_metadata()),
        )
        .await;
        let Err(problem) = result else {
            panic!("a missing member cannot be promoted");
        };
        assert_not_found_problem(problem, "Cluster member 404 not found in service 17");
    }

    #[tokio::test]
    async fn toggle_service_metrics_on_a_missing_service_is_a_404_problem() {
        let result = super::super::metrics_handlers::toggle_service_metrics(
            admin(),
            State(cluster_route_state([Vec::new()])),
            Path(17),
            Json(super::super::metrics_handlers::ToggleServiceMetricsRequest { enabled: true }),
        )
        .await;
        let Err(problem) = result else {
            panic!("a missing service cannot have its metrics enabled");
        };
        assert_not_found_problem(problem, "Service 17 not found");
    }

    /// Query results in order: the ownership guard, `get_service_details`, then
    /// `delete_service` up to the check that finds the link.
    #[tokio::test]
    async fn delete_service_with_linked_projects_is_a_400_problem() {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "delete-linked-service-test",
        ));
        let (service, link) = preview_service(&encryption_service);
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![service.clone()]])
            .append_query_results([vec![link.clone()]])
            .append_query_results([vec![service.clone()]])
            .append_query_results([vec![service.clone()]])
            .append_query_results([vec![service]])
            .append_query_results([Vec::<external_services::Model>::new()])
            .append_query_results([vec![link]])
            .into_connection();
        let state = preview_state(Arc::new(db), encryption_service, vec![99]);

        let result = delete_service(
            State(state),
            Path(17),
            Query(DeleteServiceQuery::default()),
            admin(),
            Extension(test_request_metadata()),
        )
        .await;
        let Err(problem) = result else {
            panic!("a service with linked projects cannot be deleted");
        };
        assert_eq!(
            problem.status_code,
            axum::http::StatusCode::BAD_REQUEST,
            "{problem:?}"
        );
        let detail = problem.body.get("detail").and_then(|v| v.as_str());
        assert!(
            detail.is_some_and(|detail| detail.contains("17") && detail.contains("unlink=true")),
            "{problem:?}"
        );
    }

    /// A custom key holding exactly what deleting and unlinking need.
    fn service_deleter_key() -> temps_auth::AuthContext {
        let user = match test_auth_context_with_role(temps_auth::Role::User).user {
            Some(user) => user,
            None => panic!("session context has a user"),
        };
        temps_auth::AuthContext::new_api_key(
            user,
            None,
            Some(vec![
                temps_auth::Permission::ExternalServicesRead,
                temps_auth::Permission::ExternalServicesWrite,
                temps_auth::Permission::ExternalServicesDelete,
            ]),
            "service-deleter".to_string(),
            31,
        )
    }

    /// The service of `preview_service`, linked to projects 99 and 100.
    fn service_linked_to_two_projects() -> (
        Arc<temps_core::EncryptionService>,
        external_services::Model,
        Vec<project_services::Model>,
    ) {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "delete-unlink-service-test",
        ));
        let (service, link) = preview_service(&encryption_service);
        let mut other = link.clone();
        other.id = 2;
        other.project_id = 100;
        (encryption_service, service, vec![link, other])
    }

    async fn delete_with_unlink(
        state: Arc<AppState>,
        auth: temps_auth::AuthContext,
    ) -> Result<axum::response::Response, Problem> {
        delete_service(
            State(state),
            Path(17),
            Query(DeleteServiceQuery { unlink: true }),
            RequireAuth(auth),
            Extension(test_request_metadata()),
        )
        .await
        .map(IntoResponse::into_response)
    }

    /// Every statement the refused call sent: none may delete or unlink.
    fn assert_nothing_deleted(db: Arc<sea_orm::DatabaseConnection>) {
        let Ok(db) = Arc::try_unwrap(db) else {
            panic!("the handler state still holds the mock database");
        };
        let statements = format!("{:?}", db.into_transaction_log());
        assert!(
            !statements.to_ascii_uppercase().contains("DELETE"),
            "a refused delete must not unlink or delete anything: {statements}"
        );
    }

    /// Before: deleting needed zero links, so a linked service could only be
    /// removed in two steps, the second reachable only by its creator or an
    /// administrator. After: `unlink=true` does both, but only for a caller
    /// allowed to unlink every linked project. Access to one is not enough,
    /// and nothing is deleted or audited when refused.
    #[tokio::test]
    async fn delete_with_unlink_needs_write_on_every_linked_project() {
        let (encryption_service, service, links) = service_linked_to_two_projects();
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            // The ownership guard: the service and its links.
            .append_query_results([vec![service]])
            .append_query_results([links.clone()])
            // The projects the delete would unlink.
            .append_query_results([links])
            .into_connection();
        let db = Arc::new(db);
        let state = preview_state(db.clone(), encryption_service, vec![99]);

        let Err(problem) = delete_with_unlink(state, service_deleter_key()).await else {
            panic!("a key without access to project 100 must not unlink it");
        };
        assert_eq!(
            problem.status_code,
            axum::http::StatusCode::FORBIDDEN,
            "{problem:?}"
        );
        assert_nothing_deleted(db);
    }

    /// A key scoped to one project cannot unlink a service from another one,
    /// even when its user could.
    #[tokio::test]
    async fn delete_with_unlink_refuses_a_key_scoped_to_one_of_the_projects() {
        let (encryption_service, service, links) = service_linked_to_two_projects();
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            // A scoped key's guard checks the link to its own project.
            .append_query_results([vec![links[0].clone()]])
            .append_query_results([links])
            .append_query_results([vec![service]])
            .into_connection();
        let db = Arc::new(db);
        let state = preview_state(db.clone(), encryption_service, vec![99, 100]);
        let key = service_deleter_key().with_api_key_scope(Some(temps_auth::ApiKeyScope {
            project_id: 99,
            environment_id: None,
        }));

        let Err(problem) = delete_with_unlink(state, key).await else {
            panic!("a key scoped to project 99 must not unlink project 100");
        };
        assert_eq!(
            problem.status_code,
            axum::http::StatusCode::FORBIDDEN,
            "{problem:?}"
        );
        assert!(
            problem
                .body
                .get("type")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t.ends_with("cross-project-access-denied")),
            "{problem:?}"
        );
        assert_nothing_deleted(db);
    }

    /// A key without `external_services:delete` is refused before anything
    /// is read, with or without `unlink`.
    #[tokio::test]
    async fn delete_service_refuses_a_key_without_external_services_delete() {
        let (encryption_service, _, _) = service_linked_to_two_projects();
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let state = preview_state(Arc::new(db), encryption_service, vec![99, 100]);
        let user = match test_auth_context_with_role(temps_auth::Role::User).user {
            Some(user) => user,
            None => panic!("session context has a user"),
        };
        let key = temps_auth::AuthContext::new_api_key(
            user,
            None,
            Some(vec![temps_auth::Permission::ExternalServicesWrite]),
            "no-delete".to_string(),
            32,
        );
        let Err(problem) = delete_with_unlink(state, key).await else {
            panic!("deleting needs external_services:delete");
        };
        assert_eq!(
            problem.status_code,
            axum::http::StatusCode::FORBIDDEN,
            "{problem:?}"
        );
    }

    /// The bug class: the words in a message used to pick the status.
    #[test]
    fn cluster_routes_classify_by_variant_not_by_message() {
        use crate::services::ExternalServiceError as E;

        for (error, want) in [
            // A refusal that happens to say "not found" is still a refusal.
            (
                E::ParameterValidationFailed {
                    service_id: 1,
                    reason: "replica not found in the monitor".to_string(),
                },
                axum::http::StatusCode::BAD_REQUEST,
            ),
            // A failure on our side that says "not found" is still a failure.
            (
                E::InternalError {
                    reason: "Monitor's node 3 not found".to_string(),
                },
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                E::ClusterMemberNotFound {
                    service_id: 1,
                    member_id: 2,
                },
                axum::http::StatusCode::NOT_FOUND,
            ),
            (
                E::NodeNotFound {
                    service_id: 1,
                    node_id: 2,
                },
                axum::http::StatusCode::NOT_FOUND,
            ),
            (
                E::ServiceNotFound { id: 1 },
                axum::http::StatusCode::NOT_FOUND,
            ),
            // Its message says "Cannot remove", which used to be a 400.
            (
                E::ClusterMemberProvisioning {
                    service_id: 1,
                    action: "remove a member from",
                    container_name: "postgres-ha-1".to_string(),
                    status: "creating".to_string(),
                },
                axum::http::StatusCode::CONFLICT,
            ),
        ] {
            assert_eq!(
                cluster_operation_problem(&error, "do a thing").status_code,
                want,
                "{error}"
            );
        }
    }

    fn preview_state(
        db: Arc<sea_orm::DatabaseConnection>,
        encryption_service: Arc<temps_core::EncryptionService>,
        allowed_project_ids: Vec<i32>,
    ) -> Arc<AppState> {
        // Never asked to reach a daemon: the preview only reads stored
        // parameters, so these tests run on hosts without Docker.
        let docker = Arc::new(
            bollard::Docker::connect_with_http(
                "http://127.0.0.1:1",
                1,
                bollard::API_DEFAULT_VERSION,
            )
            .expect("a lazily connecting client"),
        );
        let manager = Arc::new(crate::services::ExternalServiceManager::new(
            db.clone(),
            encryption_service,
            docker,
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        ));
        Arc::new(AppState {
            external_service_manager: manager.clone(),
            data_import_service: crate::handlers::types::test_support::data_import_service(
                manager.clone(),
                db.clone(),
            ),
            sensitive_action_authorizer:
                crate::handlers::types::test_support::allow_sensitive_actions(),
            audit_service: Arc::new(RecordingAuditLogger::default()),
            query_service: Arc::new(crate::QueryService::new(manager)),
            health_monitor: None,
            metrics_store: None,
            worker_metrics_status: None,
            db: db.clone(),
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(db)),
            config_service: None,
            telemetry: Arc::new(temps_core::NoopTelemetryReporter),
            project_access_checker: Some(Arc::new(TestProjectAccessChecker {
                allowed_project_ids,
                fail: false,
            })),
            application_network_reconciler: None,
            notification_service: Arc::new(crate::handlers::types::StaticNotificationService {
                destinations: Some(0),
            }),
        })
    }

    #[tokio::test]
    async fn data_import_writes_require_a_write_grant_on_a_linked_project() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        // The same instance-level User can read both projects but only
        // write project 7. An unconfirmed replacement must reach validation
        // for that writer and be denied earlier for the viewer.
        let start = "/external-services/17/data-imports";
        let cancel = "/external-services/17/data-imports/42/cancel";
        let replacement = r#"{"source_url":"postgres://db.example.invalid/app","target_database":"app","replace":true}"#;
        for (project_id, path, body, expected) in [
            (99, start, replacement, StatusCode::FORBIDDEN),
            (99, cancel, "", StatusCode::FORBIDDEN),
            (7, start, replacement, StatusCode::BAD_REQUEST),
        ] {
            let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
                "data-import-project-role-test",
            ));
            let (service, mut link) = preview_service(&encryption);
            link.project_id = project_id;
            let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![service]])
                .append_query_results([vec![link]])
                .into_connection();
            let mut state = preview_state(Arc::new(db), encryption, vec![project_id]);
            Arc::get_mut(&mut state)
                .expect("fresh state")
                .project_access_checker = Some(Arc::new(NarrowedServiceAccessChecker));
            let app = crate::handlers::data_import_handlers::configure_routes().with_state(state);
            let request = Request::post(path)
                .header("content-type", "application/json")
                .extension(test_auth_context_with_role(temps_auth::Role::User))
                .extension(test_request_metadata())
                .body(Body::from(body))
                .expect("data import request");
            let response = app.oneshot(request).await.expect("data import response");
            assert_eq!(response.status(), expected, "project {project_id}, {path}");
        }
    }

    #[tokio::test]
    async fn masked_env_preview_rejects_user_without_linked_project_access() {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "masked-env-preview-denied-test",
        ));
        let (service, link) = preview_service(&encryption_service);
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // 1: assert_service_owned_by_caller's existence check
                .append_query_results([vec![service]])
                // 2: assert_service_owned_by_caller's linked-projects lookup
                .append_query_results([vec![link]])
                // Nothing further: the preview itself must never be built.
                .into_connection(),
        );
        let state = preview_state(db, encryption_service, vec![7]);

        let result = get_service_preview_environment_variables_masked(
            State(state),
            Path(17),
            RequireAuth(test_auth_context_with_role(temps_auth::Role::User)),
        )
        .await;
        let error = match result {
            Ok(_) => panic!("a service linked only to an inaccessible project must not preview"),
            Err(error) => error,
        };

        assert_eq!(error.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn masked_env_preview_allows_user_with_linked_project_access() {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "masked-env-preview-allowed-test",
        ));
        let (service, link) = preview_service(&encryption_service);
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // 1-2: assert_service_owned_by_caller
                .append_query_results([vec![service.clone()]])
                .append_query_results([vec![link]])
                // 3: get_environment_variables' service fetch
                .append_query_results([vec![service.clone()]])
                // 4: get_service_parameters' service fetch
                .append_query_results([vec![service]])
                .into_connection(),
        );
        let state = preview_state(db, encryption_service, vec![99]);

        let response = get_service_preview_environment_variables_masked(
            State(state),
            Path(17),
            RequireAuth(test_auth_context_with_role(temps_auth::Role::User)),
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "a caller with access to the linked project should preview, got {}",
                error.into_response().status()
            )
        })
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("preview response body should be readable");
        let preview: HashMap<String, String> =
            serde_json::from_slice(&body).expect("preview response should be JSON");
        assert!(
            !preview.is_empty(),
            "the authorized preview should list the service's variables"
        );
        assert!(
            preview
                .values()
                .all(|value| !value.contains("preview-secret")),
            "the preview must keep the password masked: {preview:?}"
        );
    }

    #[test]
    fn cluster_member_mutations_reject_deployment_tokens_and_check_ownership() {
        let source = include_str!("handlers.rs");
        for handler_name in [
            "retry_cluster",
            "add_cluster_member",
            "remove_cluster_member",
            "promote_cluster_member",
        ] {
            let fn_start = source
                .find(&format!("async fn {handler_name}("))
                .unwrap_or_else(|| panic!("{handler_name} handler not found in source"));
            let after_start = &source[fn_start + 1..];
            let next_fn_offset = after_start.find("async fn ").unwrap_or(after_start.len());
            let body = &source[fn_start..fn_start + 1 + next_fn_offset];
            assert!(
                body.contains("deny_deployment_token!(auth)"),
                "{handler_name} must reject deployment tokens"
            );
            assert!(
                body.contains("assert_service_permission_for_caller(")
                    && body.contains("temps_auth::Permission::ExternalServicesWrite"),
                "{handler_name} must verify the caller may change service {{id}} in its project"
            );
        }
    }

    /// CodeRabbit on #2287: a deletion whose alarms could not record the
    /// service answers 503, says nothing was deleted and names the service.
    #[test]
    fn an_unprepared_deletion_answers_503() {
        let problem = super::deletion_not_prepared(42);
        assert_eq!(
            problem.status_code,
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("service 42") && detail.contains("Nothing was deleted"),
            "{detail}"
        );
    }
}
