// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use super::audit::{
    ContainerActionAudit, ContainerEnvironmentVariableRevealedAudit, DeploymentCancelledAudit,
    DeploymentPausedAudit, DeploymentPromotedAudit, DeploymentResumedAudit,
    DeploymentRollbackAudit, DeploymentTeardownAudit, EnvironmentTeardownAudit,
};
use super::lifecycle_task::run_to_completion;
use super::types::AppState;
use axum::Router;
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Extension, Path, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{delete, get, post},
    Json,
};
use futures::stream::{self, StreamExt};
use futures::SinkExt;
use temps_auth::RequireAuth;
use temps_auth::{
    permission_guard, project_access_guard, project_permission_guard, project_scope_guard,
    require_sensitive_action,
};
use temps_config::AppSettings;
use temps_core::{AuditContext, PublicHostnameStrategy, RequestMetadata, SensitiveAction};
use tracing::{debug, error, info, warn};
use utoipa::OpenApi;

use crate::handlers::failure_report::*;
use crate::handlers::types::{
    ActivityDay, ActivityGraphQuery, ActivityGraphResponse, AssetCachePurgeResponse,
    ContainerActionResponse, ContainerDetailResponse, ContainerEnvironmentVariableValueResponse,
    ContainerHistoryEntry, ContainerHistoryListResponse, ContainerHistoryQuery,
    ContainerInfoResponse, ContainerListResponse, ContainerLogsQuery, ContainerMetricHistoryPoint,
    ContainerMetricsHistoryQuery, ContainerMetricsResponse, DeploymentContainerLogContentResponse,
    DeploymentContainerLogResponse, DeploymentContainerLogsListResponse, DeploymentJobResponse,
    DeploymentJobsResponse, DeploymentListResponse, DeploymentResponse, DeploymentStateResponse,
    EnvVarResponse, FailureReportPreviewResponse, LastDeploymentResponse,
    LatestDeploymentMediaResponse, LatestDeploymentMediaResponseItem,
    ManagedEnvironmentVariablesQuery, PromoteDeploymentRequest, ResourceLimitsResponse,
    SendFailureReportRequest,
};
use crate::services::{
    managed_environment_variables, ManagedEnvironmentVariable, ManagedEnvironmentVariableSource,
};
use temps_core::problemdetails;
use temps_core::problemdetails::Problem;
use temps_core::websocket_origin::validate_websocket_origin;

// Handlers whose path contains a project ID enforce both authorization
// dimensions: the caller's permission and the credential's project scope.
// Deployment tokens currently cannot satisfy the read permissions below, but
// the explicit scope guard preserves isolation if those permissions are ever
// bridged to project-scoped credentials.
fn public_url_for_hostname(settings: &AppSettings, hostname: &str, proxy_port: u16) -> String {
    let (protocol, port) = if let Some(ref external_url) = settings.external_url {
        if let Ok(parsed) = url::Url::parse(external_url) {
            (parsed.scheme().to_string(), parsed.port())
        } else if external_url.starts_with("http://") {
            ("http".to_string(), None)
        } else {
            ("https".to_string(), None)
        }
    } else {
        // Match DeploymentService::compute_environment_url: when no external
        // URL is configured, the public endpoint is the local HTTP proxy and
        // its configured listener port, not implicit HTTPS on port 443.
        ("http".to_string(), Some(proxy_port))
    };

    let port =
        port.filter(|p| !((protocol == "https" && *p == 443) || (protocol == "http" && *p == 80)));

    match port {
        Some(port) => format!("{}://{}:{}", protocol, hostname, port),
        None => format!("{}://{}", protocol, hostname),
    }
}

fn require_container_environment_reveal(auth: &temps_auth::AuthContext) -> Result<(), Problem> {
    permission_guard!(auth, EnvironmentsRead);
    permission_guard!(auth, SecretsRead);
    Ok(())
}

/// Every public Compose route URL of an environment, one per configured public
/// port, in `public_ports` order.
fn public_compose_route_urls(
    settings: &AppSettings,
    strategy: PublicHostnameStrategy,
    environment: &str,
    public_ports: &[temps_entities::preset::ComposePublicPort],
    proxy_port: u16,
) -> Vec<crate::handlers::types::ServicePublicUrl> {
    let labels = temps_entities::preset::compose_public_route_labels(public_ports);
    public_ports
        .iter()
        .zip(&labels)
        .enumerate()
        .map(|(index, (port, label))| {
            // The route table uses the first public port as the environment's
            // main backend. Its Visit link must therefore use the same stable
            // environment hostname as deployment links. Every other public
            // port keeps its explicit per-route hostname.
            let hostname = if index == 0 {
                strategy.environment_hostname(&settings.preview_domain, environment)
            } else {
                strategy.service_hostname(&settings.preview_domain, environment, label)
            };
            crate::handlers::types::ServicePublicUrl {
                service: port.service.clone(),
                port: port.port,
                url: public_url_for_hostname(settings, &hostname, proxy_port),
            }
        })
        .collect()
}

/// Every public URL of one Compose service, in `public_ports` order.
fn public_compose_service_urls(
    settings: &AppSettings,
    strategy: PublicHostnameStrategy,
    environment: &str,
    service: &str,
    public_ports: &[temps_entities::preset::ComposePublicPort],
    proxy_port: u16,
) -> Vec<crate::handlers::types::ServicePublicUrl> {
    public_compose_route_urls(settings, strategy, environment, public_ports, proxy_port)
        .into_iter()
        .filter(|route| route.service == service)
        .collect()
}

/// Build deployment responses with their environment's public Compose service
/// URLs, so deployment views list every public service port and not just the
/// primary environment URL.
async fn deployment_responses_with_service_urls(
    state: &AppState,
    project_id: i32,
    deployments: Vec<crate::services::types::Deployment>,
) -> Result<Vec<DeploymentResponse>, Problem> {
    let mut responses: Vec<DeploymentResponse> = deployments
        .into_iter()
        .map(DeploymentResponse::from_service_deployment)
        .collect();
    let mut environment_ids: Vec<i32> = responses
        .iter()
        .map(|response| response.environment_id)
        .collect();
    environment_ids.sort_unstable();
    environment_ids.dedup();

    let context = state
        .deployment_service
        .compose_public_url_context(project_id, &environment_ids)
        .await?;
    if context.public_ports.is_empty() {
        return Ok(responses);
    }
    let strategy = state
        .hostname_resolver
        .strategy_for(&context.app_settings.preview_domain)
        .await;
    let proxy_port = state.config_service.proxy_port();
    for response in &mut responses {
        if let Some(subdomain) = context.environment_subdomains.get(&response.environment_id) {
            response.environment.service_urls = public_compose_route_urls(
                &context.app_settings,
                strategy,
                subdomain,
                &context.public_ports,
                proxy_port,
            );
        }
    }
    Ok(responses)
}

async fn deployment_response_with_service_urls(
    state: &AppState,
    project_id: i32,
    deployment: crate::services::types::Deployment,
) -> Result<DeploymentResponse, Problem> {
    let mut responses =
        deployment_responses_with_service_urls(state, project_id, vec![deployment]).await?;
    Ok(responses.remove(0))
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_last_deployment,
        get_latest_deployment_media,
        get_project_deployments,
        get_deployment,
        get_deployment_jobs,
        get_deployment_job_logs,
        tail_deployment_job_logs,
        get_failure_report_preview,
        send_failure_report,
        list_deployment_container_logs,
        get_deployment_container_log_content,
        rollback_to_deployment,
        promote_deployment,
        pause_deployment,
        resume_deployment,
        cancel_deployment,
        teardown_deployment,
        teardown_environment,
        list_containers,
        list_container_history,
        get_container_logs_by_id,
        get_container_logs,
        get_container_detail,
        get_container_environment_variable,
        stop_container,
        start_container,
        restart_container,
        get_container_metrics,
        get_container_metrics_history,
        stream_container_metrics,
        get_activity_graph,
        list_managed_environment_variables,
        purge_asset_cache,
        purge_environment_asset_cache
    ),
    components(schemas(
        AssetCachePurgeResponse,
        DeploymentListResponse,
        DeploymentResponse,
        crate::services::DeploymentFailureInfo,
        crate::services::DeploymentFailureStage,
        crate::services::DeploymentFailureCode,
        crate::services::FailureSettingsSection,
        crate::services::entrypoint_capability::SuggestedFix,
        temps_workload::ContainerCapability,
        LastDeploymentResponse,
        LatestDeploymentMediaResponse,
        LatestDeploymentMediaResponseItem,
        DeploymentStateResponse,
        DeploymentJobsResponse,
        DeploymentJobResponse,
        ContainerLogsQuery,
        GetDeploymentsParams,
        ContainerListResponse,
        ContainerInfoResponse,
        ContainerDetailResponse,
        crate::handlers::types::ServicePublicUrl,
        ContainerEnvironmentVariableValueResponse,
        EnvVarResponse,
        ResourceLimitsResponse,
        ContainerMetricsResponse,
        ContainerMetricsHistoryQuery,
        ContainerMetricHistoryPoint,
        ContainerHistoryEntry,
        ContainerHistoryListResponse,
        ContainerActionResponse,
        ActivityGraphQuery,
        ActivityGraphResponse,
        ActivityDay,
        PromoteDeploymentRequest,
        DeploymentContainerLogResponse,
        DeploymentContainerLogsListResponse,
        DeploymentContainerLogContentResponse,
        FailureReportPreviewResponse,
        SendFailureReportRequest,
        ManagedEnvironmentVariable,
        ManagedEnvironmentVariableSource
    )),
    info(
        title = "Deployments API",
        description = "API endpoints for managing deployments, containers, and logs. \
        Provides deployment lifecycle management including rollbacks, pausing/resuming, \
        real-time log streaming, and container management (start/stop/restart).",
        version = "1.0.0"
    )
)]
pub struct DeploymentsApiDoc;

pub fn configure_routes() -> Router<Arc<super::types::AppState>> {
    Router::new()
        .route(
            "/deployments/managed-environment-variables",
            get(list_managed_environment_variables),
        )
        // Deployment management
        .route("/projects/{id}/last-deployment", get(get_last_deployment))
        .route(
            "/deployments/latest-media",
            get(get_latest_deployment_media),
        )
        .route("/projects/{id}/deployments", get(get_project_deployments))
        .route(
            "/projects/{project_id}/deployments/{deployment_id}",
            get(get_deployment),
        )
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/jobs",
            get(get_deployment_jobs),
        )
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/jobs/{job_id}/logs/tail",
            get(tail_deployment_job_logs),
        )
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/jobs/{job_id}/logs",
            get(get_deployment_job_logs),
        )
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/jobs/{job_id}/failure-report",
            get(get_failure_report_preview).post(send_failure_report),
        )
        // Historical (captured) container logs for previous deployments. These
        // survive teardown so users can read the logs of a container that no
        // longer exists (e.g. "web-2" from a few days ago).
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/container-logs",
            get(list_deployment_container_logs),
        )
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/container-logs/{log_id}",
            get(get_deployment_container_log_content),
        )
        // Deployment operations
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/rollback",
            post(rollback_to_deployment),
        )
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/promote",
            post(promote_deployment),
        )
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/pause",
            post(pause_deployment),
        )
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/resume",
            post(resume_deployment),
        )
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/cancel",
            post(cancel_deployment),
        )
        .route(
            "/projects/{project_id}/deployments/{deployment_id}/teardown",
            delete(teardown_deployment),
        )
        // Environment operations
        .route(
            "/projects/{project_id}/environments/{env_id}/teardown",
            delete(teardown_environment),
        )
        // Asset cache
        .route(
            "/projects/{project_id}/asset-cache",
            delete(purge_asset_cache),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/asset-cache",
            delete(purge_environment_asset_cache),
        )
        // Analytics
        .route("/deployments/activity-graph", get(get_activity_graph))
        // Container management
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers",
            get(list_containers),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/logs",
            get(get_container_logs_by_id),
        )
        // Legacy container logs endpoint (deprecated)
        .route(
            "/projects/{project_id}/environments/{environment_id}/container-logs",
            get(get_container_logs),
        )
        // Container management endpoints
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}",
            get(get_container_detail),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/environment/{variable_name}",
            get(get_container_environment_variable),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/stop",
            post(stop_container),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/start",
            post(start_container),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/restart",
            post(restart_container),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/metrics",
            get(get_container_metrics),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/container-history",
            get(list_container_history),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/metrics/history",
            get(get_container_metrics_history),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/metrics/stream",
            get(stream_container_metrics),
        )
        // Container exec and terminal
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/exec",
            post(super::container_exec::exec_command),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/terminal",
            get(super::container_exec::container_terminal),
        )
}

/// List the environment variables generated by Temps for a deployment preset.
/// Values are never returned because credentials are created only when a
/// deployment is planned and must remain write-only.
#[utoipa::path(
    get,
    path = "/deployments/managed-environment-variables",
    tag = "Deployments",
    params(ManagedEnvironmentVariablesQuery),
    responses(
        (status = 200, description = "Platform-managed environment variable metadata", body = Vec<ManagedEnvironmentVariable>),
        (status = 400, description = "Unknown deployment preset"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Missing project creation permission")
    ),
    security(("bearer_auth" = []))
)]
async fn list_managed_environment_variables(
    RequireAuth(auth): RequireAuth,
    Query(query): Query<ManagedEnvironmentVariablesQuery>,
) -> Result<Json<Vec<ManagedEnvironmentVariable>>, Problem> {
    permission_guard!(auth, ProjectsCreate);
    let preset = query.preset.parse().map_err(|_| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Unknown Deployment Preset")
            .with_detail(format!(
                "'{}' is not a supported deployment preset",
                query.preset
            ))
    })?;
    Ok(Json(managed_environment_variables(preset)))
}

impl From<crate::services::services::DeploymentError> for Problem {
    fn from(err: crate::services::services::DeploymentError) -> Self {
        use crate::services::services::DeploymentError;
        match err {
            DeploymentError::QueueError(msg) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Queue Error")
                    .with_detail(msg)
            }
            DeploymentError::DatabaseConnectionError(reason) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Connection Error")
                    .with_detail(reason)
            }
            DeploymentError::NotFound(msg) => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Deployment Not Found")
                .with_detail(msg),
            // ADR 045: the caller may deploy this project in general, but not
            // this one — its containers run as host root. An admin sending the
            // same request succeeds, so 403, not 400.
            DeploymentError::DockerSocketDeployRequiresAdmin { .. } => {
                problemdetails::new(StatusCode::FORBIDDEN)
                    .with_title("Host Docker Access Deployment Requires An Admin")
                    .with_detail(err.to_string())
            }
            DeploymentError::DatabaseError { reason } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(reason)
            }
            DeploymentError::InvalidInput(msg) => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Input")
                .with_detail(msg),
            DeploymentError::InvalidDeploymentState(msg) => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Deployment State")
                    .with_detail(msg)
            }
            DeploymentError::DeploymentStateConflict { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Deployment State Conflict")
                    .with_detail(err.to_string())
            }
            // The request is well-formed, but the artifact it would reuse
            // is gone: the deployment's state does not allow it, not a fault.
            DeploymentError::RollbackImageMissing { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Rollback Image Missing")
                    .with_detail(err.to_string())
            }
            DeploymentError::MicroVmReplicaCannotBePaused { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Deployment Cannot Be Paused")
                    .with_detail(err.to_string())
            }
            DeploymentError::DeploymentPauseIncomplete { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Pause Incomplete")
                    .with_detail(err.to_string())
            }
            DeploymentError::PipelineError(msg) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Pipeline Error")
                    .with_detail(msg)
            }
            DeploymentError::DeploymentError(msg) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Error")
                    .with_detail(msg)
            }
            DeploymentError::InvalidBundlePath { path, reason } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Bundle Path")
                    .with_detail(format!("Bundle path '{path}' is invalid: {reason}"))
            }
            DeploymentError::ContainerOperation {
                container_id,
                operation,
                location,
                reason,
            } => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Container Operation Failed")
                .with_detail(format!(
                    "Container {operation} failed for {container_id} on {location}: {reason}"
                )),
            // Never a 500: this host structurally cannot run containers, and
            // the single shared mapping in `temps_core` carries the remedy.
            DeploymentError::DockerUnavailable(ref error) => Problem::from(error),
            DeploymentError::ContainerExecTimeout {
                container_id,
                timeout_seconds,
            } => problemdetails::new(StatusCode::GATEWAY_TIMEOUT)
                .with_title("Container Exec Timeout")
                .with_detail(format!(
                    "Container exec for {container_id} timed out after {timeout_seconds} seconds"
                )),
            // Same response the other external-hosting refusals give
            // (`refuse_external_project`): the request is well-formed, but
            // the project's state does not allow it.
            DeploymentError::ProjectHostedExternally { reason, .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_type("https://temps.sh/probs/project-hosted-externally")
                    .with_title("Project Runs Outside Temps")
                    .with_detail(reason)
            }
            error @ (DeploymentError::AssetOriginNotFound { .. }
            | DeploymentError::AssetOriginCycle { .. }
            | DeploymentError::EnvironmentResolution(_)) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Configuration Error")
                    .with_detail(error.to_string())
            }
            DeploymentError::ReplicaRetire(ref error) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Replica Retirement Failed")
                    .with_detail(error.to_string())
            }
            DeploymentError::DeploymentNumberAllocation { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Number Allocation Failed")
                    .with_detail(err.to_string())
            }
            DeploymentError::DeclaredSecretsUnreadable { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Declared Secrets Unreadable")
                    .with_detail(err.to_string())
            }
            DeploymentError::DeclaredSecretsPlannerMissing { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Declared Secrets Unavailable")
                    .with_detail(err.to_string())
            }
            DeploymentError::JobContainerUnreadable { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Container Unreadable")
                    .with_detail(err.to_string())
            }
            // Fixed by renaming the variable the detail names, not by a retry.
            DeploymentError::JobVariablesUndeliverable { .. } => {
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_title("Variables Cannot Be Delivered as Files")
                    .with_detail(err.to_string())
            }
            DeploymentError::Other(msg) => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Internal Server Error")
                .with_detail(msg),
        }
    }
}

/// Get the last deployment for a specific project
///
/// A project that exists but has never been deployed answers 200 with
/// `deployment: null`; only an unknown project is a 404.
#[utoipa::path(
    tag = "Deployments",
    get,
    params(
        ("id" = i32, Path, description = "Project ID")
    ),
    responses(
        (status = 200, description = "Last deployment, or `deployment: null` when the project has no deployments yet", body = LastDeploymentResponse),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    path = "/projects/{id}/last-deployment"
)]
pub async fn get_last_deployment(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, id);
    project_access_guard!(auth, id, state.project_access_checker);

    debug!("Getting last deployment for project with id: {}", id);
    let deployment = match state.deployment_service.get_last_deployment(id).await? {
        Some(deployment) => {
            Some(deployment_response_with_service_urls(&state, id, deployment).await?)
        }
        None => None,
    };
    Ok(Json(LastDeploymentResponse { deployment }).into_response())
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
pub struct LatestDeploymentMediaQuery {
    /// Comma-separated project IDs. At most 100 IDs are accepted.
    pub project_ids: String,
}

fn parse_project_ids(project_ids: &str) -> Result<Vec<i32>, Problem> {
    let mut ids = Vec::new();
    for value in project_ids.split(',').map(str::trim) {
        let project_id = value.parse::<i32>().map_err(|_| {
            problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Parameters")
                .with_detail(format!("'{value}' is not a valid project ID"))
        })?;
        if !ids.contains(&project_id) {
            ids.push(project_id);
        }
    }
    if ids.is_empty() {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Parameters")
            .with_detail("project_ids must contain at least one project ID"));
    }
    if ids.len() > 100 {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Parameters")
            .with_detail("Maximum 100 project IDs allowed"));
    }
    Ok(ids)
}

