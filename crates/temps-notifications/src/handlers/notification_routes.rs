// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Handlers of notification routes: which severities, projects and kinds of
//! notification reach which providers.

use super::route_access::{
    self, authorize_requested_projects, authorize_route, authorize_route_projects,
};
use super::{
    make_audit_context, run_to_completion, NotificationRouteAudit, NotificationState,
    NOTIFICATION_ROUTE_PROBLEM_TYPE,
};
use crate::routing::{
    CreateNotificationRoute, NotificationRoute, NotificationRouteCoverage, NotificationRouteError,
    NotificationRoutePage, NotificationRouteProject, NotificationRouteTestResult,
    NotificationRoutingService, RouteQuery, RouteVisibility, UpdateNotificationRoute,
};
use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_authz::{permission_guard, RequireAuth};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::RequestMetadata;

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CreateNotificationRouteRequest {
    pub name: String,
    pub enabled: Option<bool>,
    /// Lowest severity the route matches: debug, info, warning, error,
    /// critical or emergency. Case-insensitive; stored lower-case.
    #[schema(example = "error")]
    pub min_severity: String,
    /// Highest severity the route matches, same values as `min_severity`.
    /// Case-insensitive; stored lower-case.
    #[schema(example = "critical")]
    pub max_severity: String,
    /// Providers that receive the matching notifications; at least one.
    /// Duplicates are ignored and the stored list is sorted.
    pub provider_ids: Vec<i32>,
    /// Forward only these projects, each optionally narrowed to one of its
    /// environments. Empty or absent: every project, and notifications that
    /// belong to no project.
    #[serde(default)]
    pub projects: Vec<NotificationRouteProject>,
    /// Forward only these kinds of notification: uptime, http_check,
    /// cron_monitor, error_tracking, metric_alert, deployment or platform.
    /// Empty or absent: every kind.
    #[serde(default)]
    #[schema(example = json!(["uptime"]))]
    pub sources: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UpdateNotificationRouteRequest {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    /// Lowest severity the route matches: debug, info, warning, error,
    /// critical or emergency. Case-insensitive; stored lower-case.
    pub min_severity: Option<String>,
    /// Highest severity the route matches, same values as `min_severity`.
    /// Case-insensitive; stored lower-case.
    pub max_severity: Option<String>,
    /// Replacement provider list; at least one when given. Duplicates are
    /// ignored and the stored list is sorted.
    pub provider_ids: Option<Vec<i32>>,
    /// Replacement project filter; an empty list forwards every project.
    pub projects: Option<Vec<NotificationRouteProject>>,
    /// Replacement source filter; an empty list forwards every kind.
    pub sources: Option<Vec<String>>,
    /// The route's `updated_at` as you read it. When given, the update is
    /// refused with 409 if the route was saved since, so a list built from an
    /// older read does not put back a project or a notification type someone
    /// else removed meanwhile. Reload the route and apply the change again.
    pub expected_updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

pub(super) fn notification_route_problem(error: NotificationRouteError) -> Problem {
    let (status, title) = match error {
        NotificationRouteError::InvalidName
        | NotificationRouteError::NameTooLong { .. }
        | NotificationRouteError::InvalidMinimumSeverity { .. }
        | NotificationRouteError::InvalidMaximumSeverity { .. }
        | NotificationRouteError::InvalidSeverityRange { .. }
        | NotificationRouteError::NoProviders
        | NotificationRouteError::ProviderNotFound { .. }
        | NotificationRouteError::ProjectNotFound { .. }
        | NotificationRouteError::EnvironmentNotFound { .. }
        | NotificationRouteError::TooManyProjects { .. } => {
            (StatusCode::BAD_REQUEST, "Invalid notification route")
        }
        NotificationRouteError::InvalidSource { .. } => {
            (StatusCode::BAD_REQUEST, "Invalid notification source")
        }
        NotificationRouteError::EnvironmentWithoutProject { .. }
        | NotificationRouteError::EnvironmentAndNoEnvironment { .. } => {
            (StatusCode::BAD_REQUEST, "Invalid notification scope")
        }
        NotificationRouteError::InvalidSeverity { .. } => {
            (StatusCode::BAD_REQUEST, "Invalid notification severity")
        }
        NotificationRouteError::RouteNotFound { .. } => {
            (StatusCode::NOT_FOUND, "Notification route not found")
        }
        NotificationRouteError::DuplicateName { .. } => {
            (StatusCode::CONFLICT, "Notification route already exists")
        }
        NotificationRouteError::ProjectsChanged { .. }
        | NotificationRouteError::RouteChanged { .. } => {
            (StatusCode::CONFLICT, "Notification route changed")
        }
        NotificationRouteError::Database { .. }
        | NotificationRouteError::CatchAllRouteDatabase { .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Notification route operation failed",
        ),
    };
    let detail = if matches!(
        error,
        NotificationRouteError::Database { .. }
            | NotificationRouteError::CatchAllRouteDatabase { .. }
    ) {
        tracing::error!(error = %error, "Notification route database operation failed");
        "The notification route operation could not be completed".to_string()
    } else {
        error.to_string()
    };
    ErrorBuilder::new(status)
        .type_(NOTIFICATION_ROUTE_PROBLEM_TYPE)
        .title(title)
        .detail(detail)
        .build()
}

#[utoipa::path(
    get,
    path = "/notification-routes",
    params(temps_core::PaginationParams),
    responses(
        (status = 200, description = "Notification routes", body = NotificationRoutePage),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Routes",
    security(("bearer_auth" = []))
)]
pub(super) async fn list_notification_routes(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Query(pagination): Query<temps_core::PaginationParams>,
) -> Result<Json<NotificationRoutePage>, Problem> {
    permission_guard!(auth, NotificationProvidersRead);
    let (page, page_size) = pagination.normalize();
    let routes = route_access::list_routes(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        page,
        page_size,
    )
    .await?;
    auth.record_delegated_listing(
        routes
            .items
            .iter()
            .flat_map(|route| route.projects.iter().map(|row| row.project_id)),
    );
    Ok(Json(routes))
}

#[utoipa::path(
    get,
    path = "/notification-routes/{id}",
    params(("id" = i32, Path, description = "Route ID")),
    responses(
        (status = 200, description = "Notification route", body = NotificationRoute),
        (status = 404, description = "Route not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Routes",
    security(("bearer_auth" = []))
)]
pub(super) async fn get_notification_route(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<NotificationRoute>, Problem> {
    permission_guard!(auth, NotificationProvidersRead);
    let route = route_access::read_route(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    auth.record_delegated_listing(route.projects.iter().map(|row| row.project_id));
    Ok(Json(route))
}

#[utoipa::path(
    post,
    path = "/notification-routes",
    request_body = CreateNotificationRouteRequest,
    responses(
        (status = 201, description = "Route created", body = NotificationRoute),
        (status = 400, description = "Invalid route"),
        (status = 409, description = "Route name already exists"),
        (status = 403, description = "Your access is limited to some projects, and the route forwards a project you cannot access, or every project"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Routes",
    security(("bearer_auth" = []))
)]
pub(super) async fn create_notification_route(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateNotificationRouteRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersCreate);
    authorize_requested_projects(&auth, &app_state.project_access_checker, &request.projects)
        .await?;
    let route = app_state
        .notification_routing_service
        .create(CreateNotificationRoute {
            name: request.name,
            enabled: request.enabled.unwrap_or(true),
            min_severity: request.min_severity,
            max_severity: request.max_severity,
            provider_ids: request.provider_ids,
            projects: request.projects,
            sources: request.sources,
        })
        .await
        .map_err(notification_route_problem)?;
    let audit = NotificationRouteAudit {
        context: make_audit_context(&auth, &metadata),
        route_id: route.id,
        action: "NOTIFICATION_ROUTE_CREATED".to_string(),
    };
    if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
        tracing::error!(route_id = route.id, error = %error, "Failed to audit notification route creation");
    }
    Ok((StatusCode::CREATED, Json(route)))
}

#[utoipa::path(
    put,
    path = "/notification-routes/{id}",
    params(("id" = i32, Path, description = "Route ID")),
    request_body = UpdateNotificationRouteRequest,
    responses(
        (status = 200, description = "Route updated", body = NotificationRoute),
        (status = 400, description = "Invalid route"),
        (status = 403, description = "Your access is limited to some projects, and the route forwards a project you cannot access, or every project"),
        (status = 404, description = "Route not found"),
        (status = 409, description = "Route name already exists, the route was saved after `expected_updated_at`, or it forwards other projects than when the request was authorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Routes",
    security(("bearer_auth" = []))
)]
pub(super) async fn update_notification_route(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateNotificationRouteRequest>,
) -> Result<Json<NotificationRoute>, Problem> {
    permission_guard!(auth, NotificationProvidersWrite);
    // The route as it forwards now (a route only for projects the caller
    // cannot see is not found, one also forwarding such a project or every
    // project is refused), and the projects it is given.
    let authorized = authorize_route(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    if let Some(projects) = request.projects.as_deref() {
        authorize_requested_projects(&auth, &app_state.project_access_checker, projects).await?;
    }
    run_to_completion("notification route update", id, async move {
        // The update refuses (409) if the route was moved to other projects
        // after this check: the access just checked must be to the projects it
        // changes.
        let route = app_state
            .notification_routing_service
            .update_authorized(
                id,
                UpdateNotificationRoute {
                    name: request.name,
                    enabled: request.enabled,
                    min_severity: request.min_severity,
                    max_severity: request.max_severity,
                    provider_ids: request.provider_ids,
                    projects: request.projects,
                    sources: request.sources,
                    expected_updated_at: request.expected_updated_at,
                },
                &authorized,
            )
            .await
            .map_err(notification_route_problem)?;
        let audit = NotificationRouteAudit {
            context: make_audit_context(&auth, &metadata),
            route_id: route.id,
            action: "NOTIFICATION_ROUTE_UPDATED".to_string(),
        };
        if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
            tracing::error!(route_id = route.id, error = %error, "Failed to audit notification route update");
        }
        Ok(Json(route))
    })
    .await
}

#[utoipa::path(
    delete,
    path = "/notification-routes/{id}",
    params(("id" = i32, Path, description = "Route ID")),
    responses(
        (status = 204, description = "Route deleted"),
        (status = 403, description = "Your access is limited to some projects, and the route forwards a project you cannot access, or every project"),
        (status = 404, description = "Route not found"),
        (status = 409, description = "The route forwards other projects than when the request was authorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Routes",
    security(("bearer_auth" = []))
)]
pub(super) async fn delete_notification_route(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<StatusCode, Problem> {
    permission_guard!(auth, NotificationProvidersDelete);
    // Deleting a route stops the notifications of every project it forwards,
    // so it needs access to each of them, as editing the route does.
    let authorized = authorize_route(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    run_to_completion("notification route deletion", id, async move {
        app_state
            .notification_routing_service
            .delete_authorized(id, &authorized)
            .await
            .map_err(notification_route_problem)?;
        let audit = NotificationRouteAudit {
            context: make_audit_context(&auth, &metadata),
            route_id: id,
            action: "NOTIFICATION_ROUTE_DELETED".to_string(),
        };
        if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
            tracing::error!(route_id = id, error = %error, "Failed to audit notification route deletion");
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct NotificationDeliveryCoverageQuery {
    /// Severity of the notification to check: debug, info, warning, error,
    /// critical or emergency.
    pub severity: String,
    /// Project the notification would be about. Absent: the notification
    /// carries no project (an alarm of a database linked to none), so routes
    /// filtered by project do not cover it.
    pub project_id: Option<i32>,
    /// Environment of `project_id` the notification would be about. Absent:
    /// routes narrowed to an environment count as covering it, unless
    /// `without_environment` is set.
    pub environment_id: Option<i32>,
    /// The notification is known to carry no environment (a metric rule
    /// saved without one, a platform alarm), so routes narrowed to an
    /// environment do not cover it. Cannot be combined with `environment_id`.
    #[serde(default)]
    pub without_environment: bool,
    /// Kind of notification: uptime, http_check, cron_monitor,
    /// error_tracking, metric_alert, deployment or platform. Absent: routes
    /// filtered by source count as covering it.
    pub source: Option<String>,
}

/// Whether a notification of one severity would reach anyone, with the
/// console page that fixes it when it would not.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct NotificationDeliveryCoverageResponse {
    pub severity: String,
    /// Whether at least one destination would receive the notification.
    pub configured: bool,
    /// Enabled routes whose severity range contains `severity`.
    pub route_ids: Vec<i32>,
    /// Enabled providers those routes deliver to.
    pub provider_ids: Vec<i32>,
    /// Whether Temps Cloud also delivers notifications from this instance.
    pub cloud_delivery: bool,
    /// Why nothing would be delivered, when `configured` is false.
    pub reason: Option<String>,
    /// Console path that fixes the gap, when `configured` is false.
    pub setup_path: Option<String>,
}

pub(super) fn delivery_coverage_response(
    coverage: NotificationRouteCoverage,
    cloud_delivery: bool,
) -> NotificationDeliveryCoverageResponse {
    let configured = cloud_delivery || !coverage.provider_ids.is_empty();
    let (reason, setup_path) = if configured {
        (None, None)
    } else if !coverage.any_provider_configured {
        (
            Some("No notification provider is configured".to_string()),
            Some("/settings/notifications/new".to_string()),
        )
    } else {
        (
            Some(format!(
                "No enabled notification route sends {} notifications to an enabled provider",
                coverage.severity
            )),
            Some("/settings/notifications?tab=routes".to_string()),
        )
    };
    NotificationDeliveryCoverageResponse {
        severity: coverage.severity,
        configured,
        route_ids: coverage.route_ids,
        provider_ids: coverage.provider_ids,
        cloud_delivery,
        reason,
        setup_path,
    }
}

/// Check whether a notification of the given severity would be delivered
#[utoipa::path(
    get,
    path = "/notification-routes/coverage",
    params(NotificationDeliveryCoverageQuery),
    responses(
        (status = 200, description = "Delivery coverage for the severity", body = NotificationDeliveryCoverageResponse),
        (status = 400, description = "Invalid severity", body = temps_core::problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = temps_core::problemdetails::ProblemDetails)
    ),
    tag = "Notification Routes",
    security(("bearer_auth" = []))
)]
pub(super) async fn get_notification_delivery_coverage(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<NotificationDeliveryCoverageQuery>,
) -> Result<Json<NotificationDeliveryCoverageResponse>, Problem> {
    permission_guard!(auth, NotificationProvidersRead);
    authorize_route_projects(&auth, &app_state.project_access_checker, query.project_id).await?;
    let severity = NotificationRoutingService::parse_severity(&query.severity)
        .map_err(notification_route_problem)?;
    let source = query
        .source
        .as_deref()
        .map(NotificationRoutingService::parse_source)
        .transpose()
        .map_err(notification_route_problem)?;
    if let (None, Some(environment_id)) = (query.project_id, query.environment_id) {
        return Err(notification_route_problem(
            NotificationRouteError::EnvironmentWithoutProject { environment_id },
        ));
    }
    if let (true, Some(environment_id)) = (query.without_environment, query.environment_id) {
        return Err(notification_route_problem(
            NotificationRouteError::EnvironmentAndNoEnvironment { environment_id },
        ));
    }
    let mut route_query = RouteQuery::partial(query.project_id, query.environment_id, source);
    if query.without_environment {
        route_query = route_query.without_environment();
    }
    // A route counts through the project asked about, authorized above, even
    // when it also forwards others: those are neither matched nor named.
    let visibility = RouteVisibility::Only(query.project_id.into_iter().collect());
    let coverage = app_state
        .notification_routing_service
        .coverage_visible(severity, &route_query, &visibility)
        .await
        .map_err(notification_route_problem)?;
    Ok(Json(delivery_coverage_response(
        coverage,
        app_state.notification_service.cloud_notifications_enabled(),
    )))
}

/// Send a test notification through a route to each of its providers
#[utoipa::path(
    post,
    path = "/notification-routes/{id}/test",
    params(("id" = i32, Path, description = "Route ID")),
    responses(
        (status = 200, description = "Per-provider test results", body = NotificationRouteTestResult),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Route not found", body = temps_core::problemdetails::ProblemDetails),
        (status = 409, description = "The route forwards other projects than when the request was authorized; nothing was sent", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = temps_core::problemdetails::ProblemDetails)
    ),
    tag = "Notification Routes",
    security(("bearer_auth" = []))
)]
pub(super) async fn test_notification_route(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<Json<NotificationRouteTestResult>, Problem> {
    // Sends real messages to every destination on the route, like the
    // provider test, so it requires write.
    permission_guard!(auth, NotificationProvidersWrite);
    // Checked before anything is sent: a route only for projects the caller
    // cannot see is not found, one also forwarding such a project is refused.
    let authorized = authorize_route(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    let result = app_state
        .notification_service
        .test_route_authorized(id, &authorized)
        .await
        .map_err(notification_route_problem)?;
    let audit = NotificationRouteAudit {
        context: make_audit_context(&auth, &metadata),
        route_id: id,
        action: "NOTIFICATION_ROUTE_TESTED".to_string(),
    };
    if let Err(error) = app_state.audit_service.create_audit_log(&audit).await {
        tracing::error!(route_id = id, error = %error, "Failed to audit notification route test");
    }
    Ok(Json(result))
}
