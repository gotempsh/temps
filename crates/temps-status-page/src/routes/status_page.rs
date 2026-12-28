// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{collections::BTreeSet, sync::Arc};

use chrono::{Duration, Utc};

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, patch, post},
    Json, Router,
};
use serde::Deserialize;
use temps_authz::{
    permission_guard, project_access_guard, project_permission_guard, project_scope_guard,
    RequireAuth,
};
use temps_core::error_builder::{bad_request, forbidden, internal_server_error, not_found};
use temps_core::problemdetails::{PermissionDenialKind, Problem};
use temps_core::{AuditLogger, DateTime, RequestMetadata};
use utoipa::OpenApi;

use super::audit::{StatusPageMutationAction, StatusPageMutationAudit};
use super::public::{
    __path_get_public_status_page, __path_get_public_status_page_feed,
    __path_get_public_status_page_json, __path_unlock_public_status_page,
};
use super::status_pages::{
    __path_add_status_page_domain, __path_create_status_page, __path_delete_status_page,
    __path_get_status_page, __path_list_status_page_domains, __path_list_status_pages,
    __path_preview_status_page, __path_publish_status_page, __path_remove_status_page_domain,
    __path_renew_status_page_domain, __path_rotate_status_page_url, __path_unpublish_status_page,
    __path_update_status_page, __path_verify_status_page_domain, add_status_page_domain,
    create_status_page, delete_status_page, get_status_page, list_status_page_domains,
    list_status_pages, preview_status_page, publish_status_page, remove_status_page_domain,
    renew_status_page_domain, rotate_status_page_url, unpublish_status_page, update_status_page,
    verify_status_page_domain,
};
use crate::services::public_pages::{
    AddStatusPageDomainRequest, CreateStatusPageRequest, DnsRecordInstruction,
    PublicComponentStatus, PublicDayStatus, PublicIncident, PublicIncidentSeverity,
    PublicIncidentStatus, PublicIncidentUpdate, PublicMaintenance, PublicMaintenanceStatus,
    PublicStatusComponent, PublicStatusPageResponse, PublicUptimeDay, StatusPageAppearance,
    StatusPageAppearanceInput, StatusPageDomainResponse, StatusPageDomainService,
    StatusPageDomainStatus, StatusPageListResponse, StatusPageMonitorInput,
    StatusPageMonitorResponse, StatusPagePreviewResponse, StatusPageProject, StatusPageResponse,
    StatusPageTheme, UpdateStatusPageRequest, VerificationMethod,
};
use crate::services::{
    CreateIncidentRequest, CreateMonitorRequest, CurrentStatusResponse, IncidentBucketedResponse,
    IncidentListResponse, IncidentResponse, IncidentUpdateResponse, MonitorResponse,
    ProjectMonitorHealth, PublicStatusPageService, StatusBucketedResponse, StatusPageError,
    StatusPageOverview, StatusPageService, UpdateIncidentRequest, UpdateIncidentStatusRequest,
    UpdateIncidentUpdateVisibilityRequest, UpdateMonitorRequest, UptimeHistoryResponse,
};

/// Application state trait for status page routes
pub trait StatusPageAppState: Send + Sync + 'static {
    fn status_page_service(&self) -> &StatusPageService;
    /// Publishable status pages (#1412).
    fn public_status_page_service(&self) -> &PublicStatusPageService;
    /// Custom hostnames of status pages (#1412).
    fn status_page_domain_service(&self) -> &StatusPageDomainService;
    fn telemetry(&self) -> &std::sync::Arc<dyn temps_core::TelemetryReporter>;
    fn audit_service(&self) -> &Arc<dyn AuditLogger>;
    /// Optional checker for team-based project access (human sessions only).
    fn project_access_checker(&self) -> Option<Arc<dyn temps_core::ProjectAccessChecker>>;
}

/// OpenAPI documentation for status page endpoints
#[derive(OpenApi)]
#[openapi(
    paths(
        get_status_overview,
        create_monitor,
        list_monitors,
        get_monitor,
        update_monitor,
        delete_monitor,
        get_current_monitor_status,
        get_uptime_history,
        get_bucketed_status,
        create_incident,
        list_incidents,
        get_incident,
        update_incident_status,
        update_incident,
        get_incident_updates,
        set_incident_update_visibility,
        get_bucketed_incidents,
        get_projects_monitor_health,
        list_status_pages,
        create_status_page,
        get_status_page,
        preview_status_page,
        update_status_page,
        publish_status_page,
        unpublish_status_page,
        rotate_status_page_url,
        delete_status_page,
        list_status_page_domains,
        add_status_page_domain,
        verify_status_page_domain,
        renew_status_page_domain,
        remove_status_page_domain,
        get_public_status_page,
        get_public_status_page_json,
        get_public_status_page_feed,
        unlock_public_status_page,
    ),
    components(
        schemas(
            StatusPageOverview,
            MonitorResponse,
            CreateMonitorRequest,
            UpdateMonitorRequest,
            CurrentStatusResponse,
            temps_core::uptime_monitor_ip_access::UptimeMonitorIpBlock,
            temps_core::uptime_monitor_ip_access::IpAccessPolicyScope,
            temps_core::uptime_monitor_ip_access::UptimeMonitorBlockReason,
            temps_core::uptime_monitor_ip_access::IpAccessMode,
            UptimeHistoryResponse,
            StatusBucketedResponse,
            IncidentResponse,
            IncidentListResponse,
            CreateIncidentRequest,
            UpdateIncidentStatusRequest,
            UpdateIncidentRequest,
            IncidentUpdateResponse,
            IncidentUpdateList,
            UpdateIncidentUpdateVisibilityRequest,
            IncidentBucketedResponse,
            ProjectMonitorHealth,
            temps_core::environment_address::ReachSummary,
            temps_core::environment_address::ReachSummaryState,
            temps_core::environment_address::ReachExtent,
            ProjectsMonitorHealthResponse,
            CreateStatusPageRequest,
            UpdateStatusPageRequest,
            StatusPageMonitorInput,
            StatusPageMonitorResponse,
            StatusPageProject,
            StatusPageResponse,
            StatusPageListResponse,
            StatusPageAppearance,
            StatusPageAppearanceInput,
            StatusPageTheme,
            StatusPagePreviewResponse,
            PublicStatusPageResponse,
            PublicStatusComponent,
            PublicComponentStatus,
            PublicUptimeDay,
            PublicDayStatus,
            PublicIncident,
            PublicIncidentSeverity,
            PublicIncidentStatus,
            PublicIncidentUpdate,
            PublicMaintenance,
            PublicMaintenanceStatus,
            AddStatusPageDomainRequest,
            StatusPageDomainResponse,
            StatusPageDomainStatus,
            DnsRecordInstruction,
            VerificationMethod,
        )
    ),
    tags(
        (name = "Status Page", description = "Status page and monitoring endpoints")
    )
)]
pub struct StatusPageApiDoc;