/// Get the latest deployment URL and screenshot location for multiple projects.
#[utoipa::path(
    tag = "Deployments",
    get,
    path = "/deployments/latest-media",
    params(LatestDeploymentMediaQuery),
    responses(
        (status = 200, description = "Latest deployment media keyed by project ID", body = LatestDeploymentMediaResponse),
        (status = 400, description = "Invalid project IDs", body = temps_core::problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permission or project access", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = temps_core::problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_latest_deployment_media(
    State(state): State<Arc<AppState>>,
    Query(query): Query<LatestDeploymentMediaQuery>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    let project_ids = parse_project_ids(&query.project_ids)?;
    for project_id in &project_ids {
        project_permission_guard!(
            auth,
            DeploymentsRead,
            *project_id,
            state.project_access_checker
        );
        project_scope_guard!(auth, *project_id);
    }

    let projects = state
        .deployment_service
        .get_latest_deployment_media(&project_ids)
        .await?
        .into_iter()
        .map(|media| {
            (
                media.project_id.to_string(),
                LatestDeploymentMediaResponseItem::from(media),
            )
        })
        .collect();

    Ok(Json(LatestDeploymentMediaResponse { projects }))
}

use super::types::GetDeploymentsParams;

// Update the OpenAPI documentation
#[utoipa::path(
    tag = "Deployments",
    path = "/projects/{id}/deployments",
    get,
    tag = "Projects",
    params(
        ("id" = i32, Path, description = "Project ID"),
        ("page" = Option<i64>, Query, description = "Page number"),
        ("per_page" = Option<i64>, Query, description = "Items per page"),
        ("environment_id" = Option<i32>, Query, description = "Environment ID filter")
    ),
    responses(
        (status = 200, description = "List of deployments", body = DeploymentListResponse),
        (status = 404, description = "Project not found")
    )
)]
pub async fn get_project_deployments(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Query(params): Query<GetDeploymentsParams>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, id);
    project_access_guard!(auth, id, state.project_access_checker);

    let list_response = state
        .deployment_service
        .get_project_deployments(id, params.page, params.per_page, params.environment_id)
        .await?;

    let deployment_responses =
        deployment_responses_with_service_urls(&state, id, list_response.deployments).await?;

    let response = DeploymentListResponse {
        deployments: deployment_responses,
        total: list_response.total,
        page: list_response.page,
        per_page: list_response.per_page,
    };

    Ok(Json(response).into_response())
}

/// Get a specific deployment by ID for a project (identified by ID or slug)
#[utoipa::path(
    tag = "Deployments",
    get,
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("deployment_id" = i32, Path, description = "Deployment ID")
    ),
    responses(
        (status = 200, description = "Deployment details", body = DeploymentResponse),
        (status = 404, description = "Project or deployment not found"),
        (status = 500, description = "Internal server error")
    ),
    path = "/projects/{project_id}/deployments/{deployment_id}"
)]
pub async fn get_deployment(
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    debug!(
        "Getting deployment {} for project: {}",
        deployment_id, project_id
    );

    let deployment = state
        .deployment_service
        .get_deployment(project_id, deployment_id)
        .await?;
    let response = deployment_response_with_service_urls(&state, project_id, deployment).await?;
    Ok(Json(response).into_response())
}

// Add the new route handler

#[utoipa::path(
    tag = "Deployments",
    post,
    path = "/projects/{project_id}/deployments/{deployment_id}/rollback",
    tag = "Projects",
    responses(
        (status = 200, description = "Rollback initiated successfully", body = DeploymentResponse),
        (status = 400, description = "The deployment cannot be rolled back to in its current state"),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "Missing permission or project access"),
        (status = 404, description = "Project or deployment not found"),
        (status = 409, description = "The deployment's image is no longer on this server and it records no commit to rebuild it from"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("deployment_id" = i32, Path, description = "Deployment ID to rollback to")
    )
)]
pub async fn rollback_to_deployment(
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        state.project_access_checker
    );
    state
        .deployment_service
        .ensure_project_hosted_locally(project_id)
        .await?;

    // ADR 045: a project that holds host Docker access may only be
    // deployed — in any direction — by an instance admin.
    let caller = temps_core::docker_socket_grant::DeployCaller::from_instance_admin(
        auth.is_instance_admin(),
    );
    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };

    // A rollback waits for the new container's health check inside the
    // request. Run it detached so a client disconnect (a CLI timeout, a closed
    // tab) cannot drop it half-way and leave the deployment `running` forever
    // with its container behind (#1802).
    let task_state = state.clone();
    let deployment = run_detached("rollback", project_id, deployment_id, async move {
        let deployment = task_state
            .deployment_service
            .rollback_to_deployment_as(project_id, deployment_id, caller)
            .await
            .map_err(|error| {
                warn!(
                    project_id,
                    deployment_id,
                    %error,
                    "Rollback failed"
                );
                Problem::from(error)
            })?;

        let audit = DeploymentRollbackAudit {
            context: audit_context,
            project_id,
            deployment_id,
        };
        if let Err(e) = task_state.audit_service.create_audit_log(&audit).await {
            error!(
                project_id,
                deployment_id, "Failed to create rollback audit log: {}", e
            );
        }
        Ok(deployment)
    })
    .await?;

    Ok(Json(DeploymentResponse::from_service_deployment(
        deployment,
    )))
}

/// Run a lifecycle operation (rollback, promotion) on its own task and await it.
///
/// Axum drops the handler future when the client disconnects. These operations
/// start a container and wait for its health check before they record the
/// outcome, so being dropped half-way leaves a deployment `running` with no
/// job driving it and a container nobody owns. A spawned task is not cancelled
/// when its `JoinHandle` is dropped: the operation runs to completion (or fails
/// and cleans up) whether or not anyone is still waiting for the answer. The
/// task logs its own failure, because after a disconnect nobody else will.
async fn run_detached<T, F>(
    operation: &'static str,
    project_id: i32,
    deployment_id: i32,
    work: F,
) -> Result<T, Problem>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, Problem>> + Send + 'static,
{
    match tokio::spawn(work).await {
        Ok(result) => result,
        Err(join_error) => {
            error!(
                project_id,
                deployment_id,
                operation,
                %join_error,
                "Deployment lifecycle task did not finish"
            );
            Err(temps_core::error_builder::internal_server_error()
                .title("Deployment operation failed")
                // The panic payload is internal; it is in the log above, not
                // in the response.
                .detail(format!(
                    "The {operation} of deployment {deployment_id} in project {project_id} \
                     stopped unexpectedly; the server log has the cause"
                ))
                .build())
        }
    }
}

/// Promote a deployment to another environment
///
/// Creates a new deployment in the target environment using the source deployment's
/// Docker image. Useful for promoting a validated preview/staging deployment to production.
#[utoipa::path(
    tag = "Deployments",
    post,
    path = "/projects/{project_id}/deployments/{deployment_id}/promote",
    request_body = PromoteDeploymentRequest,
    responses(
        (status = 200, description = "Promotion initiated successfully", body = DeploymentResponse),
        (status = 400, description = "Invalid deployment state for promotion"),
        (status = 404, description = "Project, deployment, or target environment not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("deployment_id" = i32, Path, description = "Source deployment ID to promote")
    )
)]
pub async fn promote_deployment(
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<PromoteDeploymentRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        state.project_access_checker
    );
    state
        .deployment_service
        .ensure_project_hosted_locally(project_id)
        .await?;

    info!(
        "Promoting deployment {} to environment {} (project {})",
        deployment_id, request.target_environment_id, project_id
    );

    let caller = temps_core::docker_socket_grant::DeployCaller::from_instance_admin(
        auth.is_instance_admin(),
    );
    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    let target_environment_id = request.target_environment_id;

    // Same as rollback: the promotion health-checks the new container inside
    // the request, so it must not be dropped when the client goes away.
    let task_state = state.clone();
    let deployment = run_detached("promotion", project_id, deployment_id, async move {
        let deployment = task_state
            .deployment_service
            .promote_deployment_as(project_id, deployment_id, target_environment_id, caller)
            .await
            .map_err(|error| {
                warn!(
                    project_id,
                    deployment_id,
                    target_environment_id,
                    %error,
                    "Promotion failed"
                );
                Problem::from(error)
            })?;

        let audit = DeploymentPromotedAudit {
            context: audit_context,
            project_id,
            source_deployment_id: deployment_id,
            target_environment_id,
        };
        if let Err(e) = task_state.audit_service.create_audit_log(&audit).await {
            error!(
                project_id,
                deployment_id, "Failed to create promotion audit log: {}", e
            );
        }
        Ok(deployment)
    })
    .await?;

    Ok(Json(DeploymentResponse::from_service_deployment(
        deployment,
    )))
}

/// Pause a deployment
#[utoipa::path(
    tag = "Deployments",
    post,
    path = "/projects/{project_id}/deployments/{deployment_id}/pause",
    tag = "Projects",
    responses(
        (status = 200, description = "Deployment paused successfully", body = DeploymentStateResponse),
        (status = 404, description = "Project or deployment not found"),
        (status = 409, description = "Deployment is not live (only a deployed deployment can be paused)"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("deployment_id" = i32, Path, description = "Deployment ID")
    )
)]
pub async fn pause_deployment(
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        state.project_access_checker
    );
    info!("Pausing deployment: {:?}", deployment_id);

    let operation = format!("pause of deployment {deployment_id}");
    let task_state = state.clone();
    let user_id = auth.user_id();
    run_to_completion(operation, async move {
        let state = task_state;
        state
            .deployment_service
            .pause_deployment(project_id, deployment_id)
            .await?;

        let audit = DeploymentPausedAudit {
            context: AuditContext {
                user_id,
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            project_id,
            deployment_id,
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log: {}", e);
        }
        Ok(())
    })
    .await?;

    let response = DeploymentStateResponse {
        id: deployment_id,
        state: "paused".to_string(),
        message: "Deployment paused successfully".to_string(),
    };
    Ok(Json(response).into_response())
}

/// Resume a deployment
#[utoipa::path(
    tag = "Deployments",
    post,
    path = "/projects/{project_id}/deployments/{deployment_id}/resume",
    tag = "Projects",
    responses(
        (status = 200, description = "Deployment resumed successfully", body = DeploymentStateResponse),
        (status = 404, description = "Project or deployment not found"),
        (status = 409, description = "Deployment is not paused (only a paused deployment can be resumed)"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("deployment_id" = i32, Path, description = "Deployment ID")
    )
)]
pub async fn resume_deployment(
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        state.project_access_checker
    );

    state
        .deployment_service
        .resume_deployment(project_id, deployment_id)
        .await?;

    let audit = DeploymentResumedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        deployment_id,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    let response = DeploymentStateResponse {
        id: deployment_id,
        state: "deployed".to_string(),
        message: "Deployment resumed successfully".to_string(),
    };
    Ok(Json(response).into_response())
}

/// Cancel a deployment
#[utoipa::path(
    tag = "Deployments",
    post,
    path = "/projects/{project_id}/deployments/{deployment_id}/cancel",
    tag = "Projects",
    responses(
        (status = 200, description = "Deployment cancelled successfully", body = DeploymentStateResponse),
        (status = 400, description = "Deployment cannot be cancelled (already completed, failed, or cancelled)"),
        (status = 404, description = "Project or deployment not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("deployment_id" = i32, Path, description = "Deployment ID")
    )
)]
pub async fn cancel_deployment(
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        state.project_access_checker
    );

    info!(
        "API request to cancel deployment {} for project {} from user",
        deployment_id, project_id
    );

    state
        .deployment_service
        .cancel_deployment(project_id, deployment_id)
        .await?;

    let audit = DeploymentCancelledAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        deployment_id,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    info!(
        "Deployment {} cancellation request processed successfully",
        deployment_id
    );

    let response = DeploymentStateResponse {
        id: deployment_id,
        state: "cancelled".to_string(),
        message: "Deployment cancelled successfully".to_string(),
    };
    Ok(Json(response).into_response())
}

/// Teardown a specific deployment
#[utoipa::path(
    tag = "Deployments",
    delete,
    path = "/projects/{project_id}/deployments/{deployment_id}/teardown",
    tag = "Projects",
    responses(
        (status = 204, description = "Deployment torn down successfully"),
        (status = 404, description = "Project or deployment not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("deployment_id" = i32, Path, description = "Deployment ID")
    )
)]
pub async fn teardown_deployment(
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsDelete,
        project_id,
        state.project_access_checker
    );

    info!(
        "Tearing down deployment {} for project: {}",
        deployment_id, project_id
    );

    let operation = format!("teardown of deployment {deployment_id}");
    let task_state = state.clone();
    let user_id = auth.user_id();
    run_to_completion(operation, async move {
        let state = task_state;
        state
            .deployment_service
            .teardown_deployment(project_id, deployment_id)
            .await
            .map_err(|e| {
                error!("Error tearing down deployment: {:?}", e);
                Problem::from(e)
            })?;

        let audit = DeploymentTeardownAudit {
            context: AuditContext {
                user_id,
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            project_id,
            deployment_id,
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log: {}", e);
        }
        Ok(())
    })
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Teardown an environment and all its active deployments
#[utoipa::path(
    tag = "Deployments",
    delete,
    path = "/projects/{project_id}/environments/{env_id}/teardown",
    tag = "Projects",
    responses(
        (status = 204, description = "Environment torn down successfully"),
        (status = 404, description = "Project or environment not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID or slug"),
        ("env_id" = i32, Path, description = "Environment ID or slug")
    )
)]
pub async fn teardown_environment(
    State(state): State<Arc<AppState>>,
    Path((project_id, env_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsDelete,
        project_id,
        state.project_access_checker
    );
    require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::DeleteEnvironment {
            project_id,
            environment_id: env_id,
        },
    )
    .await?;

    info!(
        "Tearing down environment {} for project: {}",
        env_id, project_id
    );

    let operation = format!("teardown of environment {env_id}");
    let task_state = state.clone();
    let user_id = auth.user_id();
    run_to_completion(operation, async move {
        let state = task_state;
        state
            .deployment_service
            .teardown_environment(project_id, env_id)
            .await
            .map_err(|e| {
                error!("Error tearing down environment: {:?}", e);
                Problem::from(e)
            })?;

        let audit = EnvironmentTeardownAudit {
            context: AuditContext {
                user_id,
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            project_id,
            environment_id: env_id,
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log: {}", e);
        }
        Ok(())
    })
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

/// List all containers for an environment
#[utoipa::path(
    tag = "Deployments",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/containers",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, description = "List of containers", body = ContainerListResponse),
        (status = 400, description = "Not a server-type project"),
        (status = 404, description = "Project or environment not found"),
        (status = 409, description = "A container is placed on this process, which has no local Docker daemon"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_containers(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    info!(
        "Listing containers for environment {} of project: {}",
        environment_id, project_id
    );

    let containers = state
        .deployment_service
        .list_environment_containers(project_id, environment_id)
        .await?;

    // Collect unique node_ids to resolve names in a single batch
    let node_ids: Vec<i32> = containers
        .iter()
        .filter_map(|container| container.row.node_id)
        .collect::<std::collections::HashSet<i32>>()
        .into_iter()
        .collect();

    let presentation = state
        .deployment_service
        .container_presentation_context(project_id, environment_id, &node_ids)
        .await?;

    // Resolve the hostname strategy for this instance's preview domain once,
    // before the synchronous response-building closure below.
    let hostname_strategy = state
        .hostname_resolver
        .strategy_for(&presentation.app_settings.preview_domain)
        .await;

    let container_responses: Vec<ContainerInfoResponse> = containers
        .into_iter()
        .map(|container| {
            let info = container.info;
            let row = container.row;
            let node_id = row.node_id;
            let service_name = row.service_name.clone();
            let node_name = node_id.and_then(|id| presentation.node_names.get(&id).cloned());
            // Build URLs only for services with a configured public port.
            // The first public route uses the canonical environment URL;
            // every other route uses its per-route hostname.
            let service_urls = service_name
                .as_ref()
                .map(|svc| {
                    public_compose_service_urls(
                        &presentation.app_settings,
                        hostname_strategy,
                        &presentation.environment_subdomain,
                        svc,
                        &presentation.public_ports,
                        state.config_service.proxy_port(),
                    )
                })
                .unwrap_or_default();
            let mut response =
                ContainerInfoResponse::from_info(info, node_name, service_name, service_urls);
            response.container_port = row.container_port;
            response.health_state = row.health_state;
            response.health_checked_at = row
                .health_checked_at
                .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            response.health_detail = row.health_detail;
            if row.container_port.is_none() {
                response.service_url = None;
                response.service_urls.clear();
            }
            response
        })
        .collect();

    let total = container_responses.len();
    let response = ContainerListResponse {
        containers: container_responses,
        total,
    };

    Ok(Json(response))
}

/// Get logs for a specific container by container ID via WebSocket
#[utoipa::path(
    tag = "Deployments",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/logs",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID"),
        ("start_date" = Option<i64>, Query, description = "Start date for logs"),
        ("end_date" = Option<i64>, Query, description = "End date for logs"),
        ("tail" = Option<String>, Query, description = "Number of lines to tail (or 'all')"),
        ("timestamps" = Option<bool>, Query, description = "Include timestamps in log output (default: false)"),
        ("follow" = Option<bool>, Query, description = "Follow log output in real-time (default: true)")
    ),
    responses(
        (status = 101, description = "WebSocket connection established for streaming container logs"),
        (status = 400, description = "Not a server-type project"),
        (status = 404, description = "Project, environment, or container not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_container_logs_by_id(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    Query(query): Query<ContainerLogsQuery>,
    RequireAuth(auth): RequireAuth,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    validate_websocket_origin(&headers)?;

    debug!(
        "WebSocket request for container {} logs in environment {} of project: {}",
        container_id, environment_id, project_id
    );

    // Upgrade to WebSocket and handle the connection
    Ok(ws.on_upgrade(move |socket| {
        handle_container_logs_socket(
            socket,
            state,
            ContainerLogParams {
                project_id,
                environment_id,
                container_id,
                start_date: query.start_date,
                end_date: query.end_date,
                tail: query.tail,
                timestamps: query.timestamps,
                follow: query.follow,
            },
        )
    }))
}

/// Handle WebSocket connection for container log streaming
struct ContainerLogParams {
    project_id: i32,
    environment_id: i32,
    container_id: String,
    start_date: Option<i64>,
    end_date: Option<i64>,
    tail: Option<String>,
    timestamps: bool,
    follow: bool,
}

async fn send_log_stream_close(
    socket: &mut WebSocket,
    code: u16,
    reason: &str,
) -> Result<(), axum::Error> {
    socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.to_string().into(),
        })))
        .await
}

/// Close a completed container-log WebSocket explicitly. A bare Close frame
/// is surfaced as abnormal by browsers and makes a completed historical stream
/// look like a broken connection.
async fn send_close_normal(socket: &mut WebSocket, reason: &str) -> Result<(), axum::Error> {
    send_log_stream_close(socket, 1000, reason).await
}

/// Close a stream that failed after the WebSocket upgrade with 1011. Log text
/// is tenant-controlled and may itself be JSON with an `error` field, so
/// clients must use the close code—not payload inspection—to distinguish an
/// application log line from a transport failure.
async fn send_close_error(socket: &mut WebSocket, reason: &str) -> Result<(), axum::Error> {
    send_log_stream_close(socket, 1011, reason).await
}

// Setup includes placement lookup, TLS client construction and the worker
// request. Keep the upgraded connection alive throughout, not only once Docker
// starts producing logs. Dropping this future cancels setup on disconnect.
async fn prepare_log_stream<T>(
    socket: &mut WebSocket,
    setup: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::pin!(setup);
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(90));
    tokio::pin!(deadline);
    let mut ping = tokio::time::interval(std::time::Duration::from_secs(15));
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = &mut deadline => {
                let _ = send_close_error(socket, "container log setup timed out").await;
                return None;
            }
            _ = ping.tick() => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return None;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return None,
                    _ => {}
                }
            }
            result = &mut setup => return Some(result),
        }
    }
}

async fn handle_container_logs_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    params: ContainerLogParams,
) {
    debug!(
        "WebSocket connection established for container {} logs",
        params.container_id
    );

    // Get the log stream from the deployment service
    let setup = state.deployment_service.get_container_logs_by_id(
        params.project_id,
        params.environment_id,
        params.container_id.clone(),
        crate::services::services::ContainerLogParams {
            start_date: params.start_date,
            end_date: params.end_date,
            tail: params.tail,
            timestamps: params.timestamps,
            follow: params.follow,
        },
    );
    let Some(result) = prepare_log_stream(&mut socket, setup).await else {
        return;
    };
    let log_stream = match result {
        Ok(stream) => stream,
        Err(e) => {
            error!(
                "Failed to get logs for container {}: {}",
                params.container_id, e
            );
            let error_msg = serde_json::json!({
                "error": "Failed to get container logs",
                "detail": e.to_string()
            });
            if let Err(e) = socket
                .send(Message::Text(error_msg.to_string().into()))
                .await
            {
                error!("Failed to send error message over WebSocket: {}", e);
            }
            let _ = send_close_error(&mut socket, "container logs unavailable").await;
            return;
        }
    };

    // Pin the stream for iteration
    tokio::pin!(log_stream);

    // Periodic Ping keeps the WS healthy across intermediate proxies
    // (Pingora's 60s body-read timeout is the immediate motivation) when a
    // container has long quiet stretches. Browsers handle Ping/Pong
    // transparently — no frontend change needed.
    let mut ping_interval = tokio::time::interval(std::time::Duration::from_secs(25));
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // First tick fires immediately; consume it so we don't ping at t=0.
    ping_interval.tick().await;

    let mut stream_failed = false;
    loop {
        tokio::select! {
            biased;
            _ = ping_interval.tick() => {
                if let Err(e) = socket.send(Message::Ping(Vec::new().into())).await {
                    debug!("WebSocket ping failed (client likely gone): {}", e);
                    break;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                    _ => {}
                }
            }
            maybe_line = log_stream.next() => {
                let Some(log_result) = maybe_line else { break };
                match log_result {
                    Ok(line) => {
                        if let Err(e) = socket.send(Message::Text(line.into())).await {
                            warn!("Failed to send log message over WebSocket: {}", e);
                            break;
                        }
                    }
                    Err(e) => {
                        stream_failed = true;
                        // The runtime ended the stream: the replica stopped or
                        // was replaced while watched. The viewer is told why;
                        // nothing failed on this side.
                        warn!(
                            "Log stream of container {} ended with an error: {}",
                            params.container_id, e
                        );
                        let error_msg = format!("ERROR: {}", e);
                        if let Err(e) = socket.send(Message::Text(error_msg.into())).await {
                            error!("Failed to send error message over WebSocket: {}", e);
                        }
                        break;
                    }
                }
            }
        }
    }

    debug!(
        "WebSocket connection closed for container {} logs",
        params.container_id
    );
    // The Docker log stream ending here is expected -- e.g. an old/exited
    // container has no more history to follow. A codeless close makes the
    // frontend treat that as abnormal and reconnect forever, re-fetching the
    // same already-exhausted log stream on every retry. See
    // `send_close_normal`.
    let _ = if stream_failed {
        send_close_error(&mut socket, "log stream failed").await
    } else {
        send_close_normal(&mut socket, "log stream ended").await
    };
}

/// Get logs for a container in an environment via WebSocket
#[utoipa::path(
    tag = "Deployments",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/container-logs",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("start_date" = Option<i64>, Query, description = "Start date for logs"),
        ("end_date" = Option<i64>, Query, description = "End date for logs"),
        ("tail" = Option<String>, Query, description = "Number of lines to tail (or 'all')"),
        ("container_name" = Option<String>, Query, description = "Optional container name (defaults to first/primary container)"),
        ("timestamps" = Option<bool>, Query, description = "Include timestamps in log output (default: false)"),
        ("follow" = Option<bool>, Query, description = "Follow log output in real-time (default: true)")
    ),
    responses(
        (status = 101, description = "WebSocket connection established for streaming container logs"),
        (status = 400, description = "Not a server-type project"),
        (status = 404, description = "Project, deployment, or container not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_container_logs(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Query(query): Query<ContainerLogsQuery>,
    RequireAuth(auth): RequireAuth,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    validate_websocket_origin(&headers)?;

    debug!(
        "WebSocket request for container logs in environment {} of project: {}",
        environment_id, project_id
    );

    // Upgrade to WebSocket and handle the connection
    Ok(ws.on_upgrade(move |socket| {
        handle_filtered_container_logs_socket(
            socket,
            state,
            FilteredContainerLogParams {
                project_id,
                environment_id,
                start_date: query.start_date,
                end_date: query.end_date,
                tail: query.tail,
                container_name: query.container_name,
                timestamps: query.timestamps,
                follow: query.follow,
            },
        )
    }))
}

/// Handle WebSocket connection for filtered container log streaming
struct FilteredContainerLogParams {
    project_id: i32,
    environment_id: i32,
    start_date: Option<i64>,
    end_date: Option<i64>,
    tail: Option<String>,
    container_name: Option<String>,
    timestamps: bool,
    follow: bool,
}

async fn handle_filtered_container_logs_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    params: FilteredContainerLogParams,
) {
    debug!(
        "WebSocket connection established for environment {} container logs",
        params.environment_id
    );

    // Get the log stream from the deployment service
    let log_stream = match state
        .deployment_service
        .get_filtered_container_logs(
            params.project_id,
            params.environment_id,
            params.container_name,
            crate::services::services::ContainerLogParams {
                start_date: params.start_date,
                end_date: params.end_date,
                tail: params.tail,
                timestamps: params.timestamps,
                follow: params.follow,
            },
        )
        .await
    {
        Ok(stream) => stream,
        Err(e) => {
            error!(
                "Failed to get container logs for environment {}: {}",
                params.environment_id, e
            );
            let error_msg = serde_json::json!({
                "error": "Failed to get container logs",
                "detail": e.to_string()
            });
            if let Err(e) = socket
                .send(Message::Text(error_msg.to_string().into()))
                .await
            {
                error!("Failed to send error message over WebSocket: {}", e);
            }
            // See the comment in `handle_container_logs_socket`: a codeless
            // close here caused an infinite client-side reconnect loop.
            let _ = send_close_error(&mut socket, "container logs unavailable").await;
            return;
        }
    };

    // Pin the stream for iteration
    tokio::pin!(log_stream);

    // Stream logs to WebSocket client
    let mut stream_failed = false;
    while let Some(log_result) = log_stream.next().await {
        match log_result {
            Ok(line) => {
                // Send raw log line as-is
                if let Err(e) = socket.send(Message::Text(line.into())).await {
                    warn!("Failed to send log message over WebSocket: {}", e);
                    break;
                }
            }
            Err(e) => {
                stream_failed = true;
                // See the single-container stream: the viewer is told why.
                warn!(
                    "Log stream of environment {} containers ended with an error: {}",
                    params.environment_id, e
                );
                // Send error as plain text
                let error_msg = format!("ERROR: {}", e);
                if let Err(e) = socket.send(Message::Text(error_msg.into())).await {
                    error!("Failed to send error message over WebSocket: {}", e);
                }
                break;
            }
        }
    }

    debug!(
        "WebSocket connection closed for environment {} container logs",
        params.environment_id
    );
    // See the comment in `handle_container_logs_socket`.
    let _ = if stream_failed {
        send_close_error(&mut socket, "log stream failed").await
    } else {
        send_close_normal(&mut socket, "log stream ended").await
    };
}

/// Get jobs for a specific deployment
///
/// Returns all jobs (workflow tasks) for a deployment, ordered by execution order.
/// This replaces the old deployment stages endpoint.
#[utoipa::path(
    get,
    tag = "Deployments",
    path = "/projects/{project_id}/deployments/{deployment_id}/jobs",
    responses(
        (status = 200, description = "Jobs retrieved successfully", body = DeploymentJobsResponse),
        (status = 404, description = "Deployment not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("deployment_id" = i32, Path, description = "Deployment ID")
    )
)]
pub async fn get_deployment_jobs(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id)): Path<(i32, i32)>,
) -> Result<Json<DeploymentJobsResponse>, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let jobs = state
        .deployment_service
        .get_deployment_jobs(project_id, deployment_id)
        .await?;

    let total = jobs.len();
    let job_responses: Vec<DeploymentJobResponse> = jobs.into_iter().map(Into::into).collect();

    Ok(Json(DeploymentJobsResponse {
        jobs: job_responses,
        total,
    }))
}

/// Largest `tail` a job-log read may request.
const MAX_JOB_LOG_TAIL_LINES: usize = 100_000;

/// Query parameters for reading a deployment job's log.
#[derive(Debug, Default, serde::Deserialize, utoipa::IntoParams)]
pub struct JobLogsQuery {
    /// Return the most recent complete lines (1-100000), reading at most
    /// 8 MiB from local or archived storage. Omit to read the whole log.
    #[param(minimum = 1, maximum = 100000)]
    pub tail: Option<usize>,
}

/// Get logs for a specific deployment job
#[utoipa::path(
    get,
    tag = "Deployments",
    path = "/projects/{project_id}/deployments/{deployment_id}/jobs/{job_id}/logs",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("deployment_id" = i32, Path, description = "Deployment ID"),
        ("job_id" = String, Path, description = "Job ID"),
        JobLogsQuery
    ),
    responses(
        (status = 200, description = "Job logs retrieved successfully", body = String),
        (status = 400, description = "Invalid tail parameter"),
        (status = 404, description = "Job or logs not found"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_token" = [])
    )
)]
pub async fn get_deployment_job_logs(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id, job_id)): Path<(i32, i32, String)>,
    Query(query): Query<JobLogsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let tail = validate_job_log_tail(query.tail, &job_id, deployment_id)?;

    // Get the job to verify it exists and get its log_id
    let jobs = state
        .deployment_service
        .get_deployment_jobs(project_id, deployment_id)
        .await?;

    let job = jobs
        .iter()
        .find(|j| j.job_id == job_id)
        .ok_or_else(|| problemdetails::new(StatusCode::NOT_FOUND).with_detail("Job not found"))?;

    // Get logs using the log_id
    let read = match tail {
        Some(max_lines) => state.log_service.get_log_tail(&job.log_id, max_lines).await,
        None => state.log_service.get_log_content(&job.log_id).await,
    };
    let log_content = match read {
        Ok(content) => content,
        Err(error) => job_logs_read_failure(&job_id, deployment_id, &job.status, &error)?,
    };

    Ok((StatusCode::OK, log_content))
}

/// Validate the optional `tail` of a job-log read.
fn validate_job_log_tail(
    tail: Option<usize>,
    job_id: &str,
    deployment_id: i32,
) -> Result<Option<usize>, Problem> {
    match tail {
        None => Ok(None),
        Some(lines) if (1..=MAX_JOB_LOG_TAIL_LINES).contains(&lines) => Ok(Some(lines)),
        Some(lines) => Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Parameters")
            .with_detail(format!(
                "tail={lines} for job '{job_id}' of deployment {deployment_id} must be between 1 and {MAX_JOB_LOG_TAIL_LINES}"
            ))),
    }
}

/// Map a failed job-log read to a response.
///
/// A job that has not written anything yet (queued, waiting on a dependency,
/// skipped, or cancelled before it ran) has no log file, and that is not an
/// error: the console polls these jobs and gets an empty log. A job that ran
/// to completion and has no log any more is a 404. Anything else is a real
/// read failure and stays a 500.
fn job_logs_read_failure(
    job_id: &str,
    deployment_id: i32,
    status: &temps_entities::types::JobStatus,
    error: &std::io::Error,
) -> Result<String, Problem> {
    use temps_entities::types::JobStatus;

    if error.kind() != std::io::ErrorKind::NotFound {
        return Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Failed to Read Job Logs")
            .with_detail(format!(
                "Failed to read logs for job '{job_id}' of deployment {deployment_id}: {error}"
            )));
    }

    match status {
        JobStatus::Pending
        | JobStatus::Waiting
        | JobStatus::Running
        | JobStatus::Skipped
        | JobStatus::Cancelled => Ok(String::new()),
        JobStatus::Success | JobStatus::Failure => Err(problemdetails::new(StatusCode::NOT_FOUND)
            .with_title("Job Logs Not Found")
            .with_detail(format!(
                "Logs for job '{job_id}' of deployment {deployment_id} are no longer available"
            ))),
    }
}

/// List the captured (historical) container-log dumps for a deployment.
///
/// Container runtime logs are normally only available live from the running
/// container. When a deployment is superseded its containers are torn down and
/// those logs would be lost — so just before teardown we capture each
/// container's logs to durable storage. This endpoint lists what was captured
/// for a given (often older) deployment, so a user can read the logs of a
/// container that no longer exists.
#[utoipa::path(
    tag = "Deployments",
    get,
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("deployment_id" = i32, Path, description = "Deployment ID")
    ),
    responses(
        (status = 200, description = "Captured container logs for the deployment", body = DeploymentContainerLogsListResponse),
        (status = 404, description = "Deployment not found in this project"),
        (status = 500, description = "Internal server error")
    ),
    path = "/projects/{project_id}/deployments/{deployment_id}/container-logs",
    security(("bearer_token" = []))
)]
pub async fn list_deployment_container_logs(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let logs = state
        .deployment_service
        .list_deployment_container_logs(project_id, deployment_id)
        .await?;

    let response = DeploymentContainerLogsListResponse {
        logs: logs
            .into_iter()
            .map(DeploymentContainerLogResponse::from)
            .collect(),
    };

    Ok((StatusCode::OK, Json(response)).into_response())
}

/// Get the captured text content of a single historical container-log dump.
#[utoipa::path(
    tag = "Deployments",
    get,
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("deployment_id" = i32, Path, description = "Deployment ID"),
        ("log_id" = i32, Path, description = "Captured log ID")
    ),
    responses(
        (status = 200, description = "Captured container log content", body = DeploymentContainerLogContentResponse),
        (status = 404, description = "Captured log not found in this project"),
        (status = 500, description = "Internal server error")
    ),
    path = "/projects/{project_id}/deployments/{deployment_id}/container-logs/{log_id}",
    security(("bearer_token" = []))
)]
pub async fn get_deployment_container_log_content(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id, log_id)): Path<(i32, i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let (row, content) = state
        .deployment_service
        .get_deployment_container_log_content(project_id, deployment_id, log_id)
        .await?;

    let response = DeploymentContainerLogContentResponse {
        id: row.id,
        container_name: row.container_name,
        service_name: row.service_name,
        size_bytes: row.size_bytes,
        truncated: row.truncated,
        captured_at: row.captured_at,
        content,
    };

    Ok((StatusCode::OK, Json(response)).into_response())
}

/// Tail logs for a specific deployment job in real-time via WebSocket
///
/// **WebSocket Streaming**: Logs are sent as raw text, one line per WebSocket message.
///
/// **Authentication**: Requires authentication via session cookie (browser clients)
/// or API key (API clients). For browser-based WebSocket connections, ensure the user
/// is logged in - the browser automatically includes session cookies in the WebSocket
/// upgrade request.
///
/// **API Client Authentication**: Include API key in Authorization header:
/// ```text
/// Authorization: Bearer tk_your_api_key_here
/// ```
#[utoipa::path(
    get,
    path = "/projects/{project_id}/deployments/{deployment_id}/jobs/{job_id}/logs/tail",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("deployment_id" = i32, Path, description = "Deployment ID"),
        ("job_id" = String, Path, description = "Job ID")
    ),
    responses(
        (status = 101, description = "WebSocket connection established for streaming deployment job logs"),
        (status = 404, description = "Job or logs not found"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_token" = [])
    ),
    tag = "Deployments"
)]
pub async fn tail_deployment_job_logs(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, deployment_id, job_id)): Path<(i32, i32, String)>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_access_guard!(auth, project_id, state.project_access_checker);
    validate_websocket_origin(&headers)?;

    debug!(
        "WebSocket request for tailing logs for job {} in deployment {}",
        job_id, deployment_id
    );

    // Get the job to verify it exists and get its log_id
    let jobs = state
        .deployment_service
        .get_deployment_jobs(project_id, deployment_id)
        .await?;

    let job = jobs
        .iter()
        .find(|j| j.job_id == job_id)
        .ok_or_else(|| problemdetails::new(StatusCode::NOT_FOUND).with_detail("Job not found"))?;

    let log_id = job.log_id.clone();

    // Upgrade to WebSocket and handle the connection
    Ok(ws.on_upgrade(move |socket| handle_job_log_socket(socket, state, log_id)))
}

/// Handle WebSocket connection for job log tailing
async fn handle_job_log_socket(mut socket: WebSocket, state: Arc<AppState>, log_id: String) {
    debug!("WebSocket connection established for log_id: {}", log_id);

    // Get the log stream from the log service
    let stream = match state.log_service.tail_log(&log_id).await {
        Ok(stream) => stream,
        Err(e) => {
            error!("Error tailing job logs: {:?}", e);
            let error_msg = serde_json::json!({
                "error": "Failed to tail job logs",
                "detail": format!("{}", e)
            });
            if let Err(e) = socket
                .send(Message::Text(error_msg.to_string().into()))
                .await
            {
                error!("Failed to send error message over WebSocket: {}", e);
            }
            let _ = socket.close().await;
            return;
        }
    };

    // Pin the stream for iteration
    tokio::pin!(stream);

    // Stream logs to WebSocket client (raw text, not JSON)
    while let Some(line_result) = stream.next().await {
        match line_result {
            Ok(data) => {
                // Send raw log line as-is
                if let Err(e) = socket.send(Message::Text(data.into())).await {
                    warn!("Failed to send log message over WebSocket: {}", e);
                    break;
                }
            }
            Err(e) => {
                error!("Error reading log line: {:?}", e);
                // Send error as plain text
                let error_msg = format!("ERROR: {}", e);
                if let Err(e) = socket.send(Message::Text(error_msg.into())).await {
                    error!("Failed to send error message over WebSocket: {}", e);
                }
                break;
            }
        }
    }

    debug!("WebSocket connection closed for log_id: {}", log_id);
    let _ = socket.close().await;
}