#[derive(Deserialize)]
pub struct PaginationQuery {
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}

#[derive(Deserialize)]
pub struct IncidentListQuery {
    pub page: Option<u64>,
    pub page_size: Option<u64>,
    pub environment_id: Option<i32>,
    pub status: Option<String>,
}

#[derive(Deserialize)]
pub struct MonitorListQuery {
    pub environment_id: Option<i32>,
}

#[derive(Deserialize)]
pub struct UptimeQuery {
    pub days: Option<i32>,
    pub start_time: Option<DateTime>, // ISO 8601 datetime -- overrides `days` when set
    pub end_time: Option<DateTime>,   // ISO 8601 datetime -- overrides `days` when set
}

#[derive(Deserialize)]
pub struct CurrentStatusQuery {
    pub start_time: Option<DateTime>, // Custom start time (ISO 8601) -- defaults to last 24h when unset
    pub end_time: Option<DateTime>, // Custom end time (ISO 8601) -- defaults to last 24h when unset
}

#[derive(Deserialize)]
pub struct BucketedQuery {
    pub interval: Option<String>,     // "5min", "hourly", or "daily"
    pub start_time: Option<DateTime>, // ISO 8601 datetime -- defaults to 24 hours ago when unset
    pub end_time: Option<DateTime>,   // ISO 8601 datetime -- defaults to now when unset
}

/// Get status page overview
#[utoipa::path(
    get,
    path = "/projects/{project_id}/status",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved status overview", body = StatusPageOverview),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn get_status_overview<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Path(project_id): Path<i32>,
    Query(query): Query<MonitorListQuery>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker());
    app_state
        .status_page_service()
        .get_status_overview(project_id, query.environment_id)
        .await
        .map(Json)
        .map_err(map_error)
}

/// Create a new monitor
#[utoipa::path(
    post,
    path = "/projects/{project_id}/monitors",
    request_body = CreateMonitorRequest,
    params(
        ("project_id" = i32, Path, description = "Project ID"),
    ),
    responses(
        (status = 201, description = "Monitor created successfully", body = MonitorResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn create_monitor<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(project_id): Path<i32>,
    Json(request): Json<CreateMonitorRequest>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    project_permission_guard!(
        auth,
        StatusPageCreate,
        project_id,
        app_state.project_access_checker()
    );
    let monitor = app_state
        .status_page_service()
        .monitor_service()
        .create_monitor(project_id, request)
        .await
        .map_err(map_error)?;

    app_state.telemetry().report(
        temps_core::TelemetryEvent::new(temps_core::TelemetryEventKind::StatusPagePublished)
            .with("monitor_type", monitor.monitor_type.clone()),
    );

    record_status_page_audit(
        app_state.as_ref(),
        StatusPageMutationAudit {
            actor_user_id: auth.user_id_opt(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
            action: StatusPageMutationAction::MonitorCreated,
            project_id,
            resource_type: "monitor",
            resource_id: monitor.id,
            environment_id: monitor.environment_id,
            monitor_id: Some(monitor.id),
            status: None,
            is_public: None,
            accepted_statuses: (!monitor.accepted_statuses.is_empty())
                .then(|| monitor.accepted_statuses.clone()),
            failure_threshold: Some(monitor.failure_threshold),
        },
    )
    .await;

    Ok((StatusCode::CREATED, Json(monitor)))
}

/// List monitors for a project
#[utoipa::path(
    get,
    path = "/projects/{project_id}/monitors",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved monitors", body = Vec<MonitorResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn list_monitors<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Path(project_id): Path<i32>,
    Query(query): Query<MonitorListQuery>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker());
    app_state
        .status_page_service()
        .monitor_service()
        .list_monitors(project_id, query.environment_id)
        .await
        .map(Json)
        .map_err(map_error)
}

/// Get a monitor by ID
#[utoipa::path(
    get,
    path = "/monitors/{monitor_id}",
    params(
        ("monitor_id" = i32, Path, description = "Monitor ID"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved monitor", body = MonitorResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Monitor not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn get_monitor<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Path(monitor_id): Path<i32>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);
    let project_id = app_state
        .status_page_service()
        .monitor_service()
        .get_monitor_project_id(monitor_id)
        .await
        .map_err(map_error)?;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker());
    app_state
        .status_page_service()
        .monitor_service()
        .get_monitor(monitor_id)
        .await
        .map(Json)
        .map_err(map_error)
}