/// Get detailed information about a specific container
#[utoipa::path(
    tag = "Containers",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID")
    ),
    responses(
        (status = 200, description = "Container details", body = ContainerDetailResponse),
        (status = 404, description = "Container not found"),
        (status = 409, description = "The container is placed on this process, which has no local Docker daemon"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_container_detail(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let (container, _) = state
        .deployment_service
        .get_container_detail(project_id, environment_id, container_id.clone())
        .await?;

    // Container configuration is a bulk response, so every value is masked.
    // Plaintext is available only from the audited per-variable endpoint.
    let mut env_vars = Vec::new();
    if let Ok(vars) = state
        .deployment_service
        .get_container_env_variables(project_id, environment_id, container_id.clone())
        .await
    {
        env_vars = mask_container_environment_variables(vars);
    }

    let restart_count = state
        .deployment_service
        .get_container_restart_count(&container.container_id)
        .await;

    // Resolve configured resource limits the same way the workflow does:
    // env override first, then project default. This is what was actually
    // applied to the container at deploy time, modulo Docker honoring it.
    let presentation = state
        .deployment_service
        .container_presentation_context(
            project_id,
            environment_id,
            &container.node_id.into_iter().collect::<Vec<_>>(),
        )
        .await?;
    let limits = &presentation.resource_limits;
    let resource_limits = if limits.cpu_request.is_some()
        || limits.cpu_limit.is_some()
        || limits.memory_request.is_some()
        || limits.memory_limit.is_some()
    {
        Some(crate::handlers::types::ResourceLimitsResponse {
            cpu_request: limits.cpu_request,
            cpu_limit: limits.cpu_limit,
            memory_request: limits.memory_request,
            memory_limit: limits.memory_limit,
        })
    } else {
        None
    };

    // Resolve the public Compose URL using the same primary-service rule as
    // the container list and route table.
    let service_urls = if let Some(ref svc_name) = container.service_name {
        if presentation
            .public_ports
            .iter()
            .any(|port| port.service == *svc_name)
        {
            let hostname_strategy = state
                .hostname_resolver
                .strategy_for(&presentation.app_settings.preview_domain)
                .await;
            public_compose_service_urls(
                &presentation.app_settings,
                hostname_strategy,
                &presentation.environment_subdomain,
                svc_name,
                &presentation.public_ports,
                state.config_service.proxy_port(),
            )
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let response = crate::handlers::types::ContainerDetailResponse {
        id: container.id,
        container_id: container.container_id,
        container_name: container.container_name,
        image_name: container.image_name.unwrap_or_default(),
        status: container.status.unwrap_or_default(),
        deployment_id: container.deployment_id,
        created_at: container.created_at.to_rfc3339(),
        deployed_at: container.deployed_at.to_rfc3339(),
        ready_at: container.ready_at.map(|dt| dt.to_rfc3339()),
        container_port: container.container_port,
        health_state: container.health_state,
        health_checked_at: container
            .health_checked_at
            .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        health_detail: container.health_detail,
        host_port: container.host_port,
        environment_variables: env_vars,
        restart_count,
        resource_limits,
        service_name: container.service_name,
        service_url: service_urls.first().map(|route| route.url.clone()),
        service_urls,
        exit_code: container.exit_code,
        exit_reason: container.exit_reason,
        oom_killed: container.oom_killed,
        error_message: container.error_message,
        finished_at: container.finished_at.map(|dt| dt.to_rfc3339()),
        started_at: container.started_at.map(|dt| dt.to_rfc3339()),
        cpu_limit_cores: container.cpu_limit_cores,
    };

    Ok(Json(response).into_response())
}

#[utoipa::path(
    tag = "Containers",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/environment/{variable_name}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID"),
        ("variable_name" = String, Path, description = "Environment variable name")
    ),
    responses(
        (status = 200, description = "Environment variable value", body = ContainerEnvironmentVariableValueResponse),
        (status = 403, description = "Plaintext secret access is not permitted"),
        (status = 404, description = "Container or environment variable not found"),
        (status = 409, description = "The container is placed on this process, which has no local Docker daemon"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_container_environment_variable(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id, variable_name)): Path<(
        i32,
        i32,
        String,
        String,
    )>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    require_container_environment_reveal(&auth)?;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let variables = state
        .deployment_service
        .get_container_env_variables(project_id, environment_id, container_id.clone())
        .await?;
    let value = variables
        .into_iter()
        .find_map(|(key, value)| (key == variable_name).then_some(value))
        .ok_or_else(|| {
            temps_core::error_builder::not_found()
                .title("Container environment variable not found")
                .detail(format!(
                    "Environment variable '{}' was not found in container '{}'",
                    variable_name, container_id
                ))
                .build()
        })?;

    let audit = ContainerEnvironmentVariableRevealedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        environment_id,
        container_id,
        variable_name,
    };
    audit_container_environment_variable_reveal(state.audit_service.as_ref(), &audit).await?;

    Ok(container_environment_variable_value_response(value))
}

async fn audit_container_environment_variable_reveal(
    audit_service: &dyn temps_core::AuditLogger,
    audit: &ContainerEnvironmentVariableRevealedAudit,
) -> Result<(), Problem> {
    audit_service
        .create_audit_log(audit)
        .await
        .map_err(|audit_error| {
            error!(
                project_id = audit.project_id,
                environment_id = audit.environment_id,
                container_id = %audit.container_id,
                variable_name = %audit.variable_name,
                error = %audit_error,
                "Failed to audit container environment-variable reveal"
            );
            temps_core::error_builder::internal_server_error()
                .title("Container environment variable could not be revealed")
                .detail("The audit record for this reveal could not be written")
                .build()
        })
}

fn container_environment_variable_value_response(
    value: String,
) -> (
    [(header::HeaderName, &'static str); 1],
    Json<ContainerEnvironmentVariableValueResponse>,
) {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(ContainerEnvironmentVariableValueResponse { value }),
    )
}

fn mask_container_environment_variables(variables: Vec<(String, String)>) -> Vec<EnvVarResponse> {
    variables
        .into_iter()
        .map(|(key, _value)| EnvVarResponse {
            key,
            value: "***".to_string(),
            is_masked: true,
        })
        .collect()
}

/// Stop a specific container
#[utoipa::path(
    tag = "Containers",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/stop",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID")
    ),
    responses(
        (status = 200, description = "Container stopped successfully", body = ContainerActionResponse),
        (status = 403, description = "Insufficient permissions or cross-project credential"),
        (status = 404, description = "Container not found"),
        (status = 409, description = "The container is placed on this process, which has no local Docker daemon"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn stop_container(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    // Container lifecycle is deployment runtime control, not env-var
    // editing: gate it on the deployment write permission (with per-project
    // narrowing) and confine deployment tokens to their own project.
    project_permission_guard!(
        auth,
        DeploymentsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);

    let operation = format!("stop of container {container_id}");
    let task_state = state.clone();
    let user_id = auth.user_id();
    let task_container_id = container_id.clone();
    run_to_completion(operation, async move {
        let state = task_state;
        let container_id = task_container_id;
        state
            .deployment_service
            .stop_container(project_id, environment_id, container_id.clone())
            .await?;

        let audit = ContainerActionAudit {
            context: AuditContext {
                user_id,
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            project_id,
            environment_id,
            container_id: container_id.clone(),
            action: "stop".to_string(),
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log: {}", e);
        }
        Ok(())
    })
    .await?;

    let response = crate::handlers::types::ContainerActionResponse {
        container_id: container_id.clone(),
        container_name: container_id,
        action: "stop".to_string(),
        status: "success".to_string(),
        message: "Container stopped successfully".to_string(),
    };

    Ok(Json(response).into_response())
}

/// Start a container
#[utoipa::path(
    tag = "Containers",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/start",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID")
    ),
    responses(
        (status = 200, description = "Container started successfully", body = ContainerActionResponse),
        (status = 403, description = "Insufficient permissions or cross-project credential"),
        (status = 404, description = "Container not found"),
        (status = 409, description = "The container is placed on this process, which has no local Docker daemon"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn start_container(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    // Container lifecycle is deployment runtime control, not env-var
    // editing: gate it on the deployment write permission (with per-project
    // narrowing) and confine deployment tokens to their own project.
    project_permission_guard!(
        auth,
        DeploymentsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);

    state
        .deployment_service
        .start_container(project_id, environment_id, container_id.clone())
        .await?;

    let audit = ContainerActionAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        environment_id,
        container_id: container_id.clone(),
        action: "start".to_string(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    let response = crate::handlers::types::ContainerActionResponse {
        container_id: container_id.clone(),
        container_name: container_id,
        action: "start".to_string(),
        status: "success".to_string(),
        message: "Container started successfully".to_string(),
    };

    Ok(Json(response).into_response())
}

/// Restart a container
#[utoipa::path(
    tag = "Containers",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/restart",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID")
    ),
    responses(
        (status = 200, description = "Container restarted successfully", body = ContainerActionResponse),
        (status = 403, description = "Insufficient permissions or cross-project credential"),
        (status = 404, description = "Container not found"),
        (status = 409, description = "The container is placed on this process, which has no local Docker daemon"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn restart_container(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    // Container lifecycle is deployment runtime control, not env-var
    // editing: gate it on the deployment write permission (with per-project
    // narrowing) and confine deployment tokens to their own project.
    project_permission_guard!(
        auth,
        DeploymentsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);

    let operation = format!("restart of container {container_id}");
    let task_state = state.clone();
    let user_id = auth.user_id();
    let task_container_id = container_id.clone();
    run_to_completion(operation, async move {
        let state = task_state;
        let container_id = task_container_id;
        state
            .deployment_service
            .restart_container(project_id, environment_id, container_id.clone())
            .await?;

        let audit = ContainerActionAudit {
            context: AuditContext {
                user_id,
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            project_id,
            environment_id,
            container_id: container_id.clone(),
            action: "restart".to_string(),
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log: {}", e);
        }
        Ok(())
    })
    .await?;

    let response = crate::handlers::types::ContainerActionResponse {
        container_id: container_id.clone(),
        container_name: container_id,
        action: "restart".to_string(),
        status: "success".to_string(),
        message: "Container restarted successfully".to_string(),
    };

    Ok(Json(response).into_response())
}

/// Get metrics/stats for a specific container
#[utoipa::path(
    tag = "Containers",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/metrics",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID")
    ),
    responses(
        (status = 200, description = "Container metrics retrieved successfully", body = ContainerMetricsResponse),
        (status = 404, description = "Container not found"),
        (status = 409, description = "The container is placed on this process, which has no local Docker daemon"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn get_container_metrics(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let stats = state
        .deployment_service
        .get_container_metrics(project_id, environment_id, container_id.clone())
        .await?;

    let response = ContainerMetricsResponse {
        container_id: stats.container_id,
        container_name: stats.container_name,
        cpu_percent: stats.cpu_percent,
        cpu_limit_cores: stats.cpu_limit_cores,
        memory_bytes: stats.memory_bytes,
        memory_limit_bytes: stats.memory_limit_bytes,
        memory_percent: stats.memory_percent,
        network_rx_bytes: stats.network_rx_bytes,
        network_tx_bytes: stats.network_tx_bytes,
        block_read_bytes: stats.block_read_bytes,
        block_write_bytes: stats.block_write_bytes,
        timestamp: stats.timestamp.to_rfc3339(),
    };

    Ok(Json(response).into_response())
}

/// Fetch a time-series range for a single container resource metric
/// (recorded by the container health monitor every ~30s).
///
/// Useful metric names: `container.cpu_percent`,
/// `container.cpu_utilization_percent`, `container.memory_used_bytes`,
/// `container.memory_percent`, `container.network_rx_bytes_delta`,
/// `container.network_tx_bytes_delta`.
#[utoipa::path(
    tag = "Containers",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/metrics/history",
    operation_id = "ContainerMetricsGetHistory",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID"),
        ContainerMetricsHistoryQuery,
    ),
    responses(
        (status = 200, description = "Metric time series data points", body = Vec<ContainerMetricHistoryPoint>),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Container not found"),
        (status = 503, description = "Metrics store not available"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_container_metrics_history(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    Query(params): Query<ContainerMetricsHistoryQuery>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let store = state.metrics_store.as_ref().ok_or_else(|| {
        problemdetails::new(StatusCode::SERVICE_UNAVAILABLE)
            .with_title("Metrics Unavailable")
            .with_detail("Metric collection is not enabled on this server")
    })?;

    // Resolves the docker container ID to its `deployment_containers` row and
    // verifies it belongs to this project/environment (404 otherwise).
    // Uses `get_container_row_any` (not `get_container_detail`) so history is
    // still available for containers replaced by a later redeploy.
    let container = state
        .deployment_service
        .get_container_row_any(project_id, environment_id, container_id.clone())
        .await?;

    let (window, step) = temps_metrics::range_to_step(&params.range);
    let now = chrono::Utc::now();

    let query = temps_metrics::RangeQuery {
        source_kind: temps_metrics::SourceKind::Container,
        source_id: container.id,
        monotonic: temps_metrics::is_monotonic_counter(&params.metric),
        name: params.metric.clone(),
        from: now - window,
        to: now,
        step,
    };

    let points = store.query_range_filled(query).await.map_err(|e| {
        error!(
            project_id,
            environment_id,
            container_id = %container_id,
            metric = %params.metric,
            error = %e,
            "Failed to query container metric range"
        );
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Internal Server Error")
            .with_detail(format!("Failed to query metrics: {}", e))
    })?;

    let response: Vec<ContainerMetricHistoryPoint> = points
        .into_iter()
        .map(|(ts, v)| ContainerMetricHistoryPoint {
            time: ts.to_rfc3339(),
            value: v,
        })
        .collect();

    Ok(Json(response).into_response())
}

/// List every container that has ever run for an environment — current and
/// replaced by a later redeploy. Use each entry's `container_id` (or `id`)
/// with the `/containers/{container_id}/metrics/history` endpoint to fetch
/// persisted metrics for a specific container generation, including ones
/// that no longer exist because a redeploy replaced them.
#[utoipa::path(
    tag = "Deployments",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/container-history",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ContainerHistoryQuery,
    ),
    responses(
        (status = 200, description = "Containers that have run for this environment: every currently-running one first (uncapped), then the newest replaced ones up to `limit`", body = ContainerHistoryListResponse),
        (status = 404, description = "Environment or deployment not found", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = temps_core::problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_container_history(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Query(params): Query<ContainerHistoryQuery>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let (rows, total_count) = state
        .deployment_service
        .list_environment_container_history(
            project_id,
            environment_id,
            params.deployment_id,
            params.limit,
        )
        .await?;

    let containers = rows
        .into_iter()
        .map(|c| ContainerHistoryEntry {
            id: c.id,
            container_id: c.container_id,
            container_name: c.container_name,
            service_name: c.service_name,
            deployment_id: c.deployment_id,
            deployed_at: c.deployed_at.to_rfc3339(),
            finished_at: c.finished_at.map(|t| t.to_rfc3339()),
            deleted_at: c.deleted_at.map(|t| t.to_rfc3339()),
            is_current: c.deleted_at.is_none(),
        })
        .collect();

    Ok(Json(ContainerHistoryListResponse {
        containers,
        total_count,
    })
    .into_response())
}

/// Stream container metrics via Server-Sent Events (SSE)
#[utoipa::path(
    tag = "Containers",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/containers/{container_id}/metrics/stream",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("container_id" = String, Path, description = "Container ID"),
        ("interval" = Option<u64>, Query, description = "Update interval in milliseconds (default: 1000)")
    ),
    responses(
        (status = 200, description = "Metrics stream established (Server-Sent Events)"),
        (status = 404, description = "Container not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn stream_container_metrics(
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, container_id)): Path<(i32, i32, String)>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    RequireAuth(auth): RequireAuth,
) -> Result<
    axum::response::sse::Sse<
        impl futures::Stream<Item = Result<axum::response::sse::Event, axum::Error>>,
    >,
    Problem,
> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let interval_ms = params
        .get("interval")
        .and_then(|i| i.parse::<u64>().ok())
        .unwrap_or(1000); // Default: 1 second

    // Verify container exists and is accessible before opening the stream.
    // A DB-only lookup, not `get_container_metrics` — that would pay for a
    // full Docker two-sample CPU read (~1s, see `sample_container_stats_twice`)
    // just to discard the result, adding needless latency before the first
    // real tick.
    let _detail = state
        .deployment_service
        .get_container_detail(project_id, environment_id, container_id.clone())
        .await?;

    let service = state.deployment_service.clone();
    let p_id = project_id;
    let e_id = environment_id;
    let c_id = container_id.clone();
    let interval = std::time::Duration::from_millis(interval_ms);

    // Create an SSE stream that polls metrics at regular intervals
    let sse_stream = {
        let service = service.clone();
        let c_id = c_id.clone();

        stream::unfold(tokio::time::interval(interval), move |mut ticker| {
            let service = service.clone();
            let c_id = c_id.clone();

            async move {
                ticker.tick().await;

                let result = service
                    .get_container_metrics(p_id, e_id, c_id.clone())
                    .await;

                match result {
                    Ok(stats) => {
                        let json = serde_json::json!({
                            "container_id": stats.container_id,
                            "container_name": stats.container_name,
                            "cpu_percent": stats.cpu_percent,
                            "cpu_limit_cores": stats.cpu_limit_cores,
                            "memory_bytes": stats.memory_bytes,
                            "memory_limit_bytes": stats.memory_limit_bytes,
                            "memory_percent": stats.memory_percent,
                            "network_rx_bytes": stats.network_rx_bytes,
                            "network_tx_bytes": stats.network_tx_bytes,
                            "restart_count": stats.restart_count,
                            "started_at": stats.started_at.map(|t| t.to_rfc3339()),
                            "timestamp": stats.timestamp.to_rfc3339(),
                        });

                        let event = match axum::response::sse::Event::default().json_data(json) {
                            Ok(event) => event,
                            Err(e) => {
                                error!(
                                    "Failed to encode metrics event for container {}: {}",
                                    c_id, e
                                );
                                axum::response::sse::Event::default().comment("error")
                            }
                        };
                        Some((Ok(event), ticker))
                    }
                    // Torn down or deleted while watched: there is nothing
                    // left to sample, so end the stream instead of logging
                    // an error every tick until the viewer leaves.
                    Err(e @ crate::services::services::DeploymentError::NotFound(_)) => {
                        debug!("Ending metrics stream for container {}: {}", c_id, e);
                        None
                    }
                    Err(e) => {
                        error!("Failed to get metrics for container {}: {}", c_id, e);
                        let event = axum::response::sse::Event::default().comment("error");
                        Some((Ok(event), ticker))
                    }
                }
            }
        })
    };

    Ok(axum::response::sse::Sse::new(sse_stream))
}

/// Longest activity graph a caller can ask for. The response holds one row per
/// day, so an unbounded `days` builds an unbounded response, and one that
/// overflows date arithmetic panics the handler.
const MAX_ACTIVITY_GRAPH_DAYS: i32 = 366;

fn activity_graph_days_valid(days: i32) -> bool {
    (1..=MAX_ACTIVITY_GRAPH_DAYS).contains(&days)
}

/// Get deployment activity graph showing daily deployment counts
/// Similar to GitHub's contribution graph
#[utoipa::path(
    tag = "Deployments",
    get,
    path = "/deployments/activity-graph",
    params(
        ("project_id" = Option<i32>, Query, description = "Filter by project ID (optional)"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID (optional)"),
        ("days" = Option<i32>, Query, description = "Number of days to include (default: 365)"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved activity graph", body = ActivityGraphResponse),
        (status = 401, description = "Unauthorized"),
        (status = 400, description = "days is out of range", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_activity_graph(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Query(query): Query<ActivityGraphQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);

    if !activity_graph_days_valid(query.days) {
        return Err(temps_core::error_builder::bad_request()
            .title("Invalid Activity Graph Range")
            .detail(format!(
                "days must be between 1 and {MAX_ACTIVITY_GRAPH_DAYS}, got {}",
                query.days
            ))
            .build());
    }

    match query.project_id {
        Some(project_id) => {
            // Caller asked for one project's activity — same authorization as
            // every other project-scoped read in this file.
            project_access_guard!(auth, project_id, app_state.project_access_checker);
        }
        None => {
            // No `project_id` means the graph aggregates commit activity across
            // every project on the instance. `RequireAuth` only proves the
            // caller is *some* authenticated user, not which projects they may
            // see, so this instance-wide view is restricted to administrators —
            // everyone else must pass `project_id` to scope the graph to a
            // project they can already access.
            if !(auth.is_admin() || auth.has_role(&temps_auth::Role::PlatformAdmin)) {
                return Err(temps_core::error_builder::forbidden()
                    .title("Insufficient Permissions")
                    .detail(
                        "Viewing the instance-wide activity graph requires an administrator \
                         role; pass project_id to view a specific project's activity",
                    )
                    .value("user_role", auth.effective_role.to_string())
                    .build());
            }
        }
    }

    match app_state
        .deployment_service
        .get_activity_graph(query.project_id, query.environment_id, query.days)
        .await
    {
        Ok(graph) => Ok(Json(graph)),
        Err(e) => {
            error!("Failed to get activity graph: {}", e);
            Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Failed to retrieve activity graph")
                .with_detail(e.to_string()))
        }
    }
}

/// Purge all cached static assets for a project.
/// Orphaned CAS blobs are cleaned up by the nightly garbage collector.
#[utoipa::path(
    delete,
    path = "/projects/{project_id}/asset-cache",
    tag = "Deployments",
    responses(
        (status = 200, description = "Asset cache purged", body = AssetCachePurgeResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn purge_asset_cache(
    State(state): State<Arc<super::types::AppState>>,
    Path(project_id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsWrite);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let deleted = state
        .deployment_service
        .purge_asset_cache(project_id, None)
        .await
        .map_err(Problem::from)?;

    Ok(Json(AssetCachePurgeResponse { deleted }))
}

/// Purge cached static assets for a specific environment.
#[utoipa::path(
    delete,
    path = "/projects/{project_id}/environments/{environment_id}/asset-cache",
    tag = "Deployments",
    responses(
        (status = 200, description = "Environment asset cache purged", body = AssetCachePurgeResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    security(("bearer_auth" = []))
)]
pub async fn purge_environment_asset_cache(
    State(state): State<Arc<super::types::AppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsWrite);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let deleted = state
        .deployment_service
        .purge_asset_cache(project_id, Some(environment_id))
        .await
        .map_err(Problem::from)?;

    Ok(Json(AssetCachePurgeResponse { deleted }))
}

#[cfg(test)]
pub(crate) mod tests {

    /// #1795: the purge endpoints are in the OpenAPI document, so the console
    /// calls them through the generated client and sees a refusal.
    #[test]
    fn asset_cache_purge_endpoints_are_documented() {
        use utoipa::OpenApi;
        let doc = super::DeploymentsApiDoc::openapi();
        for path in [
            "/projects/{project_id}/asset-cache",
            "/projects/{project_id}/environments/{environment_id}/asset-cache",
        ] {
            let item = doc
                .paths
                .paths
                .get(path)
                .unwrap_or_else(|| panic!("{path} is documented"));
            assert!(item.delete.is_some(), "{path} documents DELETE");
        }
        let schemas = doc.components.expect("components").schemas;
        assert!(schemas.contains_key("AssetCachePurgeResponse"));
    }

    /// The refusal names the variable to rename and where it is, and keeps
    /// the cause for a caller that matches on it.
    #[test]
    fn variables_that_cannot_be_files_answer_422_and_keep_their_cause() {
        use crate::services::services::DeploymentError;
        use std::error::Error;

        let error = DeploymentError::JobVariablesUndeliverable {
            project_id: 3,
            environment_id: 5,
            deployment_id: 9,
            container_id: "abc123".to_string(),
            source: temps_workload_env::EnvError::NotAFileName {
                name: "my-api-token".to_string(),
            },
        };
        assert!(matches!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<temps_workload_env::EnvError>()),
            Some(temps_workload_env::EnvError::NotAFileName { name }) if name == "my-api-token"
        ));
        let problem = temps_core::problemdetails::Problem::from(error);
        assert_eq!(
            problem.status_code,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
        let body = serde_json::to_string(&problem.body).unwrap();
        for part in [
            "container abc123",
            "deployment 9",
            "project 3",
            "environment 5",
            "my-api-token",
        ] {
            assert!(body.contains(part), "{part}: {body}");
        }
    }

    mod lifecycle_conflict_tests {
        use crate::services::services::DeploymentError;
        use axum::http::StatusCode;
        use temps_core::problemdetails::Problem;

        #[test]
        fn refused_pause_or_resume_is_a_409_naming_the_state() {
            let problem = Problem::from(DeploymentError::DeploymentStateConflict {
                deployment_id: 9,
                operation: "resume",
                state: "stopped".to_string(),
                expected: "paused",
            });
            assert_eq!(problem.status_code, StatusCode::CONFLICT);
            let body = serde_json::to_string(&problem.body).unwrap();
            assert!(body.contains("deployment 9"), "{body}");
            assert!(body.contains("'stopped'"), "{body}");
        }
    }

    mod activity_graph_days_tests {
        use super::super::{activity_graph_days_valid, MAX_ACTIVITY_GRAPH_DAYS};

        #[test]
        fn days_must_be_within_the_supported_range() {
            for days in [1, 7, 365, MAX_ACTIVITY_GRAPH_DAYS] {
                assert!(activity_graph_days_valid(days), "{days}");
            }
            for days in [0, -1, i32::MIN, MAX_ACTIVITY_GRAPH_DAYS + 1, i32::MAX] {
                assert!(!activity_graph_days_valid(days), "{days}");
            }
        }
    }

    mod activity_graph_route_tests {
        use super::super::*;
        use axum::body::{to_bytes, Body};
        use axum::http::Request;
        use temps_test_utils::TestDatabase;
        use tower::ServiceExt;

        #[tokio::test]
        async fn days_out_of_range_get_a_problem_and_anonymous_requests_a_401() {
            let Ok(test_db) = TestDatabase::with_migrations().await else {
                println!("Skipping activity graph route test: no test database");
                return;
            };
            let temp_dir =
                std::env::temp_dir().join(format!("test_graph_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&temp_dir).expect("create temp dir");
            let app_state =
                super::create_test_app_state_for_http(test_db.connection_arc(), temp_dir.clone())
                    .await;
            let app = Router::new()
                .route("/deployments/activity-graph", get(get_activity_graph))
                .with_state(app_state);

            for days in [0, 367] {
                let mut request = Request::builder()
                    .uri(format!("/deployments/activity-graph?days={days}"))
                    .body(Body::empty())
                    .expect("build request");
                request
                    .extensions_mut()
                    .insert(super::create_test_auth_context());
                let response = app.clone().oneshot(request).await.expect("route responds");
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "days={days}");
                let content_type = response.headers()[axum::http::header::CONTENT_TYPE].clone();
                assert_eq!(content_type, "application/problem+json");
                let body = to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("read body");
                let body = String::from_utf8_lossy(&body);
                assert!(body.contains(&format!("got {days}")), "{body}");
            }

            let anonymous = Request::builder()
                .uri("/deployments/activity-graph?days=7")
                .body(Body::empty())
                .expect("build request");
            let response = app.oneshot(anonymous).await.expect("route responds");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            std::fs::remove_dir_all(&temp_dir).ok();
        }
    }

    mod job_log_tail_tests {
        use super::super::{validate_job_log_tail, MAX_JOB_LOG_TAIL_LINES};
        use axum::http::StatusCode;

        #[test]
        fn omitted_tail_reads_the_whole_log() {
            assert_eq!(
                validate_job_log_tail(None, "build_image", 7).ok(),
                Some(None)
            );
        }

        #[test]
        fn tail_within_range_is_accepted() {
            for lines in [1, 10_000, MAX_JOB_LOG_TAIL_LINES] {
                assert_eq!(
                    validate_job_log_tail(Some(lines), "build_image", 7).ok(),
                    Some(Some(lines))
                );
            }
        }

        #[test]
        fn tail_out_of_range_is_a_400_with_context() {
            for lines in [0, MAX_JOB_LOG_TAIL_LINES + 1] {
                let problem = validate_job_log_tail(Some(lines), "build_image", 7).unwrap_err();
                assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
                let body = serde_json::to_string(&problem.body).unwrap();
                assert!(body.contains("build_image"), "{body}");
                assert!(body.contains("deployment 7"), "{body}");
            }
        }
    }

    mod job_logs_read_failure_tests {
        use super::super::job_logs_read_failure;
        use axum::http::StatusCode;
        use temps_entities::types::JobStatus;

        fn not_found() -> std::io::Error {
            std::io::Error::new(std::io::ErrorKind::NotFound, "no such file")
        }

        #[test]
        fn jobs_without_output_yet_return_an_empty_log() {
            for status in [
                JobStatus::Pending,
                JobStatus::Waiting,
                JobStatus::Running,
                JobStatus::Skipped,
                JobStatus::Cancelled,
            ] {
                let result = job_logs_read_failure("deploy_container", 2, &status, &not_found());
                assert_eq!(result.ok().as_deref(), Some(""), "status {status}");
            }
        }

        #[test]
        fn finished_jobs_with_missing_logs_return_404_with_context() {
            for status in [JobStatus::Success, JobStatus::Failure] {
                let problem = job_logs_read_failure("build_image", 7, &status, &not_found())
                    .expect_err("finished job without logs must be an error");
                assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
                let body = serde_json::to_string(&problem.body).unwrap_or_default();
                assert!(body.contains("build_image"), "{body}");
                assert!(body.contains('7'), "{body}");
            }
        }

        #[test]
        fn other_read_failures_stay_500() {
            let error = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
            let problem = job_logs_read_failure("build_image", 7, &JobStatus::Pending, &error)
                .expect_err("permission errors are real failures");
            assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        }
    }
    use super::*;
    use async_trait::async_trait;
    use axum::Router;
    use futures::StreamExt;
    use std::sync::Arc;
    use temps_config::ConfigService;
    use temps_core::ProjectAccessChecker;
    use temps_deployment_logs::{DockerLogService, LogService};
    use temps_entities::upstream_config::UpstreamList;
    use temps_test_utils::TestDatabase;
    use tokio::time::{timeout, Duration};
    use tokio_tungstenite::{connect_async, tungstenite::Message as WsMessage};

    #[test]
    fn external_hosting_refusal_is_a_conflict_that_names_the_project() {
        let problem = Problem::from(
            crate::services::services::DeploymentError::ProjectHostedExternally {
                project_id: 7,
                project_name: "edge-app".to_string(),
                reason: "edge-app runs outside Temps".to_string(),
            },
        );
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(
            problem.body.get("title").and_then(|value| value.as_str()),
            Some("Project Runs Outside Temps")
        );
        assert_eq!(
            problem.body.get("detail").and_then(|value| value.as_str()),
            Some("edge-app runs outside Temps")
        );
    }

    /// Test double for handlers unrelated to sensitive-action gating --
    /// always allows, so existing tests built before that gate was added
    /// don't need to know about it.
    struct AllowAllSensitiveActions;

    #[async_trait]
    impl temps_core::SensitiveActionAuthorizer for AllowAllSensitiveActions {
        async fn authorize(
            &self,
            _action: &temps_core::SensitiveAction,
            _principal: &temps_core::SensitiveActionPrincipal,
        ) -> Result<
            temps_core::SensitiveActionDecision,
            temps_core::SensitiveActionAuthorizationError,
        > {
            Ok(temps_core::SensitiveActionDecision::Allow)
        }
    }

    struct MediaWithoutDeploymentsRead;

    #[async_trait]
    impl ProjectAccessChecker for MediaWithoutDeploymentsRead {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(true)
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(Some(vec!["projects:read".to_string()]))
        }
    }

    /// A checker that denies every project — used to prove that
    /// `get_activity_graph` now enforces project access instead of relying on
    /// `RequireAuth` alone (which only proves *some* authenticated user, not
    /// which projects they may see).
    struct DenyAllProjectAccess;

    #[async_trait]
    impl ProjectAccessChecker for DenyAllProjectAccess {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(false)
        }
    }

    fn websocket_origin_headers(origin: &str, host: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, origin.parse().expect("valid test origin"));
        headers.insert(header::HOST, host.parse().expect("valid test host"));
        headers
    }

    #[test]
    fn websocket_origin_requires_same_authority() {
        assert!(validate_websocket_origin(&websocket_origin_headers(
            "https://console.example.com",
            "console.example.com"
        ))
        .is_ok());
        assert!(validate_websocket_origin(&websocket_origin_headers(
            "https://attacker.example.com",
            "console.example.com"
        ))
        .is_err());
        assert!(validate_websocket_origin(&websocket_origin_headers(
            "http://localhost:4000",
            "localhost:3000"
        ))
        .is_err());
    }

    #[test]
    fn container_read_handlers_enforce_credential_project_scope() {
        let source = include_str!("deployments.rs");
        for handler_name in [
            "list_containers",
            "get_container_logs_by_id",
            "get_container_logs",
            "list_container_history",
            "list_deployment_container_logs",
            "get_deployment_container_log_content",
        ] {
            let fn_start = source
                .find(&format!("pub async fn {handler_name}"))
                .unwrap_or_else(|| panic!("{handler_name} handler not found in source"));
            let after_start = &source[fn_start + 1..];
            let next_fn_offset = after_start
                .find("pub async fn")
                .unwrap_or(after_start.len());
            let fn_body = &source[fn_start..fn_start + 1 + next_fn_offset];

            assert!(
                fn_body.contains("project_scope_guard!(auth, project_id)"),
                "{handler_name} must reject credentials scoped to another project"
            );
        }
    }

    /// Extract the body of `pub async fn {handler_name}` up to the next
    /// `pub async fn` in `source`.
    fn handler_source<'a>(source: &'a str, handler_name: &str) -> &'a str {
        let fn_start = source
            .find(&format!("pub async fn {handler_name}("))
            .unwrap_or_else(|| panic!("{handler_name} handler not found in source"));
        let after_start = &source[fn_start + 1..];
        let next_fn_offset = after_start
            .find("pub async fn")
            .unwrap_or(after_start.len());
        &source[fn_start..fn_start + 1 + next_fn_offset]
    }

    #[test]
    fn container_env_and_metrics_handlers_enforce_credential_project_scope() {
        let source = include_str!("deployments.rs");
        for handler_name in [
            "get_container_environment_variable",
            "get_container_metrics",
            "get_container_metrics_history",
            "stream_container_metrics",
            "stop_container",
            "start_container",
            "restart_container",
        ] {
            assert!(
                handler_source(source, handler_name)
                    .contains("project_scope_guard!(auth, project_id)"),
                "{handler_name} must reject credentials scoped to another project"
            );
        }
    }

    #[test]
    fn container_lifecycle_handlers_require_deployment_write_permission() {
        let source = include_str!("deployments.rs");
        for handler_name in ["stop_container", "start_container", "restart_container"] {
            let body = handler_source(source, handler_name);
            assert!(
                body.contains("DeploymentsWrite"),
                "{handler_name} must be gated on DeploymentsWrite"
            );
            assert!(
                !body.contains("EnvironmentsWrite"),
                "{handler_name} must not be gated on the env-var permission EnvironmentsWrite"
            );
        }
    }

    #[test]
    fn send_failure_report_requires_deployment_write_permission() {
        let source = include_str!("failure_report.rs");
        let body = handler_source(source, "send_failure_report");
        assert!(
            body.contains("permission_guard!(auth, DeploymentsWrite)"),
            "send_failure_report triggers an outbound report and must require DeploymentsWrite"
        );
        assert!(
            !body.contains("DeploymentsRead"),
            "send_failure_report must not be reachable with DeploymentsRead alone"
        );
        assert!(body.contains("project_scope_guard!(auth, project_id)"));
    }

    #[test]
    fn websocket_origin_allows_non_browser_clients_without_origin() {
        assert!(validate_websocket_origin(&HeaderMap::new()).is_ok());
    }

    #[test]
    fn latest_deployment_media_project_ids_are_validated_and_deduplicated() {
        assert_eq!(parse_project_ids("3, 2,3").expect("valid IDs"), vec![3, 2]);
        assert!(parse_project_ids("").is_err());
        assert!(parse_project_ids("1,not-an-id").is_err());
        let too_many = (1..=101)
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_project_ids(&too_many).is_err());
    }

    #[test]
    fn latest_deployment_media_is_registered_in_openapi() {
        let document = DeploymentsApiDoc::openapi();
        assert!(document
            .paths
            .paths
            .contains_key("/deployments/latest-media"));
    }

    #[test]
    fn the_suggested_fix_is_published_with_the_failure() {
        let document = serde_json::to_value(DeploymentsApiDoc::openapi()).unwrap();
        let schemas = &document["components"]["schemas"];
        let property = schemas["DeploymentFailureInfo"]["properties"]["suggested_fix"].to_string();
        assert!(
            property.contains("#/components/schemas/SuggestedFix"),
            "{property}"
        );
        for name in ["SuggestedFix", "ContainerCapability"] {
            assert!(schemas[name].is_object(), "{name} missing");
        }
    }

    fn public_compose_service_url(
        settings: &AppSettings,
        strategy: PublicHostnameStrategy,
        environment: &str,
        service: &str,
        public_ports: &[temps_entities::preset::ComposePublicPort],
        proxy_port: u16,
    ) -> Option<String> {
        public_compose_service_urls(
            settings,
            strategy,
            environment,
            service,
            public_ports,
            proxy_port,
        )
        .into_iter()
        .next()
        .map(|route| route.url)
    }

    #[test]
    fn compose_service_exposes_one_url_per_public_port() {
        let settings = AppSettings {
            external_url: Some("http://localhost:3013".to_string()),
            preview_domain: "localho.st".to_string(),
            ..Default::default()
        };
        let route = |service: &str, port: u16| temps_entities::preset::ComposePublicPort {
            service: service.to_string(),
            port,
            ..Default::default()
        };
        let ports = vec![route("web", 80), route("trawl", 3000), route("trawl", 9222)];

        let urls = public_compose_service_urls(
            &settings,
            PublicHostnameStrategy::Standard,
            "browser-production",
            "trawl",
            &ports,
            8210,
        );
        assert_eq!(
            urls,
            vec![
                crate::handlers::types::ServicePublicUrl {
                    service: "trawl".to_string(),
                    port: 3000,
                    url: "http://trawl--browser-production.localho.st:3013".to_string(),
                },
                crate::handlers::types::ServicePublicUrl {
                    service: "trawl".to_string(),
                    port: 9222,
                    url: "http://trawl-9222--browser-production.localho.st:3013".to_string(),
                },
            ]
        );
    }

    #[test]
    fn compose_visit_urls_match_environment_url_for_primary_service() {
        let settings = AppSettings {
            external_url: Some("http://localhost:3013".to_string()),
            preview_domain: "localho.st".to_string(),
            ..Default::default()
        };
        let ports = vec![
            temps_entities::preset::ComposePublicPort {
                service: "nc".to_string(),
                port: 80,
                ..Default::default()
            },
            temps_entities::preset::ComposePublicPort {
                service: "admin".to_string(),
                port: 8080,
                ..Default::default()
            },
        ];

        assert_eq!(
            public_compose_service_url(
                &settings,
                PublicHostnameStrategy::Standard,
                "awesome-compose-nextcloud-postgres-production",
                "nc",
                &ports,
                8210,
            )
            .as_deref(),
            Some("http://awesome-compose-nextcloud-postgres-production.localho.st:3013")
        );
        assert_eq!(
            public_compose_service_url(
                &settings,
                PublicHostnameStrategy::Standard,
                "awesome-compose-nextcloud-postgres-production",
                "admin",
                &ports,
                8210,
            )
            .as_deref(),
            Some("http://admin--awesome-compose-nextcloud-postgres-production.localho.st:3013")
        );
        assert_eq!(
            public_compose_service_url(
                &settings,
                PublicHostnameStrategy::Standard,
                "awesome-compose-nextcloud-postgres-production",
                "database",
                &ports,
                8210,
            ),
            None
        );
    }

    #[test]
    fn compose_visit_url_uses_proxy_protocol_and_port_without_external_url() {
        let settings = AppSettings {
            external_url: None,
            preview_domain: "localho.st".to_string(),
            ..Default::default()
        };
        let ports = vec![temps_entities::preset::ComposePublicPort {
            service: "nc".to_string(),
            port: 80,
            ..Default::default()
        }];

        assert_eq!(
            public_compose_service_url(
                &settings,
                PublicHostnameStrategy::Standard,
                "awesome-compose-nextcloud-postgres-production",
                "nc",
                &ports,
                8210,
            )
            .as_deref(),
            Some("http://awesome-compose-nextcloud-postgres-production.localho.st:8210")
        );
    }

    async fn database_test_prerequisites_available() -> bool {
        if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_some() {
            return true;
        }

        tokio::process::Command::new("docker")
            .arg("info")
            .output()
            .await
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    #[derive(Clone)]
    struct MockAuditLogger;

    #[async_trait]
    impl temps_core::AuditLogger for MockAuditLogger {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    struct FailingAuditLogger;

    #[async_trait]
    impl temps_core::AuditLogger for FailingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Err(temps_core::AuditError::write(
                operation.operation_type(),
                "audit database unavailable",
            ))
        }
    }

    #[test]
    fn container_detail_masks_every_environment_variable_value() {
        let masked = mask_container_environment_variables(vec![
            ("PORT".to_string(), "3000".to_string()),
            (
                "OTEL_EXPORTER_OTLP_HEADERS".to_string(),
                "Authorization=Bearer hidden-token".to_string(),
            ),
        ]);

        assert_eq!(masked.len(), 2);
        assert!(masked.iter().all(|variable| variable.is_masked));
        assert!(masked.iter().all(|variable| variable.value == "***"));
    }

    #[test]
    fn container_environment_reveal_audit_excludes_plaintext() {
        let audit = ContainerEnvironmentVariableRevealedAudit {
            context: AuditContext {
                user_id: 42,
                ip_address: Some("127.0.0.1".to_string()),
                user_agent: "container-reveal-test".to_string(),
            },
            project_id: 7,
            environment_id: 8,
            container_id: "container-9".to_string(),
            variable_name: "DATABASE_URL".to_string(),
        };

        assert_eq!(
            temps_core::AuditOperation::operation_type(&audit),
            "CONTAINER_ENVIRONMENT_VARIABLE_REVEALED"
        );
        let serialized = temps_core::AuditOperation::serialize(&audit)
            .expect("container reveal audit should serialize");
        let payload: serde_json::Value =
            serde_json::from_str(&serialized).expect("audit payload should be JSON");
        assert_eq!(payload["project_id"], 7);
        assert_eq!(payload["environment_id"], 8);
        assert_eq!(payload["container_id"], "container-9");
        assert_eq!(payload["variable_name"], "DATABASE_URL");
        assert!(payload.get("value").is_none());
    }

    #[tokio::test]
    async fn container_environment_reveal_fails_closed_when_audit_fails() {
        let audit = ContainerEnvironmentVariableRevealedAudit {
            context: AuditContext {
                user_id: 42,
                ip_address: None,
                user_agent: "container-reveal-test".to_string(),
            },
            project_id: 7,
            environment_id: 8,
            container_id: "container-9".to_string(),
            variable_name: "DATABASE_URL".to_string(),
        };

        let problem = audit_container_environment_variable_reveal(&FailingAuditLogger, &audit)
            .await
            .expect_err("credential reveal must fail if audit persistence fails");

        assert_eq!(
            problem.body["title"],
            "Container environment variable could not be revealed"
        );
        assert_eq!(
            problem.body["detail"],
            "The audit record for this reveal could not be written"
        );
        assert_eq!(
            problem.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn container_environment_reveal_response_disables_storage() {
        let response =
            container_environment_variable_value_response("secret".to_string()).into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&header::HeaderValue::from_static("no-store"))
        );
    }

    struct MockImageBuilder;

    #[async_trait]
    impl temps_deployer::ImageBuilder for MockImageBuilder {
        async fn build_image(
            &self,
            _request: temps_deployer::BuildRequest,
        ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
            unimplemented!("mock")
        }
        async fn build_image_with_callback(
            &self,
            _request: temps_deployer::BuildRequestWithCallback,
        ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
            unimplemented!("mock")
        }
        async fn import_image(
            &self,
            _image_path: std::path::PathBuf,
            _tag: &str,
        ) -> Result<String, temps_deployer::BuilderError> {
            unimplemented!("mock")
        }
        async fn extract_from_image(
            &self,
            _image_name: &str,
            _source_path: &str,
            _destination_path: &std::path::Path,
        ) -> Result<(), temps_deployer::BuilderError> {
            unimplemented!("mock")
        }
        async fn list_images(&self) -> Result<Vec<String>, temps_deployer::BuilderError> {
            Ok(vec![])
        }
        async fn remove_image(
            &self,
            _image_name: &str,
        ) -> Result<(), temps_deployer::BuilderError> {
            Ok(())
        }
        async fn inspect_image(
            &self,
            _image_name: &str,
        ) -> Result<temps_deployer::ImageInfo, temps_deployer::BuilderError> {
            Ok(temps_deployer::ImageInfo {
                id: "sha256:mock".to_string(),
                architecture: "amd64".to_string(),
                os: "linux".to_string(),
                platform: "linux/amd64".to_string(),
                size_bytes: 0,
                tags: vec![],
                created: None,
                working_dir: None,
                config: None,
            })
        }
        async fn save_image(
            &self,
            _image_name: &str,
            _output_path: &std::path::Path,
        ) -> Result<(), temps_deployer::BuilderError> {
            Ok(())
        }
        fn get_native_platform(&self) -> String {
            "linux/amd64".to_string()
        }
    }

    struct MockGitProviderManager;

    #[async_trait]
    impl temps_git::GitProviderManagerTrait for MockGitProviderManager {
        async fn clone_repository(
            &self,
            _connection_id: i32,
            _repo_owner: &str,
            _repo_name: &str,
            _target_dir: &std::path::Path,
            _branch_or_ref: Option<&str>,
        ) -> Result<(), temps_git::GitProviderManagerError> {
            unimplemented!("mock")
        }
        async fn get_repository_info(
            &self,
            _connection_id: i32,
            _repo_owner: &str,
            _repo_name: &str,
        ) -> Result<temps_git::RepositoryInfo, temps_git::GitProviderManagerError> {
            unimplemented!("mock")
        }
        async fn download_archive(
            &self,
            _connection_id: i32,
            _repo_owner: &str,
            _repo_name: &str,
            _branch_or_ref: &str,
            _archive_path: &std::path::Path,
            _progress: Option<&temps_git::ArchiveProgressSender>,
        ) -> Result<(), temps_git::GitProviderManagerError> {
            unimplemented!("mock")
        }

        async fn push_files_and_create_pr(
            &self,
            _connection_id: i32,
            _owner: &str,
            _repo: &str,
            _branch: &str,
            _base_branch: &str,
            _files: Vec<(String, Vec<u8>)>,
            _commit_message: &str,
            _pr_title: &str,
            _pr_body: &str,
        ) -> Result<temps_git::PullRequest, temps_git::GitProviderManagerError> {
            Err(temps_git::GitProviderManagerError::Other(
                "not implemented in test".into(),
            ))
        }

        async fn get_connection_access_token(
            &self,
            _connection_id: i32,
        ) -> Result<(String, String), temps_git::GitProviderManagerError> {
            Err(temps_git::GitProviderManagerError::Other(
                "not implemented in test".into(),
            ))
        }

        async fn mint_scoped_repo_token(
            &self,
            _connection_id: i32,
            _owner: &str,
            _repo: &str,
            _operation: temps_git::ScopedTokenOp,
        ) -> Result<temps_git::ScopedTokenGrant, temps_git::GitProviderManagerError> {
            Err(temps_git::GitProviderManagerError::Other(
                "not implemented in test".into(),
            ))
        }
    }

    struct MockStaticDeployer;

    #[async_trait]
    impl temps_deployer::static_deployer::StaticDeployer for MockStaticDeployer {
        async fn deploy(
            &self,
            _request: temps_deployer::static_deployer::StaticDeployRequest,
        ) -> Result<
            temps_deployer::static_deployer::StaticDeployResult,
            temps_deployer::static_deployer::StaticDeployError,
        > {
            unimplemented!("mock")
        }
        async fn get_deployment(
            &self,
            _project_slug: &str,
            _environment_slug: &str,
            _deployment_slug: &str,
        ) -> Result<
            temps_deployer::static_deployer::StaticDeploymentInfo,
            temps_deployer::static_deployer::StaticDeployError,
        > {
            unimplemented!("mock")
        }
        async fn list_files(
            &self,
            _project_slug: &str,
            _environment_slug: &str,
            _deployment_slug: &str,
        ) -> Result<
            Vec<temps_deployer::static_deployer::FileInfo>,
            temps_deployer::static_deployer::StaticDeployError,
        > {
            Ok(vec![])
        }
        async fn remove(
            &self,
            _project_slug: &str,
            _environment_slug: &str,
            _deployment_slug: &str,
        ) -> Result<(), temps_deployer::static_deployer::StaticDeployError> {
            Ok(())
        }
    }

    struct MockCronConfigService;

    #[async_trait]
    impl crate::jobs::CronConfigService for MockCronConfigService {
        async fn configure_crons(
            &self,
            _project_id: i32,
            _environment_id: i32,
            _cron_configs: Vec<crate::jobs::configure_crons::CronConfig>,
        ) -> Result<(), crate::jobs::configure_crons::CronConfigError> {
            Ok(())
        }
    }

    fn create_test_auth_context_for_role(role: temps_auth::Role) -> temps_auth::AuthContext {
        let user = temps_entities::users::Model {
            id: 1,
            name: "Test User".to_string(),
            email: "test@example.com".to_string(),
            password_hash: Some("hashed_password".to_string()),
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        temps_auth::AuthContext::new_session(user, role)
    }

    /// Helper to create a mock AuthContext for testing
    fn create_test_auth_context() -> temps_auth::AuthContext {
        create_test_auth_context_for_role(temps_auth::Role::Admin)
    }

    #[tokio::test]
    async fn managed_environment_variables_route_enforces_contract() {
        use axum::body::{to_bytes, Body};
        use axum::http::Request;
        use tower::ServiceExt;

        let app = Router::new().route(
            "/deployments/managed-environment-variables",
            axum::routing::get(list_managed_environment_variables),
        );

        let mut success_request = Request::builder()
            .uri("/deployments/managed-environment-variables?preset=nextjs")
            .body(Body::empty())
            .expect("build request");
        success_request
            .extensions_mut()
            .insert(create_test_auth_context());
        let success = app
            .clone()
            .oneshot(success_request)
            .await
            .expect("route responds");
        assert_eq!(success.status(), StatusCode::OK);
        let body = to_bytes(success.into_body(), usize::MAX)
            .await
            .expect("read response body");
        let variables: Vec<ManagedEnvironmentVariable> =
            serde_json::from_slice(&body).expect("managed-variable response");
        assert!(variables
            .iter()
            .any(|variable| variable.name == "SENTRY_DSN"));

        let mut invalid_request = Request::builder()
            .uri("/deployments/managed-environment-variables?preset=unknown")
            .body(Body::empty())
            .expect("build request");
        invalid_request
            .extensions_mut()
            .insert(create_test_auth_context());
        assert_eq!(
            app.clone()
                .oneshot(invalid_request)
                .await
                .expect("route responds")
                .status(),
            StatusCode::BAD_REQUEST
        );

        let unauthenticated = Request::builder()
            .uri("/deployments/managed-environment-variables?preset=nextjs")
            .body(Body::empty())
            .expect("build request");
        assert_eq!(
            app.clone()
                .oneshot(unauthenticated)
                .await
                .expect("route responds")
                .status(),
            StatusCode::UNAUTHORIZED
        );

        let mut forbidden_request = Request::builder()
            .uri("/deployments/managed-environment-variables?preset=nextjs")
            .body(Body::empty())
            .expect("build request");
        forbidden_request
            .extensions_mut()
            .insert(create_test_auth_context_for_role(temps_auth::Role::Reader));
        assert_eq!(
            app.oneshot(forbidden_request)
                .await
                .expect("route responds")
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn managed_environment_variables_route_is_in_openapi() {
        use utoipa::OpenApi;

        let spec = DeploymentsApiDoc::openapi();
        assert!(spec
            .paths
            .paths
            .contains_key("/deployments/managed-environment-variables"));
    }

    /// Helper to create a mock AuthContext with a persisted session (non-None
    /// session_id). Required for handlers that call `require_sensitive_action`,
    /// because a bare `new_session()` with `session_id: None` yields a `None`
    /// principal and causes an immediate 401 before the authorizer is consulted.
    fn create_test_auth_context_persisted_session() -> temps_auth::AuthContext {
        use temps_entities::users;
        let user = users::Model {
            id: 1,
            name: "Test User".to_string(),
            email: "test@example.com".to_string(),
            password_hash: Some("hashed_password".to_string()),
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        temps_auth::AuthContext::new_persisted_session(user, temps_auth::Role::Admin, 1)
    }

    #[test]
    fn reader_cannot_reveal_plaintext_container_environment_values() {
        let problem = require_container_environment_reveal(&create_test_auth_context_for_role(
            temps_auth::Role::Reader,
        ))
        .expect_err("reader must not reveal plaintext container environment values");

        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn admin_can_reveal_plaintext_container_environment_values() {
        require_container_environment_reveal(&create_test_auth_context_for_role(
            temps_auth::Role::Admin,
        ))
        .expect("admin should be allowed to reveal plaintext container environment values");
    }

    /// Helper to create a mock RequestMetadata for testing
    fn create_test_request_metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "127.0.0.1".to_string(),
            user_agent: "test-agent".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://127.0.0.1".to_string(),
            scheme: "http".to_string(),
            host: "127.0.0.1".to_string(),
            is_secure: false,
        }
    }

    #[tokio::test]
    async fn test_websocket_handler_end_to_end_with_server() {
        // FIXME: Flaky test - real-time log streaming timing issues.
        // Needs refactoring as a proper integration test.
        // Set TEMPS_FLAKY_TESTS=1 to enable.
        if std::env::var("TEMPS_FLAKY_TESTS").is_err() {
            println!("Flaky test skipped; set TEMPS_FLAKY_TESTS=1 to enable");
            return;
        }
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{deployment_jobs, deployments, environments, projects};

        // This test spins up a real Axum server and connects with a WebSocket client
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_ws_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        // Create test data in database
        // 1. Create a test project
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        // 2. Create a test environment
        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        // 3. Create a test deployment
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("in_progress".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )), // Empty metadata object
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        // 4. Create a test deployment job
        let job_log_id = format!("deployment-{}-job-test", deployment.id);
        let job = deployment_jobs::ActiveModel {
            deployment_id: Set(deployment.id),
            job_id: Set("test-job".to_string()),
            job_type: Set("build".to_string()),
            name: Set("Test Build Job".to_string()),
            log_id: Set(job_log_id.clone()),
            status: Set(temps_entities::types::JobStatus::Running),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment job");

        // Create a middleware that injects AuthContext for testing
        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                next.run(req).await
            },
        );

        // Create router with WebSocket routes and test auth middleware
        let app = Router::new()
            .route(
                "/api/projects/{project_id}/deployments/{deployment_id}/jobs/{job_id}/logs/tail",
                get(tail_deployment_job_logs),
            )
            .layer(auth_middleware)
            .with_state(app_state.clone());

        // Bind to a random port
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get local address");

        // Spawn server in background
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        // Give server time to start
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Test: Connect to deployment job logs endpoint
        let ws_url = format!(
            "ws://{}/api/projects/{}/deployments/{}/jobs/{}/logs/tail",
            addr, project.id, deployment.id, job.job_id
        );

        println!("Connecting to WebSocket at: {}", ws_url);
        let (mut ws_stream, response) = connect_async(&ws_url)
            .await
            .expect("Failed to connect to WebSocket");

        // Verify we didn't get a 401 Unauthorized
        if response.status() == 401 {
            panic!("WebSocket connection rejected with 401 Unauthorized - authentication failed!");
        }

        println!(
            "✅ WebSocket connection established (status: {})",
            response.status()
        );

        // Give WebSocket handler time to set up file watcher
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Write logs AFTER WebSocket connection so they can be streamed in real-time
        app_state
            .log_service
            .append_structured_log(
                &job_log_id,
                temps_deployment_logs::LogLevel::Info,
                "Job log line 1",
            )
            .await
            .expect("Failed to write job log");
        app_state
            .log_service
            .append_structured_log(
                &job_log_id,
                temps_deployment_logs::LogLevel::Info,
                "Job log line 2",
            )
            .await
            .expect("Failed to write job log");

        // Give time for logs to be picked up by the file watcher
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Verify log file was created and has content
        let log_path = app_state.log_service.get_log_path(&job_log_id);
        assert!(log_path.exists(), "Log file should exist at {:?}", log_path);
        let log_content = tokio::fs::read_to_string(&log_path)
            .await
            .expect("Failed to read log file");
        println!("Log file content:\n{}", log_content);
        assert!(!log_content.is_empty(), "Log file should have content");

        // Receive messages
        let mut messages = Vec::new();

        // Try to receive messages for up to 5 seconds (file watcher polls every 100ms)
        while let Some(result) = timeout(Duration::from_secs(5), ws_stream.next())
            .await
            .ok()
            .flatten()
        {
            match result {
                Ok(WsMessage::Text(text)) => {
                    println!("Received message: {}", text);
                    messages.push(text);
                    if messages.len() >= 2 {
                        break; // Got expected number of messages
                    }
                }
                Ok(WsMessage::Close(_)) => {
                    println!("WebSocket closed");
                    break;
                }
                Err(e) => {
                    panic!("WebSocket error: {}", e);
                }
                _ => {}
            }
        }

        // Verify we received the messages
        assert_eq!(
            messages.len(),
            2,
            "Should receive 2 log messages. Log file has content but WebSocket didn't stream it."
        );

        // Verify raw log format (not JSON)
        for (i, msg) in messages.iter().enumerate() {
            assert!(
                msg.contains(&format!("Job log line {}", i + 1)),
                "Log should contain expected text. Got: '{}'",
                msg
            );
        }

        println!("✅ Received {} raw log messages", messages.len());

        // Close connection
        let _ = ws_stream.close(None).await;

        println!("✅ End-to-end WebSocket handler test completed");
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    /// Helper: create a real Docker container that echoes known log lines, then exits.
    /// Returns the actual Docker container ID.
    async fn create_test_docker_container(
        docker: &bollard::Docker,
        name: &str,
        log_lines: &[&str],
    ) -> Option<String> {
        use bollard::models::ContainerCreateBody;
        use bollard::query_parameters::{
            CreateContainerOptionsBuilder, RemoveContainerOptions, StartContainerOptions,
            WaitContainerOptionsBuilder,
        };
        use futures::TryStreamExt;

        // Docker can be available while the registry is intentionally
        // unreachable. Do not make these unit tests depend on a network pull;
        // callers skip when the local fixture image is absent.
        if docker.inspect_image("alpine:latest").await.is_err() {
            return None;
        }

        // Build a shell command that echoes each line to stdout
        let echo_cmds: Vec<String> = log_lines.iter().map(|l| format!("echo '{}'", l)).collect();
        let cmd = echo_cmds.join(" && ");

        let container_name = format!("temps-test-{}-{}", name, uuid::Uuid::new_v4());

        // Remove any leftover container with the same name
        let _ = docker
            .remove_container(
                &container_name,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        let resp = docker
            .create_container(
                Some(
                    CreateContainerOptionsBuilder::new()
                        .name(&container_name)
                        .build(),
                ),
                ContainerCreateBody {
                    image: Some("alpine:latest".to_string()),
                    cmd: Some(vec!["sh".to_string(), "-c".to_string(), cmd]),
                    ..Default::default()
                },
            )
            .await
            .expect("Failed to create test Docker container");

        let container_id = resp.id;

        docker
            .start_container(&container_id, None::<StartContainerOptions>)
            .await
            .expect("Failed to start test Docker container");

        // Wait for the container to finish
        let _ = docker
            .wait_container(
                &container_id,
                Some(WaitContainerOptionsBuilder::new().build()),
            )
            .try_collect::<Vec<_>>()
            .await;

        Some(container_id)
    }

    /// Helper: remove a Docker container created for testing.
    async fn cleanup_test_docker_container(docker: &bollard::Docker, container_id: &str) {
        use bollard::query_parameters::RemoveContainerOptions;
        let _ = docker
            .remove_container(
                container_id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
    }

    #[tokio::test]
    async fn test_container_logs_by_id_websocket() {
        let docker = match bollard::Docker::connect_with_local_defaults() {
            Ok(d) => d,
            Err(_) => {
                println!("Docker not available, skipping test");
                return;
            }
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping test");
            return;
        }

        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{
            deployment_containers as containers, deployments, environments, projects,
        };

        // Create a real Docker container with known log output
        let Some(real_container_id) = create_test_docker_container(
            &docker,
            "logs-by-id",
            &["Container log line 1", "Container log line 2"],
        )
        .await
        else {
            println!("alpine:latest is unavailable, skipping Docker log test");
            return;
        };

        // Setup test database and services
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_ws_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        // Create test data - use Dockerfile preset (not Static) since container
        // logs are only available for server-type projects
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Dockerfile),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("running".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        // Update environment with current_deployment_id
        let mut env_active: environments::ActiveModel = environment.into();
        env_active.current_deployment_id = Set(Some(deployment.id));
        let environment = env_active
            .update(&*db)
            .await
            .expect("Failed to update environment with deployment");

        // Create a DB container record pointing to the real Docker container
        let now = chrono::Utc::now();
        let container = containers::ActiveModel {
            deployment_id: Set(deployment.id),
            container_id: Set(real_container_id.clone()),
            container_name: Set("test-container".to_string()),
            container_port: Set(Some(8080)),
            image_name: Set(Some("alpine:latest".to_string())),
            status: Set(Some("running".to_string())),
            created_at: Set(now),
            deployed_at: Set(now),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test container");

        // Create auth middleware
        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                next.run(req).await
            },
        );

        // Create router
        let app = Router::new()
            .route(
                "/api/projects/{project_id}/environments/{environment_id}/containers/{container_id}/logs",
                get(get_container_logs_by_id),
            )
            .layer(auth_middleware)
            .with_state(app_state.clone());

        // Start server
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get local address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        // Connect to WebSocket
        let ws_url = format!(
            "ws://{}/api/projects/{}/environments/{}/containers/{}/logs",
            addr, project.id, environment.id, container.container_id
        );

        println!("Connecting to WebSocket at: {}", ws_url);
        let (mut ws_stream, response) = connect_async(&ws_url)
            .await
            .expect("Failed to connect to WebSocket");

        if response.status() == 401 {
            panic!("WebSocket connection rejected with 401 Unauthorized - authentication failed!");
        }

        println!(
            "WebSocket connection established (status: {})",
            response.status()
        );

        // Receive messages
        let mut messages = Vec::new();

        while let Some(result) = timeout(Duration::from_secs(5), ws_stream.next())
            .await
            .ok()
            .flatten()
        {
            match result {
                Ok(WsMessage::Text(text)) => {
                    println!("Received message: {}", text);
                    messages.push(text);
                    if messages.len() >= 2 {
                        break;
                    }
                }
                Ok(WsMessage::Close(_)) => {
                    println!("WebSocket closed");
                    break;
                }
                Err(e) => {
                    panic!("WebSocket error: {}", e);
                }
                _ => {}
            }
        }

        // Verify messages - logs might come as a single message or multiple
        println!("Total messages received: {}", messages.len());
        for (i, msg) in messages.iter().enumerate() {
            println!("Message {}: '{}'", i, msg);
        }

        assert!(!messages.is_empty(), "Should receive at least 1 message");

        // Check that both log lines are present (they might be in one message or separate)
        let all_logs = messages.join("");
        assert!(
            all_logs.contains("Container log line 1"),
            "Logs should contain line 1. Got: '{}'",
            all_logs
        );
        assert!(
            all_logs.contains("Container log line 2"),
            "Logs should contain line 2. Got: '{}'",
            all_logs
        );

        println!("Received {} raw container log messages", messages.len());

        let _ = ws_stream.close(None).await;

        // Cleanup
        cleanup_test_docker_container(&docker, &real_container_id).await;
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    /// Regression test for the container-logs infinite-reconnect-loop bug:
    /// when `deployment_containers.container_id` no longer resolves in
    /// Docker (e.g. an old/removed container), the handler used to upgrade
    /// the WebSocket and then close it with a codeless Close frame. The
    /// frontend only treats `event.code === 1000` as "stop retrying", so a
    /// codeless close read as abnormal and reconnected forever. This asserts
    /// the handler now closes with an explicit normal-closure (1000) code.
    #[tokio::test]
    async fn test_container_logs_by_id_stale_container_closes_with_error() {
        let docker = match bollard::Docker::connect_with_local_defaults() {
            Ok(d) => d,
            Err(_) => {
                println!("Docker not available, skipping test");
                return;
            }
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping test");
            return;
        }

        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{
            deployment_containers as containers, deployments, environments, projects,
        };

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_ws_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project-stale".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Dockerfile),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("running".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        let mut env_active: environments::ActiveModel = environment.into();
        env_active.current_deployment_id = Set(Some(deployment.id));
        let environment = env_active
            .update(&*db)
            .await
            .expect("Failed to update environment with deployment");

        // DB row for a container Docker no longer knows about -- simulates
        // an old container that was since removed/recreated.
        let now = chrono::Utc::now();
        let stale_container_id = format!("stale-{}", uuid::Uuid::new_v4());
        let container = containers::ActiveModel {
            deployment_id: Set(deployment.id),
            container_id: Set(stale_container_id.clone()),
            container_name: Set("test-container".to_string()),
            container_port: Set(Some(8080)),
            image_name: Set(Some("alpine:latest".to_string())),
            status: Set(Some("running".to_string())),
            created_at: Set(now),
            deployed_at: Set(now),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test container");

        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                next.run(req).await
            },
        );

        let app = Router::new()
            .route(
                "/api/projects/{project_id}/environments/{environment_id}/containers/{container_id}/logs",
                get(get_container_logs_by_id),
            )
            .layer(auth_middleware)
            .with_state(app_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get local address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let ws_url = format!(
            "ws://{}/api/projects/{}/environments/{}/containers/{}/logs",
            addr, project.id, environment.id, container.container_id
        );

        let (mut ws_stream, response) = connect_async(&ws_url)
            .await
            .expect("Failed to connect to WebSocket");
        if response.status() == 401 {
            panic!("WebSocket connection rejected with 401 Unauthorized - authentication failed!");
        }

        let mut close_code = None;
        while let Some(result) = timeout(Duration::from_secs(5), ws_stream.next())
            .await
            .ok()
            .flatten()
        {
            match result {
                Ok(WsMessage::Text(text)) => {
                    println!("Received error message: {}", text);
                    assert!(
                        text.contains("Failed to get container logs"),
                        "Expected the not-found error payload, got: '{}'",
                        text
                    );
                }
                Ok(WsMessage::Close(frame)) => {
                    close_code = frame.map(|f| u16::from(f.code));
                    break;
                }
                Err(e) => {
                    panic!("WebSocket error: {}", e);
                }
                _ => {}
            }
        }

        assert_eq!(
            close_code,
            Some(1011),
            "An unavailable container is a stream failure and must use 1011 so \
             clients do not confuse it with a completed historical stream"
        );

        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[tokio::test]
    async fn test_filtered_container_logs_websocket() {
        let docker = match bollard::Docker::connect_with_local_defaults() {
            Ok(d) => d,
            Err(_) => {
                println!("Docker not available, skipping test");
                return;
            }
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping test");
            return;
        }

        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{
            deployment_containers as containers, deployments, environments, projects,
        };

        // Create real Docker containers with known log output
        let Some(real_container1_id) =
            create_test_docker_container(&docker, "filtered-web", &["Web container log 1"]).await
        else {
            println!("alpine:latest is unavailable, skipping Docker log test");
            return;
        };
        let Some(real_container2_id) =
            create_test_docker_container(&docker, "filtered-db", &["DB container log 1"]).await
        else {
            cleanup_test_docker_container(&docker, &real_container1_id).await;
            println!("alpine:latest is unavailable, skipping Docker log test");
            return;
        };

        // Setup test database and services
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_ws_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        // Create test data - use Dockerfile preset (not Static) since container
        // logs are only available for server-type projects
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Dockerfile),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("running".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        // Update environment with current_deployment_id
        let mut env_active: environments::ActiveModel = environment.into();
        env_active.current_deployment_id = Set(Some(deployment.id));
        let environment = env_active
            .update(&*db)
            .await
            .expect("Failed to update environment with deployment");

        // Create DB container records pointing to real Docker containers
        let now = chrono::Utc::now();
        let _container1 = containers::ActiveModel {
            deployment_id: Set(deployment.id),
            container_id: Set(real_container1_id.clone()),
            container_name: Set("web-container".to_string()),
            container_port: Set(Some(8080)),
            image_name: Set(Some("alpine:latest".to_string())),
            status: Set(Some("running".to_string())),
            created_at: Set(now),
            deployed_at: Set(now),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create container 1");

        // Note: get_filtered_container_logs picks the first container (or by name),
        // so this test verifies the "no name filter" path which returns the first container.
        // We test that we get logs from at least one real container.

        // Create auth middleware
        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                next.run(req).await
            },
        );

        // Create router - use container_name query param to target the web container
        let app = Router::new()
            .route(
                "/api/projects/{project_id}/environments/{environment_id}/container-logs",
                get(get_container_logs),
            )
            .layer(auth_middleware)
            .with_state(app_state.clone());

        // Start server
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get local address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        // Connect to WebSocket (no container_name filter → picks first container)
        let ws_url = format!(
            "ws://{}/api/projects/{}/environments/{}/container-logs",
            addr, project.id, environment.id
        );

        println!("Connecting to WebSocket at: {}", ws_url);
        let (mut ws_stream, response) = connect_async(&ws_url)
            .await
            .expect("Failed to connect to WebSocket");

        if response.status() == 401 {
            panic!("WebSocket connection rejected with 401 Unauthorized - authentication failed!");
        }

        println!(
            "WebSocket connection established (status: {})",
            response.status()
        );

        // Receive messages
        let mut messages = Vec::new();

        while let Some(result) = timeout(Duration::from_secs(5), ws_stream.next())
            .await
            .ok()
            .flatten()
        {
            match result {
                Ok(WsMessage::Text(text)) => {
                    println!("Received message: {}", text);
                    messages.push(text);
                    break; // We only need one message to verify
                }
                Ok(WsMessage::Close(_)) => {
                    println!("WebSocket closed");
                    break;
                }
                Err(e) => {
                    panic!("WebSocket error: {}", e);
                }
                _ => {}
            }
        }

        // Verify we got logs from the container
        println!("Total messages received: {}", messages.len());
        for (i, msg) in messages.iter().enumerate() {
            println!("Message {}: '{}'", i, msg);
        }

        assert!(!messages.is_empty(), "Should receive at least 1 message");

        let all_logs = messages.join("");
        assert!(
            all_logs.contains("Web container"),
            "Should receive web container logs. Got: '{}'",
            all_logs
        );

        println!(
            "Received {} raw log messages from container",
            messages.len()
        );

        let _ = ws_stream.close(None).await;

        // Cleanup
        cleanup_test_docker_container(&docker, &real_container1_id).await;
        cleanup_test_docker_container(&docker, &real_container2_id).await;
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    // =============================================================================
    // HTTP Endpoint E2E Tests
    // =============================================================================

    /// Helper to create test app state for HTTP tests
    pub(crate) async fn create_test_app_state_for_http(
        db: Arc<sea_orm::DatabaseConnection>,
        temp_dir: std::path::PathBuf,
    ) -> Arc<AppState> {
        let log_service = Arc::new(LogService::new(temp_dir.clone()));
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults().expect("Failed to connect to Docker"),
        );
        let docker_handle = Arc::new(temps_core::DockerHandle::available(docker.clone()));
        let docker_log_service = Arc::new(DockerLogService::new(docker_handle.clone()));

        let server_config = Arc::new(
            temps_config::ServerConfig::new(
                "127.0.0.1:0".to_string(),
                "postgresql://test:test@localhost:5432/test".to_string(),
                None,
                None,
            )
            .expect("Failed to create server config"),
        );
        let config_service = Arc::new(ConfigService::new(server_config, db.clone()));

        let (job_sender, _job_receiver) = tokio::sync::broadcast::channel(100);
        let queue_service: Arc<dyn temps_core::JobQueue> =
            Arc::new(temps_queue::BroadcastQueueService::new(job_sender));

        let deployer: Arc<dyn temps_deployer::ContainerDeployer> =
            Arc::new(temps_deployer::docker::DockerRuntime::new(
                docker.clone(),
                false,
                "temps-test".to_string(),
            ));

        let encryption_service = Arc::new(
            temps_core::EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("Failed to create test encryption service"),
        );

        let deployment_service = Arc::new(crate::services::services::DeploymentService::new(
            db.clone(),
            log_service.clone(),
            config_service.clone(),
            queue_service.clone(),
            docker_log_service,
            docker_handle,
            deployer,
            Arc::new(MockImageBuilder),
            encryption_service.clone(),
            temps_registry_logins::NoRegistryLogins::source(),
        ));

        let deployment_token_service = Arc::new(
            crate::services::deployment_token_service::DeploymentTokenService::new(
                db.clone(),
                encryption_service.clone(),
            ),
        );

        let cron_service = Arc::new(
            crate::services::database_cron_service::DatabaseCronConfigService::new(
                db.clone(),
                queue_service.clone(),
                deployment_token_service,
                encryption_service.clone(),
            )
            .expect("cron service"),
        );

        let remote_deployment_service =
            Arc::new(crate::services::RemoteDeploymentService::new(db.clone()));
        let external_service_manager = Arc::new(temps_providers::ExternalServiceManager::new(
            db.clone(),
            encryption_service.clone(),
            docker.clone(),
            Arc::new(temps_providers::DnsRegistry::new(db.clone())),
        ));

        let dsn_service = Arc::new(temps_error_tracking::DSNService::new(db.clone()));

        let workflow_planner = Arc::new(crate::services::workflow_planner::WorkflowPlanner::new(
            db.clone(),
            log_service.clone(),
            external_service_manager,
            config_service.clone(),
            dsn_service,
            encryption_service.clone(),
        ));

        let rustfs_service = Arc::new(temps_providers::externalsvc::RustfsService::new(
            "test".to_string(),
            docker,
            Arc::new(
                temps_core::EncryptionService::new(
                    "0000000000000000000000000000000000000000000000000000000000000000",
                )
                .expect("enc"),
            ),
        ));
        let blob_service = Some(Arc::new(temps_blob::BlobService::new(rustfs_service)));

        // Use noop screenshot provider via env var
        // SAFETY: This is test-only code; tests are run single-threaded or this env var
        // is idempotent (always set to the same value).
        unsafe {
            std::env::set_var("TEMPS_SCREENSHOT_PROVIDER", "noop");
        }
        let screenshot_service = Arc::new(
            temps_screenshots::ScreenshotService::new(config_service)
                .await
                .expect("Failed to create screenshot service"),
        );

        let capture_guard = Arc::new(crate::jobs::DeploymentCaptureGuard::default());
        let workflow_executor = Arc::new(crate::services::WorkflowExecutionService::new(
            db.clone(),
            queue_service.clone(),
            Arc::new(MockGitProviderManager) as Arc<dyn temps_git::GitProviderManagerTrait>,
            Arc::new(MockImageBuilder) as Arc<dyn temps_deployer::ImageBuilder>,
            Arc::new(temps_deployer::docker::DockerRuntime::new(
                Arc::new(bollard::Docker::connect_with_local_defaults().expect("docker")),
                false,
                "temps-test".to_string(),
            )) as Arc<dyn temps_deployer::ContainerDeployer>,
            Arc::new(MockStaticDeployer)
                as Arc<dyn temps_deployer::static_deployer::StaticDeployer>,
            log_service.clone(),
            Arc::new(MockCronConfigService) as Arc<dyn crate::jobs::CronConfigService>,
            Arc::new(crate::jobs::NoOpMetricAlertConfigService)
                as Arc<dyn crate::jobs::MetricAlertConfigService>,
            Arc::new(crate::jobs::NoOpAgentSyncService) as Arc<dyn crate::jobs::AgentSyncService>,
            Arc::new(ConfigService::new(
                Arc::new(
                    temps_config::ServerConfig::new(
                        "127.0.0.1:0".to_string(),
                        "postgresql://test:test@localhost:5432/test".to_string(),
                        None,
                        None,
                    )
                    .expect("config"),
                ),
                db.clone(),
            )),
            screenshot_service.clone(),
            capture_guard.clone(),
            Arc::new(temps_core::DockerHandle::available(Arc::new(
                bollard::Docker::connect_with_local_defaults().expect("docker"),
            ))),
            Arc::new(
                crate::services::ci_dispatch::CiDispatchService::new(
                    db.clone(),
                    encryption_service.clone(),
                    temp_dir.clone(),
                )
                .expect("CI dispatch service"),
            ),
            temps_registry_logins::NoRegistryLogins::source(),
        ));

        let failure_report_service = Arc::new(
            crate::services::FailureReportService::new(
                deployment_service.clone(),
                log_service.clone(),
                Arc::new(
                    temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
                ),
            )
            .expect("Failed to build test FailureReportService"),
        );

        let encryption_service = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let config_service = Arc::new(ConfigService::new(
            Arc::new(
                temps_config::ServerConfig::new(
                    "127.0.0.1:0".to_string(),
                    "postgresql://test:test@localhost:5432/test".to_string(),
                    None,
                    None,
                )
                .expect("config"),
            ),
            db.clone(),
        ));

        let external_deployment_manager =
            Arc::new(crate::services::ExternalDeploymentManager::new());
        Arc::new(AppState {
            deployment_service,
            log_service,
            cron_service,
            external_deployment_manager: external_deployment_manager.clone(),
            screenshot_operations: Arc::new(crate::services::ScreenshotOperationService::new(
                db.clone(),
                screenshot_service,
                config_service.clone(),
                external_deployment_manager,
                capture_guard,
            )),
            remote_deployment_service,
            db: db.clone(),
            workflow_planner,
            workflow_executor,
            queue_service,
            blob_service,
            data_dir: temp_dir,
            image_builder: Arc::new(MockImageBuilder) as Arc<dyn temps_deployer::ImageBuilder>,
            audit_service: Arc::new(MockAuditLogger) as Arc<dyn temps_core::AuditLogger>,
            node_service: Arc::new(crate::services::NodeService::new(db.clone())),
            node_scheduler: Arc::new(crate::services::NodeScheduler::new(Arc::new(
                crate::services::NodeService::new(db.clone()),
            ))),
            encryption_service,
            config_service,
            docker: Arc::new(temps_core::DockerHandle::available(Arc::new(
                bollard::Docker::connect_with_local_defaults()
                    .unwrap_or_else(|_| bollard::Docker::connect_with_defaults().unwrap()),
            ))),
            deployment_gate: None,
            project_access_checker: None,
            hostname_resolver: Arc::new(temps_core::StandardHostnameResolver)
                as Arc<dyn temps_core::PublicHostnameResolver>,
            metrics_store: None,
            failure_report_service,
            sensitive_action_authorizer: Arc::new(AllowAllSensitiveActions),
        })
    }

    #[tokio::test]
    async fn test_get_last_deployment_endpoint() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{deployments, environments, projects};

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_http_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        // Create test data
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("deployed".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        // Create auth middleware
        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                next.run(req).await
            },
        );

        // Use configure_routes() and add auth middleware
        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        // Test GET /projects/{id}/last-deployment
        let client = temps_core::http_client::client();
        let response = client
            .get(format!(
                "http://{}/projects/{}/last-deployment",
                addr, project.id
            ))
            .send()
            .await
            .expect("Failed to send request");

        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.expect("Failed to parse JSON");
        println!(
            "Response body: {}",
            serde_json::to_string_pretty(&body).unwrap()
        );
        assert_eq!(body["deployment"]["id"], deployment.id);
        assert_eq!(body["deployment"]["status"], "deployed");

        println!("✅ GET /projects/{{id}}/last-deployment test passed");
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[tokio::test]
    async fn test_get_last_deployment_endpoint_empty_state_and_missing_project() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::projects;

        if !database_test_prerequisites_available().await {
            println!("Docker/test database not available, skipping");
            return;
        }
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                println!("Test database not available, skipping: {error}");
                return;
            }
        };
        let db = test_db.connection_arc();
        let temp_dir = std::env::temp_dir().join(format!(
            "test_last_deployment_empty_http_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp_dir).expect("create temporary data directory");
        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        // A project that exists but has never been deployed.
        let project = projects::ActiveModel {
            name: Set("Empty Project".to_string()),
            slug: Set("empty-project".to_string()),
            repo_name: Set("empty-repo".to_string()),
            repo_owner: Set("example-owner".to_string()),
            directory: Set("/tmp/empty-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                req.extensions_mut().insert(create_test_auth_context());
                next.run(req).await
            },
        );
        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get address");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = temps_core::http_client::client();

        // Exists but empty -> 200 with an explicit null.
        let response = client
            .get(format!(
                "http://{}/projects/{}/last-deployment",
                addr, project.id
            ))
            .send()
            .await
            .expect("Failed to send request");
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.expect("Failed to parse JSON");
        assert_eq!(body, serde_json::json!({ "deployment": null }));

        // Unknown project -> 404 that names the project.
        let missing_id = project.id + 10_000;
        let response = client
            .get(format!(
                "http://{}/projects/{}/last-deployment",
                addr, missing_id
            ))
            .send()
            .await
            .expect("Failed to send request");
        assert_eq!(response.status(), 404);
        let body: serde_json::Value = response.json().await.expect("Failed to parse JSON");
        assert_eq!(
            body["detail"],
            format!("project {missing_id} not found").as_str()
        );

        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[tokio::test]
    async fn test_latest_deployment_media_endpoint_requires_auth_and_batches_projects() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{deployments, environments, projects};

        if !database_test_prerequisites_available().await {
            println!("Docker/test database not available, skipping");
            return;
        }
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                println!("Test database not available, skipping: {error}");
                return;
            }
        };
        let db = test_db.connection_arc();
        let temp_dir = std::env::temp_dir().join(format!(
            "test_latest_deployment_media_http_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp_dir).expect("create temporary data directory");
        let mut app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;
        Arc::get_mut(&mut app_state)
            .expect("test app state is not shared yet")
            .project_access_checker = Some(Arc::new(MediaWithoutDeploymentsRead));

        let project = projects::ActiveModel {
            name: Set("Media Project".to_string()),
            slug: Set("media-project".to_string()),
            repo_name: Set("media-repo".to_string()),
            repo_owner: Set("example-owner".to_string()),
            directory: Set("/tmp/media-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("insert project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set(format!("media-project-{}", project.id)),
            host: Set(format!("media-project-{}.localhost", project.id)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("insert environment");
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("media-deployment".to_string()),
            state: Set("completed".to_string()),
            screenshot_location: Set(Some("screenshots/media.webp".to_string())),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("insert deployment");
        let mut environment: environments::ActiveModel = environment.into();
        environment.current_deployment_id = Set(Some(deployment.id));
        let environment = environment
            .update(&*db)
            .await
            .expect("set current deployment");

        async fn serve(app: Router) -> std::net::SocketAddr {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind test server");
            let address = listener.local_addr().expect("read test server address");
            tokio::spawn(async move {
                axum::serve(listener, app)
                    .await
                    .expect("serve test application");
            });
            address
        }

        let unauthorized_address = serve(configure_routes().with_state(app_state.clone())).await;
        let unauthorized = reqwest::get(format!(
            "http://{unauthorized_address}/deployments/latest-media?project_ids={}",
            project.id
        ))
        .await
        .expect("request unauthenticated endpoint");
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let auth_middleware = middleware::from_fn(
            |mut request: Request, next: axum::middleware::Next| async move {
                request.extensions_mut().insert(create_test_auth_context());
                next.run(request).await
            },
        );
        let authorized_address = serve(
            configure_routes()
                .layer(auth_middleware)
                .with_state(app_state.clone()),
        )
        .await;
        let authorized = reqwest::get(format!(
            "http://{authorized_address}/deployments/latest-media?project_ids={},{}",
            project.id,
            i32::MAX
        ))
        .await
        .expect("request authenticated endpoint");
        assert_eq!(authorized.status(), StatusCode::OK);
        let body: LatestDeploymentMediaResponse =
            authorized.json().await.expect("decode endpoint response");
        assert_eq!(body.projects.len(), 1);
        let media = body
            .projects
            .get(&project.id.to_string())
            .expect("project media present");
        assert_eq!(
            media.screenshot_location.as_deref(),
            Some("screenshots/media.webp")
        );
        assert!(media
            .url
            .as_deref()
            .is_some_and(|url| url.contains("media-deployment")));

        let restricted_auth = middleware::from_fn(
            |mut request: Request, next: axum::middleware::Next| async move {
                request
                    .extensions_mut()
                    .insert(create_test_auth_context_for_role(temps_auth::Role::Reader));
                next.run(request).await
            },
        );
        let restricted_address = serve(
            configure_routes()
                .layer(restricted_auth)
                .with_state(app_state.clone()),
        )
        .await;
        let restricted = reqwest::get(format!(
            "http://{restricted_address}/deployments/latest-media?project_ids={}",
            project.id
        ))
        .await
        .expect("request media without project deployments:read");
        assert_eq!(restricted.status(), StatusCode::FORBIDDEN);
        let restricted_body: serde_json::Value = restricted
            .json()
            .await
            .expect("decode project permission denial");
        assert!(restricted_body.get("projects").is_none());

        let mut environment: environments::ActiveModel = environment.into();
        environment.current_deployment_id = Set(None);
        environment
            .update(&*db)
            .await
            .expect("clear current deployment");
        let historical = reqwest::get(format!(
            "http://{authorized_address}/deployments/latest-media?project_ids={}",
            project.id
        ))
        .await
        .expect("request historical screenshot fallback");
        assert_eq!(historical.status(), StatusCode::OK);
        let historical_body: LatestDeploymentMediaResponse = historical
            .json()
            .await
            .expect("decode historical fallback response");
        let historical_media = historical_body
            .projects
            .get(&project.id.to_string())
            .expect("historical project media present");
        assert_eq!(historical_media.url, None);
        assert_eq!(
            historical_media.screenshot_location.as_deref(),
            Some("screenshots/media.webp")
        );

        std::fs::remove_dir_all(temp_dir).ok();
    }

    #[tokio::test]
    async fn test_activity_graph_endpoint_enforces_project_access() {
        use axum::extract::Request;
        use axum::middleware;

        if !database_test_prerequisites_available().await {
            println!("Docker/test database not available, skipping");
            return;
        }
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                println!("Test database not available, skipping: {error}");
                return;
            }
        };
        let db = test_db.connection_arc();
        let temp_dir =
            std::env::temp_dir().join(format!("test_activity_graph_http_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("create temporary data directory");
        let mut app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;
        Arc::get_mut(&mut app_state)
            .expect("test app state is not shared yet")
            .project_access_checker = Some(Arc::new(DenyAllProjectAccess));

        async fn serve(app: Router) -> std::net::SocketAddr {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind test server");
            let address = listener.local_addr().expect("read test server address");
            tokio::spawn(async move {
                axum::serve(listener, app)
                    .await
                    .expect("serve test application");
            });
            address
        }

        // A non-admin user with no team access to project 1: previously this
        // endpoint had no permission_guard!/project_access_guard! at all and
        // would have happily handed back that project's activity graph.
        let user_auth = middleware::from_fn(
            |mut request: Request, next: axum::middleware::Next| async move {
                request
                    .extensions_mut()
                    .insert(create_test_auth_context_for_role(temps_auth::Role::User));
                next.run(request).await
            },
        );
        let user_address = serve(
            configure_routes()
                .layer(user_auth)
                .with_state(app_state.clone()),
        )
        .await;

        let denied = reqwest::get(format!(
            "http://{user_address}/deployments/activity-graph?project_id=1"
        ))
        .await
        .expect("request activity graph for an inaccessible project");
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        // Same non-admin user, no project_id at all: this aggregates every
        // project's activity across the whole instance, so it must be denied
        // too rather than silently scoped to "your own projects" — RequireAuth
        // proves nothing about which projects the caller may see.
        let denied_instance_wide =
            reqwest::get(format!("http://{user_address}/deployments/activity-graph"))
                .await
                .expect("request instance-wide activity graph as a non-admin");
        assert_eq!(denied_instance_wide.status(), StatusCode::FORBIDDEN);

        // An administrator may still see the instance-wide graph.
        let admin_auth = middleware::from_fn(
            |mut request: Request, next: axum::middleware::Next| async move {
                request.extensions_mut().insert(create_test_auth_context());
                next.run(request).await
            },
        );
        let admin_address = serve(
            configure_routes()
                .layer(admin_auth)
                .with_state(app_state.clone()),
        )
        .await;
        let allowed = reqwest::get(format!("http://{admin_address}/deployments/activity-graph"))
            .await
            .expect("request instance-wide activity graph as an admin");
        assert_eq!(allowed.status(), StatusCode::OK);

        std::fs::remove_dir_all(temp_dir).ok();
    }

    #[tokio::test]
    async fn test_get_project_deployments_endpoint() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{deployments, environments, projects};

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_http_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        // Create test data
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        // Create multiple deployments
        let _deployment1 = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-1-{}", uuid::Uuid::new_v4())),
            state: Set("deployed".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment 1");

        let _deployment2 = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-2-{}", uuid::Uuid::new_v4())),
            state: Set("in_progress".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment 2");

        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                next.run(req).await
            },
        );

        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        // Test GET /projects/{id}/deployments
        let client = temps_core::http_client::client();
        let response = client
            .get(format!(
                "http://{}/projects/{}/deployments",
                addr, project.id
            ))
            .send()
            .await
            .expect("Failed to send request");

        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.expect("Failed to parse JSON");
        assert!(body["deployments"].is_array());
        assert_eq!(body["deployments"].as_array().unwrap().len(), 2);
        assert_eq!(body["total"], 2);

        println!("✅ GET /projects/{{id}}/deployments test passed");
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[tokio::test]
    async fn test_get_deployment_endpoint() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{deployments, environments, projects};

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_http_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("deployed".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                next.run(req).await
            },
        );

        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        // Test GET /projects/{project_id}/deployments/{deployment_id}
        let client = temps_core::http_client::client();
        let response = client
            .get(format!(
                "http://{}/projects/{}/deployments/{}",
                addr, project.id, deployment.id
            ))
            .send()
            .await
            .expect("Failed to send request");

        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.expect("Failed to parse JSON");
        assert_eq!(body["id"], deployment.id);
        assert_eq!(body["status"], "deployed");

        println!("✅ GET /projects/{{project_id}}/deployments/{{deployment_id}} test passed");
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[tokio::test]
    async fn test_get_deployment_jobs_endpoint() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{deployment_jobs, deployments, environments, projects};

        if !database_test_prerequisites_available().await {
            eprintln!("Docker unavailable; skipping deployment ownership test");
            return;
        }
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create deployment ownership test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_http_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("deployed".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        // Create deployment jobs. The first row deliberately uses the legacy
        // plaintext format to prove an authorized same-project read cannot
        // receive secrets from historical/queued workflow configuration.
        const SAME_PROJECT_SECRET: &str = "same-project-legacy-build-secret";
        let _job1 = deployment_jobs::ActiveModel {
            deployment_id: Set(deployment.id),
            job_id: Set("build-job".to_string()),
            job_type: Set("build".to_string()),
            name: Set("Build Job".to_string()),
            log_id: Set("build-log".to_string()),
            status: Set(temps_entities::types::JobStatus::Success),
            job_config: Set(Some(serde_json::json!({
                "build_args": {"DATABASE_PASSWORD": SAME_PROJECT_SECRET},
                "build_args_encrypted": "legacy-ciphertext-must-not-leave-api"
            }))),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create job 1");

        let _job2 = deployment_jobs::ActiveModel {
            deployment_id: Set(deployment.id),
            job_id: Set("deploy-job".to_string()),
            job_type: Set("deploy".to_string()),
            name: Set("Deploy Job".to_string()),
            log_id: Set("deploy-log".to_string()),
            status: Set(temps_entities::types::JobStatus::Running),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create job 2");
        std::fs::write(
            temp_dir.join("build-log.log"),
            "authorized same-project build log",
        )
        .expect("Failed to seed same-project build log");

        // Seed another tenant's deployment with deliberately sensitive legacy
        // job_config. Supplying the authorized project's ID with this foreign
        // deployment ID must return 404 without exposing any job metadata.
        let foreign_project = projects::ActiveModel {
            name: Set("Foreign Project".to_string()),
            slug: Set(format!("foreign-project-{}", uuid::Uuid::new_v4())),
            repo_name: Set("foreign-repo".to_string()),
            repo_owner: Set("foreign-owner".to_string()),
            directory: Set("/tmp/foreign-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create foreign project");

        let foreign_subdomain = format!("foreign-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let foreign_environment = environments::ActiveModel {
            project_id: Set(foreign_project.id),
            name: Set("Foreign Environment".to_string()),
            slug: Set("foreign-env".to_string()),
            subdomain: Set(foreign_subdomain.clone()),
            host: Set(format!("{}.localhost", foreign_subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create foreign environment");

        let foreign_deployment = deployments::ActiveModel {
            project_id: Set(foreign_project.id),
            environment_id: Set(foreign_environment.id),
            slug: Set(format!("foreign-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("deployed".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create foreign deployment");

        const FOREIGN_SECRET: &str = "cross-project-build-secret";
        let _foreign_job = deployment_jobs::ActiveModel {
            deployment_id: Set(foreign_deployment.id),
            job_id: Set("foreign-build-job".to_string()),
            job_type: Set("build".to_string()),
            name: Set("Foreign Build Job".to_string()),
            log_id: Set("foreign-build-log".to_string()),
            status: Set(temps_entities::types::JobStatus::Success),
            job_config: Set(Some(serde_json::json!({
                "build_args": {"DATABASE_PASSWORD": FOREIGN_SECRET}
            }))),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create foreign job");

        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                next.run(req).await
            },
        );

        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        // Test GET /projects/{project_id}/deployments/{deployment_id}/jobs
        let client = temps_core::http_client::client();
        let response = client
            .get(format!(
                "http://{}/projects/{}/deployments/{}/jobs",
                addr, project.id, deployment.id
            ))
            .send()
            .await
            .expect("Failed to send request");

        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.expect("Failed to parse JSON");
        assert!(body["jobs"].is_array());
        assert_eq!(body["jobs"].as_array().unwrap().len(), 2);
        let body_json = body.to_string();
        assert!(!body_json.contains(SAME_PROJECT_SECRET));
        assert!(!body_json.contains("legacy-ciphertext-must-not-leave-api"));
        assert!(
            body["jobs"]
                .as_array()
                .expect("jobs must be an array")
                .iter()
                .all(|job| job["job_config"].is_null()),
            "external job responses must redact executor-internal configuration",
        );

        let foreign_jobs_response = client
            .get(format!(
                "http://{}/projects/{}/deployments/{}/jobs",
                addr, project.id, foreign_deployment.id
            ))
            .send()
            .await
            .expect("Failed to request foreign deployment jobs");
        assert_eq!(foreign_jobs_response.status(), StatusCode::NOT_FOUND);
        let foreign_jobs_body = foreign_jobs_response
            .text()
            .await
            .expect("Failed to read foreign jobs error");
        assert!(!foreign_jobs_body.contains(FOREIGN_SECRET));
        assert!(!foreign_jobs_body.contains("foreign-build-job"));

        let foreign_logs_response = client
            .get(format!(
                "http://{}/projects/{}/deployments/{}/jobs/{}/logs",
                addr, project.id, foreign_deployment.id, "foreign-build-job"
            ))
            .send()
            .await
            .expect("Failed to request foreign deployment job logs");
        assert_eq!(foreign_logs_response.status(), StatusCode::NOT_FOUND);
        let foreign_logs_body = foreign_logs_response
            .text()
            .await
            .expect("Failed to read foreign logs error");
        assert!(!foreign_logs_body.contains(FOREIGN_SECRET));
        assert!(!foreign_logs_body.contains("foreign-build-job"));

        let own_logs_response = client
            .get(format!(
                "http://{}/projects/{}/deployments/{}/jobs/{}/logs",
                addr, project.id, deployment.id, "build-job"
            ))
            .send()
            .await
            .expect("Failed to request same-project deployment job logs");
        assert_eq!(own_logs_response.status(), StatusCode::OK);
        assert_eq!(
            own_logs_response
                .text()
                .await
                .expect("Failed to read same-project logs"),
            "authorized same-project build log"
        );

        let own_ws_url = format!(
            "ws://{}/projects/{}/deployments/{}/jobs/{}/logs/tail",
            addr, project.id, deployment.id, "build-job"
        );
        let (mut own_socket, own_upgrade) = connect_async(own_ws_url)
            .await
            .expect("same-project log tail must upgrade");
        assert_eq!(own_upgrade.status(), StatusCode::SWITCHING_PROTOCOLS);
        own_socket
            .close(None)
            .await
            .expect("same-project log tail socket must close cleanly");

        let foreign_ws_url = format!(
            "ws://{}/projects/{}/deployments/{}/jobs/{}/logs/tail",
            addr, project.id, foreign_deployment.id, "foreign-build-job"
        );
        let foreign_upgrade = connect_async(foreign_ws_url).await;
        match foreign_upgrade {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
            other => panic!("foreign log tail must be rejected before upgrade: {other:?}"),
        }

        println!("✅ GET /projects/{{project_id}}/deployments/{{deployment_id}}/jobs test passed");
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[tokio::test]
    async fn test_pause_and_resume_deployment_endpoints() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{deployments, environments, projects};

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_http_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("deployed".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                req.extensions_mut().insert(create_test_request_metadata());
                next.run(req).await
            },
        );

        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = temps_core::http_client::client();

        // Test POST /projects/{project_id}/deployments/{deployment_id}/pause
        let response = client
            .post(format!(
                "http://{}/projects/{}/deployments/{}/pause",
                addr, project.id, deployment.id
            ))
            .send()
            .await
            .expect("Failed to send pause request");

        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.expect("Failed to parse JSON");
        assert_eq!(body["state"], "paused");
        assert_eq!(body["message"], "Deployment paused successfully");

        println!(
            "✅ POST /projects/{{project_id}}/deployments/{{deployment_id}}/pause test passed"
        );

        // Test POST /projects/{project_id}/deployments/{deployment_id}/resume
        let response = client
            .post(format!(
                "http://{}/projects/{}/deployments/{}/resume",
                addr, project.id, deployment.id
            ))
            .send()
            .await
            .expect("Failed to send resume request");

        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.expect("Failed to parse JSON");
        assert_eq!(body["state"], "deployed");
        assert_eq!(body["message"], "Deployment resumed successfully");

        println!(
            "✅ POST /projects/{{project_id}}/deployments/{{deployment_id}}/resume test passed"
        );
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[tokio::test]
    async fn test_cancel_deployment_endpoint() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{deployments, environments, projects};

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_http_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("in_progress".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                req.extensions_mut().insert(create_test_request_metadata());
                next.run(req).await
            },
        );

        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        // Test POST /projects/{project_id}/deployments/{deployment_id}/cancel
        let client = temps_core::http_client::client();
        let response = client
            .post(format!(
                "http://{}/projects/{}/deployments/{}/cancel",
                addr, project.id, deployment.id
            ))
            .send()
            .await
            .expect("Failed to send request");

        // The deployment is in "in_progress" state, so it can't be cancelled yet
        // The API correctly returns 400 Bad Request
        assert_eq!(response.status(), 400);

        println!(
            "✅ POST /projects/{{project_id}}/deployments/{{deployment_id}}/cancel test passed"
        );
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    /// Regression test for the developer role being unable to cancel or
    /// pause its own deployments (issue #876): both handlers previously
    /// required `DeploymentsDelete`, an admin-only permission, even though
    /// the equivalent lifecycle actions (rollback/promote/resume) only ever
    /// required `DeploymentsCreate`, which `Role::User` already has. Uses
    /// `Role::User` (the non-admin, developer-facing instance role) end to
    /// end through the real HTTP routes so a regression shows up as a 403
    /// rather than passing silently through a mocked auth context.
    #[tokio::test]
    async fn test_developer_role_can_cancel_and_pause_deployment() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{deployments, environments, projects};

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_http_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        let cancellable_deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("pending".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        let pausable_deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("deployed".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        // Non-admin developer role — no project_access_checker is configured
        // for this test app state, so this exercises exactly the instance-wide
        // permission ceiling that was blocking developers in issue #876.
        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context_for_role(temps_auth::Role::User);
                req.extensions_mut().insert(auth_context);
                req.extensions_mut().insert(create_test_request_metadata());
                next.run(req).await
            },
        );

        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = temps_core::http_client::client();

        let cancel_response = client
            .post(format!(
                "http://{}/projects/{}/deployments/{}/cancel",
                addr, project.id, cancellable_deployment.id
            ))
            .send()
            .await
            .expect("Failed to send cancel request");
        assert_eq!(
            cancel_response.status(),
            200,
            "developer role must be able to cancel its own deployment"
        );

        let pause_response = client
            .post(format!(
                "http://{}/projects/{}/deployments/{}/pause",
                addr, project.id, pausable_deployment.id
            ))
            .send()
            .await
            .expect("Failed to send pause request");
        assert_eq!(
            pause_response.status(),
            200,
            "developer role must be able to pause its own deployment"
        );

        println!(
            "✅ developer role (Role::User) can cancel and pause its own deployments (issue #876)"
        );
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[tokio::test]
    async fn test_teardown_deployment_endpoint() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{deployments, environments, projects};

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_http_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(format!("test-deployment-{}", uuid::Uuid::new_v4())),
            state: Set("deployed".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test deployment");

        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                req.extensions_mut().insert(create_test_request_metadata());
                next.run(req).await
            },
        );

        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        // Test DELETE /projects/{project_id}/deployments/{deployment_id}/teardown
        let client = temps_core::http_client::client();
        let response = client
            .delete(format!(
                "http://{}/projects/{}/deployments/{}/teardown",
                addr, project.id, deployment.id
            ))
            .send()
            .await
            .expect("Failed to send request");

        assert_eq!(response.status(), 204);

        println!(
            "✅ DELETE /projects/{{project_id}}/deployments/{{deployment_id}}/teardown test passed"
        );
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[tokio::test]
    async fn test_teardown_environment_endpoint() {
        use axum::extract::Request;
        use axum::middleware;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{environments, projects};

        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db = test_db.connection_arc();

        let temp_dir = std::env::temp_dir().join(format!("test_http_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

        let app_state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/tmp/test-project".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test project");

        let subdomain = format!("test-env-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Test Environment".to_string()),
            slug: Set("test-env".to_string()),
            subdomain: Set(subdomain.clone()),
            host: Set(format!("{}.localhost", subdomain)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("Failed to create test environment");

        // teardown_environment calls require_sensitive_action, so the auth
        // context must have a non-None session_id to produce a principal.
        // Use new_persisted_session here; the AllowAllSensitiveActions
        // authorizer in the test AppState will permit the action.
        let auth_middleware = middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context_persisted_session();
                req.extensions_mut().insert(auth_context);
                req.extensions_mut().insert(create_test_request_metadata());
                next.run(req).await
            },
        );

        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get address");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        // Test DELETE /projects/{project_id}/environments/{env_id}/teardown
        let client = temps_core::http_client::client();
        let response = client
            .delete(format!(
                "http://{}/projects/{}/environments/{}/teardown",
                addr, project.id, environment.id
            ))
            .send()
            .await
            .expect("Failed to send request");

        assert_eq!(response.status(), 204);

        println!("✅ DELETE /projects/{{project_id}}/environments/{{env_id}}/teardown test passed");
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    /// #1802: the client giving up (its request future dropped) must not stop
    /// the rollback it started.
    #[tokio::test]
    async fn detached_lifecycle_work_finishes_after_the_request_is_dropped() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let request = tokio::spawn(super::run_detached("rollback", 1, 2, async move {
            let _ = started_tx.send(());
            // Stands in for the health-check wait.
            let _ = release_rx.await;
            let _ = done_tx.send(());
            Ok::<_, Problem>(())
        }));

        started_rx.await.expect("the work starts");
        // The client disconnects: axum drops the handler future.
        request.abort();
        let _ = request.await;

        release_tx.send(()).expect("the work is still running");
        tokio::time::timeout(std::time::Duration::from_secs(5), done_rx)
            .await
            .expect("the detached work finishes")
            .expect("the detached work reports completion");
    }

    #[tokio::test]
    async fn detached_lifecycle_work_returns_its_own_error() {
        let result = super::run_detached("rollback", 1, 2, async {
            Err::<(), _>(
                temps_core::error_builder::bad_request()
                    .detail("Cannot rollback to deployment in 'failed' state")
                    .build(),
            )
        })
        .await;
        let problem = result.expect_err("the work's error is returned");
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn detached_lifecycle_work_that_panics_is_a_500_naming_the_deployment() {
        let result = super::run_detached("rollback", 7, 42, async {
            if true {
                panic!("boom");
            }
            Ok::<(), Problem>(())
        })
        .await;
        let problem = result.expect_err("a panicked task is an error");
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let body = serde_json::to_string(&problem.body).expect("problem serializes");
        assert!(body.contains("deployment 42 in project 7"), "{body}");
        assert!(
            !body.contains("boom") && !body.contains("panicked"),
            "the panic payload must stay out of the response: {body}"
        );
    }
}

#[cfg(test)]
mod log_setup_tests {
    use super::*;

    #[tokio::test]
    async fn cold_log_setup_pings_before_upstream_is_ready_and_cancels_on_close() {
        use axum::{routing::get, Router};
        use futures::{SinkExt, StreamExt};
        use std::sync::atomic::{AtomicBool, Ordering};
        let cancelled = Arc::new(AtomicBool::new(false));
        struct Cancelled(Arc<AtomicBool>);
        impl Drop for Cancelled {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let flag = cancelled.clone();
        let app = Router::new().route(
            "/",
            get(move |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(move |mut socket| async move {
                    let guard = Cancelled(flag);
                    let setup = async move {
                        let _guard = guard;
                        std::future::pending::<()>().await;
                    };
                    prepare_log_stream(&mut socket, setup).await;
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
            .await
            .unwrap();
        let first = tokio::time::timeout(std::time::Duration::from_secs(1), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(first.is_ping(), "cold setup must send a frame immediately");
        client
            .send(tokio_tungstenite::tungstenite::Message::Close(None))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !cancelled.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        server.abort();
    }
}