/// Update a monitor's name, check interval, check path or accepted statuses
///
/// Fields left out keep their stored value; at least one is required. The
/// monitor keeps its ID and uptime history. `check_interval_seconds` is
/// clamped like on create (minimum 30). Changing `check_path` discards probe
/// results still in flight for the old path. `accepted_statuses` takes codes,
/// classes and ranges (`401`, `2xx`, `200-299`); an empty list goes back to
/// the default, any response below 500. A monitor of a target outside Temps
/// refuses it: use `check.expected_status`.
#[utoipa::path(
    patch,
    path = "/monitors/{monitor_id}",
    request_body = UpdateMonitorRequest,
    params(
        ("monitor_id" = i32, Path, description = "Monitor ID"),
    ),
    responses(
        (status = 200, description = "Monitor updated successfully", body = MonitorResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Monitor not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn update_monitor<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(monitor_id): Path<i32>,
    Json(request): Json<UpdateMonitorRequest>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageWrite);
    let project_id = app_state
        .status_page_service()
        .monitor_service()
        .get_monitor_project_id(monitor_id)
        .await
        .map_err(map_error)?;
    project_permission_guard!(
        auth,
        StatusPageWrite,
        project_id,
        app_state.project_access_checker()
    );

    let sets_accepted = request.accepted_statuses.is_some();
    // What this request committed, validated by `update_monitor`; the monitor
    // read back afterwards may already carry a later editor's value.
    let requested_threshold = request.failure_threshold;
    let monitor = app_state
        .status_page_service()
        .monitor_service()
        .update_monitor(monitor_id, request)
        .await
        .map_err(map_error)?;

    record_status_page_audit(
        app_state.as_ref(),
        StatusPageMutationAudit {
            actor_user_id: auth.user_id_opt(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
            action: StatusPageMutationAction::MonitorUpdated,
            project_id,
            resource_type: "monitor",
            resource_id: monitor_id,
            environment_id: monitor.environment_id,
            monitor_id: Some(monitor_id),
            status: None,
            is_public: None,
            accepted_statuses: sets_accepted.then(|| monitor.accepted_statuses.clone()),
            failure_threshold: requested_threshold,
        },
    )
    .await;

    Ok(Json(monitor))
}

/// Delete a monitor
#[utoipa::path(
    delete,
    path = "/monitors/{monitor_id}",
    params(
        ("monitor_id" = i32, Path, description = "Monitor ID"),
    ),
    responses(
        (status = 204, description = "Monitor deleted successfully"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Monitor not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn delete_monitor<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(monitor_id): Path<i32>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    // Reject callers without the coarse permission before resolving the
    // resource's owner, so a forbidden caller cannot distinguish a missing id
    // from an existing monitor in another project.
    permission_guard!(auth, StatusPageDelete);
    let project_id = app_state
        .status_page_service()
        .monitor_service()
        .get_monitor_project_id(monitor_id)
        .await
        .map_err(map_error)?;
    project_permission_guard!(
        auth,
        StatusPageDelete,
        project_id,
        app_state.project_access_checker()
    );
    app_state
        .status_page_service()
        .monitor_service()
        .delete_monitor(monitor_id)
        .await
        .map_err(map_error)?;

    record_status_page_audit(
        app_state.as_ref(),
        StatusPageMutationAudit {
            actor_user_id: auth.user_id_opt(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
            action: StatusPageMutationAction::MonitorDeleted,
            project_id,
            resource_type: "monitor",
            resource_id: monitor_id,
            environment_id: None,
            monitor_id: Some(monitor_id),
            status: None,
            is_public: None,
            accepted_statuses: None,
            failure_threshold: None,
        },
    )
    .await;

    Ok(StatusCode::NO_CONTENT)
}

/// Get current status and uptime metrics for a monitor
#[utoipa::path(
    get,
    path = "/monitors/{monitor_id}/current-status",
    params(
        ("monitor_id" = i32, Path, description = "Monitor ID"),
        ("start_time" = Option<String>, Query, description = "Custom start time (ISO 8601) - overrides timeframe"),
        ("end_time" = Option<String>, Query, description = "Custom end time (ISO 8601)"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved current status", body = CurrentStatusResponse),
        (status = 400, description = "Invalid time parameters"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Monitor not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn get_current_monitor_status<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Path(monitor_id): Path<i32>,
    Query(query): Query<CurrentStatusQuery>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);
    let project_id = app_state
        .status_page_service()
        .monitor_service()
        .get_monitor_project_id(monitor_id)
        .await
        .map_err(map_error)?;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker());
    // Custom timeframe only when BOTH bounds are given; otherwise the documented
    // default (last 24h) applies. These were previously non-optional `DateTime`
    // fields, so every call had to pass both or 400 -- making the 24h-default
    // path (and this doc comment's own premise) unreachable.
    let result = match (query.start_time, query.end_time) {
        (Some(start_time), Some(end_time)) => {
            app_state
                .status_page_service()
                .monitor_service()
                .get_current_status_with_timeframes(monitor_id, *start_time, *end_time)
                .await
        }
        _ => {
            app_state
                .status_page_service()
                .monitor_service()
                .get_current_status(monitor_id)
                .await
        }
    };
    result.map(Json).map_err(map_error)
}

/// Get uptime history for a monitor
#[utoipa::path(
    get,
    path = "/monitors/{monitor_id}/uptime",
    params(
        ("monitor_id" = i32, Path, description = "Monitor ID"),
        ("days" = Option<i32>, Query, description = "Number of days of history (default: 60) - ignored if start_time/end_time provided"),
        ("start_time" = Option<String>, Query, description = "Start time (ISO 8601) - overrides days parameter"),
        ("end_time" = Option<String>, Query, description = "End time (ISO 8601) - defaults to now"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved uptime history", body = UptimeHistoryResponse),
        (status = 400, description = "Invalid time parameters"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Monitor not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn get_uptime_history<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Path(monitor_id): Path<i32>,
    Query(query): Query<UptimeQuery>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);
    let project_id = app_state
        .status_page_service()
        .monitor_service()
        .get_monitor_project_id(monitor_id)
        .await
        .map_err(map_error)?;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker());
    // Custom range only when BOTH bounds are given; otherwise fall back to the
    // `days`-based default (see get_uptime_history's own doc: 60 days). These
    // were previously non-optional `DateTime` fields, so `days` could never
    // actually take effect -- every call had to pass an explicit range.
    let result = match (query.start_time, query.end_time) {
        (Some(start_time), Some(end_time)) => {
            app_state
                .status_page_service()
                .monitor_service()
                .get_uptime_history_range(monitor_id, *start_time, *end_time)
                .await
        }
        _ => {
            app_state
                .status_page_service()
                .monitor_service()
                .get_uptime_history(monitor_id, query.days)
                .await
        }
    };
    result.map(Json).map_err(map_error)
}

/// Get bucketed status data for a monitor using TimescaleDB
#[utoipa::path(
    get,
    path = "/monitors/{monitor_id}/bucketed",
    params(
        ("monitor_id" = i32, Path, description = "Monitor ID"),
        ("interval" = Option<String>, Query, description = "Bucket interval: '5min', 'hourly', or 'daily' (default: hourly)"),
        ("start_time" = Option<String>, Query, description = "Start time (ISO 8601) (default: 24 hours ago)"),
        ("end_time" = Option<String>, Query, description = "End time (ISO 8601) (default: now)"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved bucketed status data", body = StatusBucketedResponse),
        (status = 400, description = "Invalid parameters"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Monitor not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn get_bucketed_status<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Path(monitor_id): Path<i32>,
    Query(query): Query<BucketedQuery>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);
    let project_id = app_state
        .status_page_service()
        .monitor_service()
        .get_monitor_project_id(monitor_id)
        .await
        .map_err(map_error)?;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker());
    let interval = query.interval.as_deref().unwrap_or("hourly");
    // These were previously non-optional `DateTime` fields, so the documented
    // "(default: 24 hours ago)" / "(default: now)" behavior was unreachable --
    // every call had to pass both explicitly or 400.
    let end_time = query.end_time.map(|d| *d).unwrap_or_else(Utc::now);
    let start_time = query
        .start_time
        .map(|d| *d)
        .unwrap_or_else(|| end_time - Duration::hours(24));
    app_state
        .status_page_service()
        .monitor_service()
        .get_bucketed_status(monitor_id, interval, start_time, end_time)
        .await
        .map(Json)
        .map_err(map_error)
}

/// Create a new incident
#[utoipa::path(
    post,
    path = "/projects/{project_id}/incidents",
    request_body = CreateIncidentRequest,
    params(
        ("project_id" = i32, Path, description = "Project ID"),
    ),
    responses(
        (status = 201, description = "Incident created successfully", body = IncidentResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn create_incident<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(project_id): Path<i32>,
    Json(request): Json<CreateIncidentRequest>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    project_permission_guard!(
        auth,
        StatusPageCreate,
        project_id,
        app_state.project_access_checker()
    );
    // A public first update reaches every published page showing this
    // project, so a project-scoped credential must not post for another one.
    project_scope_guard!(auth, project_id);
    let first_update_is_public = request.is_public
        && request
            .message
            .as_deref()
            .is_some_and(|m| !m.trim().is_empty());
    let incident = app_state
        .status_page_service()
        .incident_service()
        .create_incident(project_id, request)
        .await
        .map_err(map_error)?;
    if first_update_is_public {
        // A custom incident posted straight to the public changes what
        // published pages show.
        app_state
            .public_status_page_service()
            .refresh_project_pages(project_id)
            .await;
    }

    record_status_page_audit(
        app_state.as_ref(),
        StatusPageMutationAudit {
            actor_user_id: auth.user_id_opt(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
            action: StatusPageMutationAction::IncidentCreated,
            project_id,
            resource_type: "incident",
            resource_id: incident.id,
            environment_id: incident.environment_id,
            monitor_id: incident.monitor_id,
            status: Some(incident.status.clone()),
            is_public: Some(first_update_is_public),
            accepted_statuses: None,
            failure_threshold: None,
        },
    )
    .await;

    Ok((StatusCode::CREATED, Json(incident)))
}

/// List incidents for a project
#[utoipa::path(
    get,
    path = "/projects/{project_id}/incidents",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("status" = Option<String>, Query, description = "Filter by status"),
        ("page" = Option<u64>, Query, description = "Page number"),
        ("page_size" = Option<u64>, Query, description = "Items per page"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved incidents", body = IncidentListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn list_incidents<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Path(project_id): Path<i32>,
    Query(query): Query<IncidentListQuery>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker());
    let (incidents, total) = app_state
        .status_page_service()
        .incident_service()
        .list_incidents(
            project_id,
            query.environment_id,
            query.status,
            query.page,
            query.page_size,
        )
        .await
        .map_err(map_error)?;

    Ok(Json(IncidentListResponse { incidents, total }))
}

/// Get an incident by ID
#[utoipa::path(
    get,
    path = "/incidents/{incident_id}",
    params(
        ("incident_id" = i32, Path, description = "Incident ID"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved incident", body = IncidentResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Incident not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn get_incident<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Path(incident_id): Path<i32>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);
    let project_id = app_state
        .status_page_service()
        .incident_service()
        .get_incident_project_id(incident_id)
        .await
        .map_err(map_error)?;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker());
    app_state
        .status_page_service()
        .incident_service()
        .get_incident(incident_id)
        .await
        .map(Json)
        .map_err(map_error)
}

/// Update incident status
#[utoipa::path(
    patch,
    path = "/incidents/{incident_id}/status",
    request_body = UpdateIncidentStatusRequest,
    params(
        ("incident_id" = i32, Path, description = "Incident ID"),
    ),
    responses(
        (status = 200, description = "Incident status updated successfully", body = IncidentResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Incident not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn update_incident_status<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(incident_id): Path<i32>,
    Json(request): Json<UpdateIncidentStatusRequest>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    // Run the instance-wide ceiling before any ownership lookup. This keeps
    // nonexistent and cross-project ids indistinguishable to forbidden users.
    permission_guard!(auth, StatusPageWrite);
    let project_id = app_state
        .status_page_service()
        .incident_service()
        .get_incident_project_id(incident_id)
        .await
        .map_err(map_error)?;
    project_permission_guard!(
        auth,
        StatusPageWrite,
        project_id,
        app_state.project_access_checker()
    );
    let update_is_public = request.is_public;
    let incident = app_state
        .status_page_service()
        .incident_service()
        .update_incident_status(incident_id, request)
        .await
        .map_err(map_error)?;
    // A public update, or a resolution of an incident that already has one,
    // changes what published pages show.
    app_state
        .public_status_page_service()
        .refresh_project_pages(project_id)
        .await;

    record_status_page_audit(
        app_state.as_ref(),
        StatusPageMutationAudit {
            actor_user_id: auth.user_id_opt(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
            action: StatusPageMutationAction::IncidentStatusUpdated,
            project_id,
            resource_type: "incident",
            resource_id: incident.id,
            environment_id: incident.environment_id,
            monitor_id: incident.monitor_id,
            status: Some(incident.status.clone()),
            is_public: Some(update_is_public),
            accepted_statuses: None,
            failure_threshold: None,
        },
    )
    .await;

    Ok(Json(incident))
}

/// Set or clear the heading an incident shows on published status pages
#[utoipa::path(
    patch,
    path = "/incidents/{incident_id}",
    request_body = UpdateIncidentRequest,
    params(
        ("incident_id" = i32, Path, description = "Incident ID"),
    ),
    responses(
        (status = 200, description = "Incident updated; published pages are re-rendered", body = IncidentResponse),
        (status = 400, description = "Invalid public title"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Incident not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn update_incident<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(incident_id): Path<i32>,
    Json(request): Json<UpdateIncidentRequest>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    // Instance-wide ceiling first, so a forbidden caller cannot tell a
    // missing id from another project's incident.
    permission_guard!(auth, StatusPageWrite);
    let incidents = app_state.status_page_service().incident_service();
    let project_id = incidents
        .get_incident_project_id(incident_id)
        .await
        .map_err(map_error)?;
    project_permission_guard!(
        auth,
        StatusPageWrite,
        project_id,
        app_state.project_access_checker()
    );
    project_scope_guard!(auth, project_id);
    let incident = incidents
        .set_public_title(incident_id, &request.public_title)
        .await
        .map_err(map_error)?;
    app_state
        .public_status_page_service()
        .refresh_project_pages(project_id)
        .await;

    record_status_page_audit(
        app_state.as_ref(),
        StatusPageMutationAudit {
            actor_user_id: auth.user_id_opt(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
            action: StatusPageMutationAction::IncidentPublicTitleChanged,
            project_id,
            resource_type: "incident",
            resource_id: incident.id,
            environment_id: incident.environment_id,
            monitor_id: incident.monitor_id,
            status: Some(incident.status.clone()),
            is_public: None,
            accepted_statuses: None,
            failure_threshold: None,
        },
    )
    .await;

    Ok(Json(incident))
}

/// Get incident updates
#[utoipa::path(
    get,
    path = "/incidents/{incident_id}/updates",
    params(
        ("incident_id" = i32, Path, description = "Incident ID"),
        temps_core::PageQuery,
    ),
    responses(
        (status = 200, description = "One page of the incident's updates, newest first", body = IncidentUpdateList),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Incident not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn get_incident_updates<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Path(incident_id): Path<i32>,
    Query(page): Query<temps_core::PageQuery>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);
    let project_id = app_state
        .status_page_service()
        .incident_service()
        .get_incident_project_id(incident_id)
        .await
        .map_err(map_error)?;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker());
    app_state
        .status_page_service()
        .incident_service()
        .get_incident_updates(incident_id, page)
        .await
        .map(|(items, total)| Json(IncidentUpdateList::new(items, total, page)))
        .map_err(map_error)
}

temps_core::paginated_response!(
    /// One page of an incident's updates, newest first.
    IncidentUpdateList,
    IncidentUpdateResponse
);

/// Show or hide an incident update on published status pages
#[utoipa::path(
    patch,
    path = "/incidents/{incident_id}/updates/{update_id}",
    request_body = UpdateIncidentUpdateVisibilityRequest,
    params(
        ("incident_id" = i32, Path, description = "Incident ID"),
        ("update_id" = i32, Path, description = "Incident update ID"),
    ),
    responses(
        (status = 200, description = "Visibility changed; published pages re-render immediately", body = IncidentUpdateResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Incident or update not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn set_incident_update_visibility<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((incident_id, update_id)): Path<(i32, i32)>,
    Json(request): Json<UpdateIncidentUpdateVisibilityRequest>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageWrite);
    let project_id = app_state
        .status_page_service()
        .incident_service()
        .get_incident_project_id(incident_id)
        .await
        .map_err(map_error)?;
    project_permission_guard!(
        auth,
        StatusPageWrite,
        project_id,
        app_state.project_access_checker()
    );
    project_scope_guard!(auth, project_id);
    let update = app_state
        .status_page_service()
        .incident_service()
        .set_incident_update_visibility(incident_id, update_id, request.is_public)
        .await
        .map_err(map_error)?;
    app_state
        .public_status_page_service()
        .refresh_project_pages(project_id)
        .await;

    record_status_page_audit(
        app_state.as_ref(),
        StatusPageMutationAudit {
            actor_user_id: auth.user_id_opt(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
            action: StatusPageMutationAction::IncidentUpdateVisibilityChanged,
            project_id,
            resource_type: "incident_update",
            resource_id: update.id,
            environment_id: None,
            monitor_id: None,
            status: Some(
                if update.is_public {
                    "public"
                } else {
                    "private"
                }
                .to_string(),
            ),
            is_public: Some(update.is_public),
            accepted_statuses: None,
            failure_threshold: None,
        },
    )
    .await;

    Ok(Json(update))
}

/// Get bucketed incident data for a project
#[utoipa::path(
    get,
    path = "/projects/{project_id}/incidents/bucketed",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("interval" = Option<String>, Query, description = "Bucket interval: '5min', 'hourly', or 'daily' (default: hourly)"),
        ("start_time" = Option<String>, Query, description = "Start time (ISO 8601) (default: 7 days ago)"),
        ("end_time" = Option<String>, Query, description = "End time (ISO 8601) (default: now)"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved bucketed incident data", body = IncidentBucketedResponse),
        (status = 400, description = "Invalid parameters"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn get_bucketed_incidents<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Path(project_id): Path<i32>,
    Query(query): Query<IncidentListQuery>,
    Query(bucket_query): Query<BucketedQuery>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, app_state.project_access_checker());
    let interval = bucket_query.interval.as_deref().unwrap_or("hourly");
    // Previously non-optional `DateTime` fields made the documented
    // "(default: 7 days ago)" / "(default: now)" behavior unreachable -- every
    // call had to pass both explicitly or 400.
    let end_time = bucket_query.end_time.map(|d| *d).unwrap_or_else(Utc::now);
    let start_time = bucket_query
        .start_time
        .map(|d| *d)
        .unwrap_or_else(|| end_time - Duration::days(7));

    app_state
        .status_page_service()
        .incident_service()
        .get_bucketed_incidents(
            project_id,
            query.environment_id,
            interval,
            start_time,
            end_time,
        )
        .await
        .map(Json)
        .map_err(map_error)
}

/// Query parameters for batch project health
#[derive(Deserialize, utoipa::IntoParams)]
pub struct ProjectsHealthQuery {
    /// Comma-separated list of project IDs
    pub project_ids: String,
    /// Select one environment within the authorized projects; defaults to production.
    pub environment_id: Option<i32>,
}

/// Batch response for projects health
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct ProjectsMonitorHealthResponse {
    pub projects: std::collections::HashMap<String, ProjectMonitorHealth>,
}

/// Get monitor-based health summaries for multiple projects in a single query
#[utoipa::path(
    get,
    path = "/monitors-health/projects",
    params(ProjectsHealthQuery),
    responses(
        (status = 200, description = "Health summaries per project", body = ProjectsMonitorHealthResponse),
        (status = 400, description = "Invalid parameters"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "Status Page",
    security(("bearer_auth" = []))
)]
pub async fn get_projects_monitor_health<T>(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<T>>,
    Query(query): Query<ProjectsHealthQuery>,
) -> Result<impl IntoResponse, Problem>
where
    T: StatusPageAppState,
{
    permission_guard!(auth, StatusPageRead);

    let project_ids: Vec<i32> = query
        .project_ids
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();

    if project_ids.is_empty() {
        return Err(bad_request()
            .detail("project_ids must contain at least one valid ID")
            .build());
    }

    if project_ids.len() > 100 {
        return Err(bad_request()
            .detail("Maximum 100 project IDs allowed")
            .build());
    }

    require_projects_monitor_health_access(
        &auth,
        app_state.project_access_checker().as_deref(),
        &project_ids,
    )
    .await?;

    let summaries = app_state
        .status_page_service()
        .monitor_service()
        .get_projects_monitor_health_for_environment(&project_ids, query.environment_id)
        .await
        .map_err(map_error)?;

    let projects: std::collections::HashMap<String, ProjectMonitorHealth> = summaries
        .into_iter()
        .map(|s| (s.project_id.to_string(), s))
        .collect();

    Ok(Json(ProjectsMonitorHealthResponse { projects }))
}

/// Authorize a bulk status-page read before any project health is queried.
///
/// The decision is intentionally all-or-nothing: filtering an unauthorized
/// project out of the response would let callers probe project existence from
/// response shape. Team checkers are consulted through their batch APIs so a
/// request with up to 100 project ids does not cause one authorization query
/// sequence per project.
async fn require_projects_monitor_health_access(
    auth: &temps_authz::AuthContext,
    checker: Option<&dyn temps_core::ProjectAccessChecker>,
    project_ids: &[i32],
) -> Result<(), Problem> {
    let unique_project_ids: Vec<i32> = project_ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    // Deployment tokens carry no user identity for team checks. Keep their
    // existing project boundary explicit on this bulk endpoint: every id must
    // match the single project bound into the token.
    if auth.is_deployment_token() {
        let scoped_project_id = auth.project_id();
        if scoped_project_id.is_some()
            && unique_project_ids
                .iter()
                .all(|project_id| Some(*project_id) == scoped_project_id)
        {
            return Ok(());
        }

        return Err(projects_monitor_health_access_denied(
            PermissionDenialKind::CrossProjectScope,
        ));
    }

    // Instance administrators retain the same bypass as the single-project
    // project access and permission guards.
    if auth.bypasses_project_membership() {
        return Ok(());
    }

    let Some(checker) = checker else {
        // No project-access plugin is registered in plain OSS deployments.
        return Ok(());
    };
    let Some(user_id) = auth.user_id_opt() else {
        tracing::error!(
            project_ids = ?unique_project_ids,
            "status-page bulk project authorization had no user principal"
        );
        return Err(projects_monitor_health_access_check_failed());
    };

    let required_permission = temps_authz::permissions::Permission::StatusPageRead.to_string();
    let permissions = checker
        .effective_project_permissions_batch(user_id, &unique_project_ids)
        .await
        .map_err(|error| {
            tracing::error!(
                user_id,
                project_ids = ?unique_project_ids,
                error = %error,
                "status-page bulk project permission check failed"
            );
            projects_monitor_health_access_check_failed()
        })?;

    let mut coarse_fallback_ids = Vec::new();
    for project_id in &unique_project_ids {
        match permissions.get(project_id) {
            Some(Some(project_permissions)) => {
                if !project_permissions
                    .iter()
                    .any(|permission| permission == &required_permission)
                {
                    return Err(projects_monitor_health_access_denied(
                        PermissionDenialKind::ProjectPermission,
                    ));
                }
            }
            Some(None) => coarse_fallback_ids.push(*project_id),
            None => {
                tracing::error!(
                    user_id,
                    project_ids = ?unique_project_ids,
                    omitted_project_id = *project_id,
                    "status-page bulk project permission result was incomplete"
                );
                return Err(projects_monitor_health_access_check_failed());
            }
        }
    }

    if coarse_fallback_ids.is_empty() {
        return Ok(());
    }

    let coarse_access = checker
        .user_can_access_projects(user_id, &coarse_fallback_ids)
        .await
        .map_err(|error| {
            tracing::error!(
                user_id,
                project_ids = ?coarse_fallback_ids,
                error = %error,
                "status-page bulk coarse project access check failed"
            );
            projects_monitor_health_access_check_failed()
        })?;

    for project_id in coarse_fallback_ids {
        match coarse_access.get(&project_id) {
            Some(true) => {}
            Some(false) => {
                return Err(projects_monitor_health_access_denied(
                    PermissionDenialKind::ProjectAccess,
                ));
            }
            None => {
                tracing::error!(
                    user_id,
                    project_id,
                    "status-page bulk coarse project access result was incomplete"
                );
                return Err(projects_monitor_health_access_check_failed());
            }
        }
    }

    Ok(())
}

fn projects_monitor_health_access_denied(kind: PermissionDenialKind) -> Problem {
    forbidden()
        .type_("https://temps.sh/probs/project-access-denied")
        .title("Project Access Denied")
        .detail("You do not have access to all requested projects")
        .permission_denial(kind, Some("status_page:read".to_string()))
        .build()
}

fn projects_monitor_health_access_check_failed() -> Problem {
    internal_server_error()
        .type_("https://temps.sh/probs/project-access-check-failed")
        .title("Project Access Check Failed")
        .detail("Could not verify project access; please try again")
        .build()
}

/// Create router for status page endpoints
pub fn create_router<T>() -> Router<Arc<T>>
where
    T: StatusPageAppState,
{
    Router::new()
        .route("/projects/{project_id}/status", get(get_status_overview))
        .route("/projects/{project_id}/monitors", post(create_monitor))
        .route("/projects/{project_id}/monitors", get(list_monitors))
        .route(
            "/monitors-health/projects",
            get(get_projects_monitor_health),
        )
        .route("/monitors/{monitor_id}", get(get_monitor))
        .route("/monitors/{monitor_id}", patch(update_monitor))
        .route("/monitors/{monitor_id}", delete(delete_monitor))
        .route(
            "/monitors/{monitor_id}/current-status",
            get(get_current_monitor_status),
        )
        .route("/monitors/{monitor_id}/uptime", get(get_uptime_history))
        .route("/monitors/{monitor_id}/bucketed", get(get_bucketed_status))
        .route("/projects/{project_id}/incidents", post(create_incident))
        .route("/projects/{project_id}/incidents", get(list_incidents))
        .route(
            "/projects/{project_id}/incidents/bucketed",
            get(get_bucketed_incidents),
        )
        .route(
            "/incidents/{incident_id}",
            get(get_incident).patch(update_incident),
        )
        .route(
            "/incidents/{incident_id}/status",
            patch(update_incident_status),
        )
        .route(
            "/incidents/{incident_id}/updates",
            get(get_incident_updates),
        )
        .route(
            "/incidents/{incident_id}/updates/{update_id}",
            patch(set_incident_update_visibility),
        )
        .route(
            "/status-pages",
            get(list_status_pages).post(create_status_page),
        )
        .route(
            "/status-pages/{status_page_id}",
            get(get_status_page)
                .patch(update_status_page)
                .delete(delete_status_page),
        )
        .route(
            "/status-pages/{status_page_id}/preview",
            get(preview_status_page),
        )
        .route(
            "/status-pages/{status_page_id}/publish",
            post(publish_status_page),
        )
        .route(
            "/status-pages/{status_page_id}/unpublish",
            post(unpublish_status_page),
        )
        .route(
            "/status-pages/{status_page_id}/rotate-url",
            post(rotate_status_page_url),
        )
        .route(
            "/status-pages/{status_page_id}/domains",
            get(list_status_page_domains).post(add_status_page_domain),
        )
        .route(
            "/status-pages/{status_page_id}/domains/{domain_id}",
            delete(remove_status_page_domain),
        )
        .route(
            "/status-pages/{status_page_id}/domains/{domain_id}/verify",
            post(verify_status_page_domain),
        )
        .route(
            "/status-pages/{status_page_id}/domains/{domain_id}/renew",
            post(renew_status_page_domain),
        )
}

pub(crate) fn map_error(error: StatusPageError) -> Problem {
    match error {
        StatusPageError::NotFound => not_found().detail("Resource not found").build(),
        StatusPageError::TargetMonitor(error) => Problem::from(error),
        error @ (StatusPageError::StatusPageNotFound { .. }
        | StatusPageError::IncidentUpdateNotFound { .. }
        | StatusPageError::IncidentNotFound { .. }
        | StatusPageError::ProjectNotFound { .. }
        | StatusPageError::StatusPageDomainNotFound { .. }) => {
            not_found().detail(error.to_string()).build()
        }
        error @ (StatusPageError::InvalidHostname { .. }
        | StatusPageError::DomainVerificationFailed { .. }
        | StatusPageError::AcmeEmailRequired { .. }) => {
            bad_request().detail(error.to_string()).build()
        }
        error @ (StatusPageError::DomainOperationsThrottled { .. }
        | StatusPageError::InstanceDomainOperationsThrottled { .. }) => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::TOO_MANY_REQUESTS)
                .title("Too Many Domain Operations")
                .detail(error.to_string())
                .build()
        }
        error @ (StatusPageError::HostnameInUse { .. }
        | StatusPageError::StatusPageDomainLimitReached { .. }
        | StatusPageError::HostnameBindingChanged { .. }
        | StatusPageError::DomainRequiresPublishedPage { .. }) => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .title("Hostname Unavailable")
                .detail(error.to_string())
                .build()
        }
        error @ StatusPageError::CertificateOperationInProgress { .. } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .title("Certificate Operation In Progress")
                .detail(error.to_string())
                .build()
        }
        error @ StatusPageError::HostnameCertificateDuplicate { .. } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .title("Certificate Not In Use")
                .detail(error.to_string())
                .build()
        }
        error @ StatusPageError::DomainNotRenewable { .. } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .title("No Certificate To Renew")
                .detail(error.to_string())
                .build()
        }
        error @ StatusPageError::HostnameUnverifiable { .. } => {
            tracing::error!(error = %error, "status page hostname availability check failed");
            temps_core::error_builder::ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
                .title("Hostname Check Unavailable")
                .detail(error.to_string())
                .build()
        }
        error @ StatusPageError::CertificateOrder { .. } => {
            tracing::error!(error = %error, "status page certificate order failed");
            temps_core::error_builder::ErrorBuilder::new(StatusCode::BAD_GATEWAY)
                .title("Certificate Order Failed")
                .detail(error.to_string())
                .build()
        }
        error @ (StatusPageError::MonitorsNotFound { .. }
        | StatusPageError::NoComponents
        | StatusPageError::PublishWithoutMonitors { .. }
        | StatusPageError::SystemUpdateCannotBePublic { .. }) => {
            bad_request().detail(error.to_string()).build()
        }
        error @ StatusPageError::StatusPageLimitReached { .. } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .title("Status Page Limit Reached")
                .detail(error.to_string())
                .build()
        }
        error
        @ (StatusPageError::SlugGeneration { .. } | StatusPageError::SnapshotBuild { .. }) => {
            tracing::error!(error = %error, "status page operation failed");
            internal_server_error().detail(error.to_string()).build()
        }
        StatusPageError::Validation(msg) => bad_request().detail(&msg).build(),
        StatusPageError::InvalidRequest(msg) => bad_request().detail(&msg).build(),
        StatusPageError::Database(err) => {
            tracing::error!("Database error: {}", err);
            internal_server_error()
                .detail("Database error while processing status page request")
                .build()
        }
        StatusPageError::HttpClientBuild { source } => {
            tracing::error!(error = %source, "status monitor HTTP client initialization failed");
            internal_server_error()
                .detail("Status monitoring is temporarily unavailable")
                .build()
        }
        StatusPageError::Internal(msg) => {
            tracing::error!("Internal error: {}", msg);
            internal_server_error().detail(&msg).build()
        }
        StatusPageError::EnvironmentNotInProject {
            environment_id,
            project_id,
        } => bad_request()
            .detail(format!(
                "Environment {environment_id} does not belong to project {project_id}"
            ))
            .build(),
        StatusPageError::MonitorNotInProject {
            monitor_id,
            project_id,
        } => bad_request()
            .detail(format!(
                "Monitor {monitor_id} does not belong to project {project_id}"
            ))
            .build(),
        error @ (StatusPageError::EnvironmentOwnershipLookup { .. }
        | StatusPageError::ManagedMonitorReconciliation { .. }
        | StatusPageError::MonitorOwnershipLookup { .. }) => {
            tracing::error!(error = %error, "status-page association ownership lookup failed");
            internal_server_error()
                .detail("Could not validate status-page resource ownership")
                .build()
        }
    }
}

async fn record_status_page_audit<T>(app_state: &T, audit: StatusPageMutationAudit)
where
    T: StatusPageAppState,
{
    if let Err(error) = app_state.audit_service().create_audit_log(&audit).await {
        tracing::error!(
            project_id = audit.project_id,
            resource_type = audit.resource_type,
            resource_id = audit.resource_id,
            action = ?audit.action,
            error = %error,
            "failed to persist status-page mutation audit"
        );
    }
}

#[cfg(test)]
mod tests;
