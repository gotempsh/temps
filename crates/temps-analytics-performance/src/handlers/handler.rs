// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::types::AppState;
use crate::services::service::{
    GroupBy, GroupedPageMetric, GroupedPageMetricsResponse, MetricsOverTimeResponse,
    PerformanceError, PerformanceMetricsResponse, RecordPerformanceMetricsConfig,
    SpeedSegmentFilters, UpdatePerformanceMetricsConfig,
};
use axum::http::header::{self, HeaderMap};
use axum::Extension;
use axum::{
    extract::{Query, RawQuery, State},
    http::StatusCode,
    response::{IntoResponse, Json},
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_analytics::ingest_keys::{
    extract_analytics_key, keyed_ingest_cors, resolve_client_identity, resolve_keyed_ingest_scope,
    stamp_retry_after_on_rate_limited, wildcard_ingest_cors, IngestBranch, IngestJson,
    KeyedIngestCors,
};
use temps_analytics_events::VisitorBudget;
use temps_authz::{project_access_guard, AuthContext, Permission, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::DateTime;
use temps_entities::analytics_identity_mode::AnalyticsIdentityMode;
use tracing::{error, info};
use utoipa::{OpenApi, ToSchema};

/// Manual auth check for this crate's dashboard-query handlers.
///
/// These handlers predate the `Result<impl IntoResponse, Problem>` convention
/// used elsewhere and return `(StatusCode, Json<ErrorResponse>)` instead, so
/// they can't use the `permission_guard!`/`project_scope_guard!` macros
/// directly (those return `Problem`). This mirrors the same two checks, plus
/// the team-membership project access check via `project_access_guard!`
/// (bridged to `Problem` internally by `require_project_access` and then
/// converted back to this crate's `ErrorResponse` shape).
async fn require_analytics_read(
    auth: &AuthContext,
    project_id: i32,
    project_access_checker: &Option<Arc<dyn temps_core::ProjectAccessChecker>>,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    if !auth.has_permission(&Permission::AnalyticsRead) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "Insufficient permissions".to_string(),
                details: Some("This operation requires the AnalyticsRead permission".to_string()),
            }),
        ));
    }
    if !auth.is_scoped_to_project(project_id) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "Cross-project access denied".to_string(),
                details: Some(
                    "This deployment token is scoped to a different project and cannot access this resource"
                        .to_string(),
                ),
            }),
        ));
    }
    require_project_access(auth, project_id, project_access_checker)
        .await
        .map_err(problem_to_error_response)?;
    Ok(())
}

/// Confines a human session to the projects/teams they belong to. No-op when
/// no `ProjectAccessChecker` is registered (plain OSS); enforced when EE
/// Teams installs one. Isolated in its own `async fn` returning `Problem`
/// because `project_access_guard!` does a bare `return Err(problem)` and so
/// requires that exact return type.
async fn require_project_access(
    auth: &AuthContext,
    project_id: i32,
    project_access_checker: &Option<Arc<dyn temps_core::ProjectAccessChecker>>,
) -> Result<(), Problem> {
    project_access_guard!(auth, project_id, project_access_checker);
    Ok(())
}

/// Converts a `Problem` (RFC 7807) produced by `project_access_guard!` into
/// this crate's pre-existing `(StatusCode, Json<ErrorResponse>)` error shape.
fn problem_to_error_response(problem: Problem) -> (StatusCode, Json<ErrorResponse>) {
    let status = problem.status_code;
    let error = problem
        .body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Forbidden")
        .to_string();
    let details = problem
        .body
        .get("detail")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    (status, Json(ErrorResponse { error, details }))
}

#[derive(Deserialize, Clone, ToSchema)]
pub struct PerformanceMetricsQuery {
    start_date: DateTime,
    end_date: DateTime,
    project_id: i32,
    environment_id: Option<i32>,
    deployment_id: Option<i32>,
    /// Device type filter: "desktop" or "mobile"
    device_type: Option<String>,
    /// Include crawler/datacenter (bot) samples. Defaults to false — bots
    /// are excluded from the read view but always stored at ingest.
    include_bots: Option<bool>,
    /// Segment filters (filter_path, filter_country, filter_region,
    /// filter_city, filter_browser, filter_operating_system) — flattened so
    /// each remains a top-level query string param.
    #[serde(flatten)]
    segment: SpeedSegmentFilters,
}

#[derive(Deserialize, Clone, ToSchema)]
pub struct GroupedPageMetricsQuery {
    start_date: DateTime,
    end_date: DateTime,
    project_id: i32,
    environment_id: Option<i32>,
    deployment_id: Option<i32>,
    /// Device type filter: "desktop" or "mobile"
    device_type: Option<String>,
    /// Include crawler/datacenter (bot) samples. Defaults to false.
    include_bots: Option<bool>,
    // "path", "country", "region", "city", "device_type", "browser", "operating_system"
    group_by: String,
    /// Segment filters — same shape as `PerformanceMetricsQuery`.
    #[serde(flatten)]
    segment: SpeedSegmentFilters,
}

#[derive(Deserialize, Clone, ToSchema)]
pub struct HasMetricsQuery {
    project_id: i32,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HasMetricsResponse {
    pub has_metrics: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorResponse {
    pub error: String,
    pub details: Option<String>,
}

/// Speed metrics payload for recording web vitals
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpeedMetricsPayload {
    /// Time to First Byte (milliseconds)
    pub ttfb: Option<f32>,
    /// Largest Contentful Paint (milliseconds)
    pub lcp: Option<f32>,
    /// First Input Delay (milliseconds)
    pub fid: Option<f32>,
    /// First Contentful Paint (milliseconds)
    pub fcp: Option<f32>,
    /// Cumulative Layout Shift (score)
    pub cls: Option<f32>,
    /// Interaction to Next Paint (milliseconds)
    pub inp: Option<f32>,
    /// Screen width in pixels
    pub screen_width: Option<i16>,
    /// Screen height in pixels
    pub screen_height: Option<i16>,
    /// Viewport width in pixels
    pub viewport_width: Option<i16>,
    /// Viewport height in pixels
    pub viewport_height: Option<i16>,
    /// Browser language
    pub language: Option<String>,
    /// Page pathname
    pub pathname: Option<String>,
    /// Query string
    pub query: Option<String>,
    /// The referrer of the page measured (`document.referrer` when it
    /// loaded, `""` when it had none), so the project's referrer rules and
    /// the spam list apply to its samples as they apply to its page view.
    /// Older SDKs omit it; their samples follow the session's latest page
    /// view of the same path instead.
    pub referrer: Option<String>,
    /// Client-generated visitor id, used only when the request carries no
    /// Temps-issued `_temps_visitor_id` cookie — i.e. Temps is used purely as
    /// an analytics backend for an app it doesn't deploy/proxy (gotempsh/temps#848).
    pub visitor_id: Option<String>,
    /// Client-generated session id fallback (see `visitor_id`).
    pub session_id: Option<String>,
}

/// Update speed metrics payload for late-loading metrics
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSpeedMetricsPayload {
    /// Cumulative Layout Shift (score)
    pub cls: Option<f32>,
    /// Interaction to Next Paint (milliseconds)
    pub inp: Option<f32>,
    /// Client-generated visitor id fallback (see [`SpeedMetricsPayload::visitor_id`]).
    /// Required to identify the right row on the keyed path, where there is
    /// no Temps-issued cookie to fall back on.
    pub visitor_id: Option<String>,
    /// Client-generated session id fallback (see [`SpeedMetricsPayload::visitor_id`]).
    pub session_id: Option<String>,
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_performance_metrics,
        get_metrics_over_time,
        get_grouped_page_metrics,
        has_performance_metrics,
        record_speed_metrics,
        update_speed_metrics
    ),
    components(
        schemas(
            PerformanceMetricsResponse,
            MetricsOverTimeResponse,
            GroupedPageMetricsResponse,
            GroupedPageMetric,
            PerformanceMetricsQuery,
            GroupedPageMetricsQuery,
            HasMetricsQuery,
            HasMetricsResponse,
            SpeedMetricsPayload,
            UpdateSpeedMetricsPayload,
            ErrorResponse
        )
    ),
    tags(
        (name = "Performance", description = "Performance metrics management")
    )
)]
pub struct PerformanceApiDoc;

/// Admin routes for performance metrics (dashboard queries).
pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/performance/metrics", get(get_performance_metrics))
        .route("/performance/metrics-over-time", get(get_metrics_over_time))
        .route("/performance/page-metrics", get(get_grouped_page_metrics))
        .route("/performance/has-metrics", get(has_performance_metrics))
}

/// Public ingest routes for performance metrics — called by browser SDKs.
///
/// CORS is two layers: the wildcard policy every request has always had, and,
/// outside it, the keyed policy that grants credentialed CORS to the origins an
/// ingest key admits (gotempsh/temps#1416). See
/// [`temps_analytics::ingest_keys::cors`].
pub fn configure_public_routes(cors: KeyedIngestCors) -> Router<Arc<AppState>> {
    Router::new()
        .route("/_temps/speed", post(record_speed_metrics))
        .route("/_temps/speed/update", post(update_speed_metrics))
        .layer(axum::middleware::map_response(
            stamp_retry_after_on_rate_limited,
        ))
        .layer(wildcard_ingest_cors())
        .layer(axum::middleware::from_fn_with_state(
            cors,
            keyed_ingest_cors,
        ))
}

/// Get performance metrics
#[utoipa::path(
    tag = "Performance",
    get,
    path = "/performance/metrics",
    params(
        ("start_date" = String, Query, description = "Start date in format YYYY-MM-DD HH:MM:SS"),
        ("end_date" = String, Query, description = "End date in format YYYY-MM-DD HH:MM:SS"),
        ("project_id" = i32, Query, description = "Project ID or slug"),
        ("environment_id" = Option<i32>, Query, description = "Environment ID (optional)"),
        ("deployment_id" = Option<i32>, Query, description = "Deployment ID (optional)"),
        ("device_type" = Option<String>, Query, description = "Device type filter: desktop or mobile (optional)"),
        ("include_bots" = Option<bool>, Query, description = "Include crawler/datacenter bot samples (default false)"),
        ("filter_path" = Option<String>, Query, description = "Filter to one page pathname, exact match (optional). `path` is accepted as an alias."),
        ("filter_country" = Option<String>, Query, description = "Filter to one country (optional)"),
        ("filter_region" = Option<String>, Query, description = "Filter to one region (optional)"),
        ("filter_city" = Option<String>, Query, description = "Filter to one city (optional)"),
        ("filter_browser" = Option<String>, Query, description = "Filter to one browser (optional)"),
        ("filter_operating_system" = Option<String>, Query, description = "Filter to one operating system (optional)")
    ),
    responses(
        (status = 200, description = "Successfully retrieved performance metrics", body = PerformanceMetricsResponse),
        (status = 400, description = "Invalid date format or missing parameters", body = ErrorResponse),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    security(("bearer_auth" = []))
)]
async fn get_performance_metrics(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<PerformanceMetricsQuery>,
) -> Result<Json<PerformanceMetricsResponse>, (StatusCode, Json<ErrorResponse>)> {
    require_analytics_read(&auth, query.project_id, &state.project_access_checker).await?;

    match state
        .performance_service
        .get_metrics(
            query.start_date.into(),
            query.end_date.into(),
            query.project_id,
            query.environment_id,
            query.deployment_id,
            query.device_type,
            &query.segment,
            query.include_bots.unwrap_or(false),
        )
        .await
    {
        Ok(metrics) => Ok(Json(metrics)),
        Err(e) => {
            error!("Error fetching performance metrics: {:?}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "Failed to fetch performance metrics".to_string(),
                    details: Some(format!("Error retrieving metrics: {:?}", e)),
                }),
            ))
        }
    }
}

/// Get metrics over time
#[utoipa::path(
    tag = "Performance",
    get,
    path = "/performance/metrics-over-time",
    params(
        ("start_date" = String, Query, description = "Start date in format YYYY-MM-DDTHH:MM:SSZ"),
        ("end_date" = String, Query, description = "End date in format YYYY-MM-DDTHH:MM:SSZ"),
        ("project_id" = i32, Query, description = "Project ID or slug"),
        ("environment_id" = Option<i32>, Query, description = "Environment ID (optional)"),
        ("deployment_id" = Option<i32>, Query, description = "Deployment ID (optional)"),
        ("device_type" = Option<String>, Query, description = "Device type filter: desktop or mobile (optional)"),
        ("include_bots" = Option<bool>, Query, description = "Include crawler/datacenter bot samples (default false)"),
        ("filter_path" = Option<String>, Query, description = "Filter to one page pathname, exact match (optional). `path` is accepted as an alias."),
        ("filter_country" = Option<String>, Query, description = "Filter to one country (optional)"),
        ("filter_region" = Option<String>, Query, description = "Filter to one region (optional)"),
        ("filter_city" = Option<String>, Query, description = "Filter to one city (optional)"),
        ("filter_browser" = Option<String>, Query, description = "Filter to one browser (optional)"),
        ("filter_operating_system" = Option<String>, Query, description = "Filter to one operating system (optional)")
    ),
    responses(
        (status = 200, description = "Successfully retrieved metrics over time", body = MetricsOverTimeResponse),
        (status = 400, description = "Invalid date format or missing parameters", body = ErrorResponse),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    security(("bearer_auth" = []))
)]
async fn get_metrics_over_time(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<PerformanceMetricsQuery>,
) -> Result<Json<MetricsOverTimeResponse>, (StatusCode, Json<ErrorResponse>)> {
    require_analytics_read(&auth, query.project_id, &state.project_access_checker).await?;

    match state
        .performance_service
        .get_metrics_over_time(
            query.start_date.into(),
            query.end_date.into(),
            query.project_id,
            query.environment_id,
            query.deployment_id,
            query.device_type,
            &query.segment,
            query.include_bots.unwrap_or(false),
        )
        .await
    {
        Ok(metrics) => Ok(Json(metrics)),
        Err(e) => {
            error!("Error fetching metrics over time: {:?}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "Failed to fetch metrics over time".to_string(),
                    details: Some(format!("Error retrieving metrics: {:?}", e)),
                }),
            ))
        }
    }
}

/// Get grouped page metrics
#[utoipa::path(
    tag = "Performance",
    get,
    path = "/performance/page-metrics",
    params(
        ("start_date" = String, Query, description = "Start date in format YYYY-MM-DDTHH:MM:SSZ"),
        ("end_date" = String, Query, description = "End date in format YYYY-MM-DDTHH:MM:SSZ"),
        ("project_id" = i32, Query, description = "Project ID or slug"),
        ("environment_id" = Option<i32>, Query, description = "Environment ID (optional)"),
        ("deployment_id" = Option<i32>, Query, description = "Deployment ID (optional)"),
        ("group_by" = String, Query, description = "Group by: path, country, region, city, device_type, browser, operating_system"),
        ("device_type" = Option<String>, Query, description = "Device type filter: desktop or mobile (optional)"),
        ("include_bots" = Option<bool>, Query, description = "Include crawler/datacenter bot samples (default false)"),
        ("filter_path" = Option<String>, Query, description = "Filter to one page pathname, exact match (optional). `path` is accepted as an alias."),
        ("filter_country" = Option<String>, Query, description = "Filter to one country (optional)"),
        ("filter_region" = Option<String>, Query, description = "Filter to one region (optional)"),
        ("filter_city" = Option<String>, Query, description = "Filter to one city (optional)"),
        ("filter_browser" = Option<String>, Query, description = "Filter to one browser (optional)"),
        ("filter_operating_system" = Option<String>, Query, description = "Filter to one operating system (optional)")
    ),
    responses(
        (status = 200, description = "Successfully retrieved grouped page metrics", body = GroupedPageMetricsResponse),
        (status = 400, description = "Invalid date format, missing parameters, or invalid group_by value", body = ErrorResponse),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    security(("bearer_auth" = []))
)]
async fn get_grouped_page_metrics(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<GroupedPageMetricsQuery>,
) -> Result<Json<GroupedPageMetricsResponse>, (StatusCode, Json<ErrorResponse>)> {
    require_analytics_read(&auth, query.project_id, &state.project_access_checker).await?;

    let group_by = match query.group_by.as_str() {
        "path" => GroupBy::Path,
        "country" => GroupBy::Country,
        "region" => GroupBy::Region,
        "city" => GroupBy::City,
        "device_type" => GroupBy::DeviceType,
        "browser" => GroupBy::Browser,
        "operating_system" => GroupBy::OperatingSystem,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "Invalid group_by parameter".to_string(),
                    details: Some(
                        "group_by must be one of: path, country, region, city, device_type, browser, operating_system"
                            .to_string(),
                    ),
                }),
            ))
        }
    };

    match state
        .performance_service
        .get_grouped_page_metrics(
            query.start_date.into(),
            query.end_date.into(),
            query.project_id,
            query.environment_id,
            query.deployment_id,
            query.device_type.clone(),
            &query.segment,
            query.include_bots.unwrap_or(false),
            group_by,
        )
        .await
    {
        Ok(metrics) => Ok(Json(metrics)),
        Err(e) => {
            error!("Error fetching grouped page metrics: {:?}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "Failed to fetch grouped page metrics".to_string(),
                    details: Some(format!("Error retrieving metrics: {:?}", e)),
                }),
            ))
        }
    }
}

/// Check if performance metrics exist for a project
#[utoipa::path(
    tag = "Performance",
    get,
    path = "/performance/has-metrics",
    params(
        ("project_id" = i32, Query, description = "Project ID")
    ),
    responses(
        (status = 200, description = "Successfully checked performance metrics availability", body = HasMetricsResponse),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    security(("bearer_auth" = []))
)]
async fn has_performance_metrics(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<HasMetricsQuery>,
) -> Result<Json<HasMetricsResponse>, (StatusCode, Json<ErrorResponse>)> {
    require_analytics_read(&auth, query.project_id, &state.project_access_checker).await?;

    match state
        .performance_service
        .has_metrics(query.project_id)
        .await
    {
        Ok(has_metrics) => Ok(Json(HasMetricsResponse { has_metrics })),
        Err(e) => {
            error!("Error checking performance metrics: {:?}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "Failed to check performance metrics".to_string(),
                    details: Some(format!("Error checking metrics: {:?}", e)),
                }),
            ))
        }
    }
}

/// The scope a performance metric is attributed to.
#[derive(Debug, PartialEq, Eq)]
struct MetricScope {
    project_id: i32,
    /// `None` when the route has no environment — an app Temps does not deploy.
    environment_id: Option<i32>,
    /// `None` when the environment has no live Temps deployment.
    deployment_id: Option<i32>,
}

/// Derive the metric scope from a resolved route.
///
/// **Only a missing project drops the event.** A route without an environment
/// or without a deployment is a normal, recordable state: the environment may
/// simply have nothing deployed right now, and (per ADR-040) the app may not be
/// Temps-deployed at all. Both handlers previously early-returned `204` in
/// those cases, which looked like success to the browser SDK while silently
/// discarding every web vital. Both DB columns are nullable, so pass the
/// `Option` through instead of dropping the row.
fn metric_scope_from_route(route: &temps_routes::RouteInfo) -> Option<MetricScope> {
    // No project means a sandbox/orphaned route with nothing to attribute the
    // metric to; `project_id` is `NOT NULL` with a real FK, so there is no
    // value we could write.
    let project = route.project.as_ref()?;
    Some(MetricScope {
        project_id: project.id,
        environment_id: route.environment.as_ref().map(|e| e.id),
        deployment_id: route.deployment.as_ref().map(|d| d.id),
    })
}

impl From<temps_analytics::ResolvedIngestScope> for MetricScope {
    /// A resolved ingest key **replaces** Host-based resolution (ADR-040 §3) —
    /// it is never merged with a route lookup.
    fn from(scope: temps_analytics::ResolvedIngestScope) -> Self {
        Self {
            project_id: scope.project_id,
            environment_id: scope.environment_id,
            deployment_id: scope.deployment_id,
        }
    }
}

/// The session and visitor a speed sample, or its late update, belongs to.
///
/// A cookieless project's (ADR 109 D3) come from the request alone, derived
/// exactly as event ingest derives them, and any id the browser sent is
/// ignored as event ingest ignores it. The sample then carries the session
/// its page view was recorded under, so the referrer-exclusion lookup finds
/// that page view's decision, and a late update finds the visitor's own
/// sample. `route_mode` is the mode on the routed project row; the keyed
/// path has none and reads the cached mode instead. The third value is the
/// budget a visitor row created for the sample is charged to.
#[allow(
    clippy::too_many_arguments,
    reason = "both speed handlers pass the same request parts; a struct would only rename them"
)]
async fn sample_identity(
    state: &AppState,
    project_id: i32,
    route_mode: Option<AnalyticsIdentityMode>,
    metadata: &temps_core::RequestMetadata,
    user_agent: Option<&str>,
    payload_session: Option<String>,
    payload_visitor: Option<String>,
    branch: IngestBranch,
) -> Result<
    (Option<String>, Option<String>, VisitorBudget),
    temps_analytics::cookieless::CookielessIdentityError,
> {
    let mode = match route_mode {
        Some(mode) => mode,
        None => state.cookieless_identity.identity_mode(project_id).await?,
    };
    if mode.is_cookieless() {
        let visit = state
            .cookieless_identity
            .visit(
                project_id,
                &metadata.ip_address,
                user_agent.unwrap_or_default(),
            )
            .await?;
        return Ok((
            Some(visit.session_id),
            Some(visit.visitor_id),
            VisitorBudget::for_derived_id(branch),
        ));
    }
    Ok((
        resolve_client_identity(metadata.session_id_cookie.clone(), payload_session, branch),
        resolve_client_identity(metadata.visitor_id_cookie.clone(), payload_visitor, branch),
        VisitorBudget::Client,
    ))
}

/// 503 when a cookieless project's visitor cannot be derived: storing the
/// sample under no identity would hide it from its session and visitor.
fn identity_unavailable(
    project_id: i32,
    error: &temps_analytics::cookieless::CookielessIdentityError,
) -> axum::response::Response {
    error!(
        project_id,
        "Could not derive the cookieless visitor of a speed sample: {}", error
    );
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorResponse {
            error: "Visitor identity unavailable".to_string(),
            details: None,
        }),
    )
        .into_response()
}

/// What a speed sample is matched against in the project's traffic filters.
/// `referrer_host` is the canonical host of the measured page's referrer,
/// when the SDK sent one. Datacenter traffic is left out at read time instead.
fn speed_traffic_attributes<'a>(
    client_ip: &str,
    ip_info: Option<&'a temps_geo::IpAddressInfo>,
    referrer_host: Option<&'a str>,
) -> temps_analytics_events::traffic_settings::TrafficAttributes<'a> {
    temps_analytics_events::traffic_settings::TrafficAttributes {
        referrer_host,
        ip: client_ip.parse().ok(),
        asn_number: ip_info
            .and_then(|info| info.asn_number)
            .and_then(|asn| u32::try_from(asn).ok()),
        country_code: ip_info.and_then(|info| info.country_code.as_deref()),
    }
}

/// Record performance metrics from client
#[utoipa::path(
    tag = "Performance",
    post,
    path = "/_temps/speed",
    request_body = SpeedMetricsPayload,
    params(
        ("x-temps-analytics-key" = Option<String>, Header, description = "Analytics ingest key (ADR-040), `pa_` followed by 64 hex characters. An alternative to Host-based project resolution, for apps Temps does not deploy and which therefore have no route-table entry. When present it takes precedence and the Host header is not consulted for resolution; a key that does not resolve to an active row is a 401, never a fallback to Host. The value is public by design — it ships in client JS — and is write-only: it grants analytics ingest for one project (optionally one environment) and nothing else."),
        ("temps_key" = Option<String>, Query, description = "Query-string fallback for the analytics ingest key, for clients that cannot set custom headers (`navigator.sendBeacon`, used for page-unload events). Consulted only when the `x-temps-analytics-key` header is absent; identical precedence and error semantics.")
    ),
    responses(
        (status = 204, description = "Metrics recorded successfully"),
        (status = 400, description = "Bad request", body = ErrorResponse),
        (status = 404, description = "Host not found in route table", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse),
        (status = 503, description = "The project counts visitors without cookies and this request's visitor could not be derived; nothing was stored and the request can be retried", body = ErrorResponse)
    )
)]
pub async fn record_speed_metrics(
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<temps_core::RequestMetadata>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    IngestJson(payload): IngestJson<SpeedMetricsPayload>,
) -> impl IntoResponse {
    info!("Recording speed metrics from client");

    // Host comes from `RequestMetadata`, which the auth middleware already
    // normalizes by stripping any ":port" suffix. That matches the proxy's
    // route-table keying so `get_route` works correctly even on non-default
    // ports (e.g. the :8080 dev proxy).
    let host = metadata.host.clone();

    // ADR-040 §3. A presented ingest key resolves the scope outright; `Host` is
    // never consulted for resolution in that branch, and an unresolvable key is
    // a 401 rather than a silent fall-through to `Host`.
    let (scope, branch, route_mode) =
        if let Some(key) = extract_analytics_key(&headers, raw_query.as_deref()) {
            let origin = headers
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok());
            match resolve_keyed_ingest_scope(
                state.ingest_key_service.as_ref(),
                state.ingest_rate_limiter.as_ref(),
                &key,
                origin,
            )
            .await
            {
                Ok(resolved) => {
                    info!(
                        "Resolved analytics ingest key {} to project={}, env={:?}, deploy={:?}",
                        resolved.key_id,
                        resolved.project_id,
                        resolved.environment_id,
                        resolved.deployment_id
                    );
                    (
                        MetricScope::from(resolved),
                        IngestBranch::keyed(&headers),
                        None,
                    )
                }
                Err(problem) => return problem.into_response(),
            }
        } else {
            if host.is_empty() {
                error!("Missing Host header");
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "Missing Host header"
                    })),
                )
                    .into_response();
            }

            // Look up project/environment/deployment from route table
            match state.route_table.get_route(&host) {
                Some(route_info) => {
                    let Some(scope) = metric_scope_from_route(&route_info) else {
                        info!(
                            "Dropping performance event for host {} — no associated project",
                            host
                        );
                        return StatusCode::NO_CONTENT.into_response();
                    };

                    info!(
                        "Resolved host {} to project={}, env={:?}, deploy={:?}",
                        host, scope.project_id, scope.environment_id, scope.deployment_id
                    );

                    let route_mode = route_info
                        .project
                        .as_ref()
                        .map(|project| project.analytics_identity_mode);
                    (scope, IngestBranch::HostResolved, route_mode)
                }
                None => {
                    error!("Host {} not found in route table", host);
                    return (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({
                            "error": format!("Host {} not found", host)
                        })),
                    )
                        .into_response();
                }
            }
        };

    // Lookup IP geolocation
    let ip_info = if !metadata.ip_address.is_empty() {
        match state
            .ip_address_service
            .get_or_create_ip(&metadata.ip_address)
            .await
        {
            Ok(ip_info) => Some(ip_info),
            Err(e) => {
                error!(
                    "Failed to lookup IP geolocation for {}: {}",
                    metadata.ip_address, e
                );
                None
            }
        }
    } else {
        None
    };
    let ip_address_id = ip_info.as_ref().map(|info| info.id);

    // The project's traffic filters and the spam list apply to speed samples
    // as to events, so an excluded visit leaves every report. Both are
    // in-memory cache reads; the settings only when the spam list matches.
    let referrer_host = payload
        .referrer
        .as_deref()
        .and_then(temps_analytics::extract_referrer_hostname);
    let referrer_host = referrer_host
        .as_deref()
        .map(temps_analytics_events::traffic_settings::canonical_referrer_host);
    let referrer_host = referrer_host.as_deref();
    let mut excluded = state
        .traffic_filters
        .compiled(scope.project_id)
        .await
        .matching_kind(&speed_traffic_attributes(
            &metadata.ip_address,
            ip_info.as_ref(),
            referrer_host,
        ))
        .is_some()
        || (referrer_host.is_some_and(temps_analytics_events::traffic_settings::is_spam_referrer)
            && state
                .traffic_settings
                .exclude_spam_referrers(scope.project_id)
                .await);

    // Datacenter exclusion is applied when Speed is read; here it only
    // keeps the sample from creating a visitor row. A settings read only for
    // a hosting-provider address (an in-memory cache).
    let datacenter_excluded = ip_info.as_ref().and_then(|info| info.is_hosting_provider)
        == Some(true)
        && state
            .traffic_settings
            .exclude_datacenter_traffic(scope.project_id)
            .await;

    // Extract User-Agent header
    let user_agent = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let (session_id, visitor_id, visitor_budget) = match sample_identity(
        &state,
        scope.project_id,
        route_mode,
        &metadata,
        user_agent.as_deref(),
        payload.session_id.clone(),
        payload.visitor_id.clone(),
        branch,
    )
    .await
    {
        Ok(identity) => identity,
        Err(e) => return identity_unavailable(scope.project_id, &e),
    };

    // An SDK that sends no referrer at all predates the field: follow the
    // session's latest page view of this path, which event ingest matched
    // against the referrer. One in-memory lookup.
    if !excluded && payload.referrer.is_none() {
        if let (Some(session_id), Some(pathname)) =
            (session_id.as_deref(), payload.pathname.as_deref())
        {
            excluded =
                state
                    .referrer_excluded_page_views
                    .contains(scope.project_id, session_id, pathname);
        }
    }

    match state
        .performance_service
        .record_performance_metrics(RecordPerformanceMetricsConfig {
            project_id: scope.project_id,
            environment_id: scope.environment_id,
            deployment_id: scope.deployment_id,
            session_id,
            visitor_id,
            ip_address_id,
            ttfb: payload.ttfb,
            lcp: payload.lcp,
            fid: payload.fid,
            fcp: payload.fcp,
            cls: payload.cls,
            inp: payload.inp,
            pathname: payload.pathname,
            query: payload.query,
            // Still read and stored on the keyed path (ADR-040 §3), where it is
            // data rather than a lookup key — and where it can legitimately be
            // absent, since Temps never served this page.
            host: (!host.is_empty()).then_some(host),
            user_agent,
            screen_width: payload.screen_width,
            screen_height: payload.screen_height,
            viewport_width: payload.viewport_width,
            viewport_height: payload.viewport_height,
            language: payload.language,
            excluded,
            referrer_checked: payload.referrer.is_some(),
            datacenter_excluded,
            visitor_budget,
        })
        .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            error!("Failed to record speed metrics: {:?}", e);
            // The error stays in the log: this route is public, and the
            // database's own message is no business of the browser (#2492).
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "Failed to record speed metrics".to_string(),
                    details: None,
                }),
            )
                .into_response()
        }
    }
}

/// Update late performance metrics
#[utoipa::path(
    tag = "Performance",
    post,
    path = "/_temps/speed/update",
    request_body = UpdateSpeedMetricsPayload,
    params(
        ("x-temps-analytics-key" = Option<String>, Header, description = "Analytics ingest key (ADR-040), `pa_` followed by 64 hex characters. An alternative to Host-based project resolution, for apps Temps does not deploy and which therefore have no route-table entry. When present it takes precedence and the Host header is not consulted for resolution; a key that does not resolve to an active row is a 401, never a fallback to Host. The value is public by design — it ships in client JS — and is write-only: it grants analytics ingest for one project (optionally one environment) and nothing else."),
        ("temps_key" = Option<String>, Query, description = "Query-string fallback for the analytics ingest key, for clients that cannot set custom headers. This endpoint is called via `navigator.sendBeacon` on page unload, so the query form is the only one available there. Consulted only when the `x-temps-analytics-key` header is absent; identical precedence and error semantics.")
    ),
    responses(
        (status = 204, description = "Metrics updated successfully"),
        (status = 400, description = "Bad request", body = ErrorResponse),
        (status = 404, description = "Host not found or metrics not found", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse),
        (status = 503, description = "The project counts visitors without cookies and this request's visitor could not be derived; nothing was stored and the request can be retried", body = ErrorResponse)
    )
)]
pub async fn update_speed_metrics(
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<temps_core::RequestMetadata>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    IngestJson(payload): IngestJson<UpdateSpeedMetricsPayload>,
) -> impl IntoResponse {
    info!("Updating late performance metrics from client");

    // Host comes from `RequestMetadata`, which the auth middleware already
    // normalizes by stripping any ":port" suffix. That matches the proxy's
    // route-table keying so `get_route` works correctly even on non-default
    // ports (e.g. the :8080 dev proxy).
    let host = metadata.host.clone();

    // ADR-040 §3. This route is called via `navigator.sendBeacon`, which cannot
    // set headers — so the `?temps_key=` fallback is the only way a keyed
    // client can authenticate here, and `extract_analytics_key` accepts both.
    let (scope, branch, route_mode) =
        if let Some(key) = extract_analytics_key(&headers, raw_query.as_deref()) {
            let origin = headers
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok());
            match resolve_keyed_ingest_scope(
                state.ingest_key_service.as_ref(),
                state.ingest_rate_limiter.as_ref(),
                &key,
                origin,
            )
            .await
            {
                Ok(resolved) => {
                    info!(
                        "Resolved analytics ingest key {} to project={}, env={:?}, deploy={:?}",
                        resolved.key_id,
                        resolved.project_id,
                        resolved.environment_id,
                        resolved.deployment_id
                    );
                    (
                        MetricScope::from(resolved),
                        IngestBranch::keyed(&headers),
                        None,
                    )
                }
                Err(problem) => return problem.into_response(),
            }
        } else {
            if host.is_empty() {
                error!("Missing Host header");
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "Missing Host header"
                    })),
                )
                    .into_response();
            }

            // Look up project/environment/deployment from route table. The update must
            // resolve to the same scope the original insert used — including when that
            // scope was NULL — so it goes through the same helper.
            match state.route_table.get_route(&host) {
                Some(route_info) => {
                    let Some(scope) = metric_scope_from_route(&route_info) else {
                        info!(
                            "Dropping performance update for host {} — no associated project",
                            host
                        );
                        return StatusCode::NO_CONTENT.into_response();
                    };

                    info!(
                        "Resolved host {} to project={}, env={:?}, deploy={:?}",
                        host, scope.project_id, scope.environment_id, scope.deployment_id
                    );

                    let route_mode = route_info
                        .project
                        .as_ref()
                        .map(|project| project.analytics_identity_mode);
                    (scope, IngestBranch::HostResolved, route_mode)
                }
                None => {
                    error!("Host {} not found in route table", host);
                    return (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({
                            "error": format!("Host {} not found", host)
                        })),
                    )
                        .into_response();
                }
            }
        };

    // On the keyed path there is never a Temps cookie (ADR-040 §3), so
    // identity has to come from the payload — resolving it the same way
    // `record_speed_metrics` does. Without this, both filters below would be
    // `None` and the update would silently land on whichever row is newest
    // for the project/env/deployment scope, i.e. a different visitor's data.
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok());
    // An update creates no visitor row, so it has no budget to charge.
    let (session_id, visitor_id, _) = match sample_identity(
        &state,
        scope.project_id,
        route_mode,
        &metadata,
        user_agent,
        payload.session_id.clone(),
        payload.visitor_id.clone(),
        branch,
    )
    .await
    {
        Ok(identity) => identity,
        Err(e) => return identity_unavailable(scope.project_id, &e),
    };

    if branch.is_keyed() && session_id.is_none() && visitor_id.is_none() {
        error!(
            "Keyed speed-metrics update carries no resolvable identity; refusing to guess a row"
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "No visitorId or sessionId in the request body — required on the keyed ingest path"
            })),
        )
            .into_response();
    }

    match state
        .performance_service
        .update_performance_metrics(UpdatePerformanceMetricsConfig {
            project_id: scope.project_id,
            environment_id: scope.environment_id,
            deployment_id: scope.deployment_id,
            session_id,
            visitor_id,
            cls: payload.cls,
            inp: payload.inp,
        })
        .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        // No sample of this session or visitor: nothing is updated rather
        // than another visitor's newest sample.
        Err(PerformanceError::UnattributableUpdate {
            project_id,
            session_id,
            visitor_id,
        }) => {
            info!(
                project_id,
                ?session_id,
                ?visitor_id,
                "Late speed update matches no sample of its session or visitor; ignored"
            );
            (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: "No speed sample of this session or visitor to update".to_string(),
                    details: None,
                }),
            )
                .into_response()
        }
        Err(e) => {
            error!("Failed to update speed metrics: {:?}", e);
            // The error stays in the log: this route is public, and the
            // database's own message is no business of the browser (#2492).
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "Failed to update speed metrics".to_string(),
                    details: None,
                }),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use temps_authz::Role;
    use temps_core::ProjectAccessChecker;
    use temps_entities::deployments::Model as DeploymentModel;

    fn test_project(id: i32) -> temps_entities::projects::Model {
        let now = chrono::Utc::now();
        temps_entities::projects::Model {
            id,
            name: "test-project".to_string(),
            repo_name: "test-repo".to_string(),
            repo_owner: "test-owner".to_string(),
            directory: String::new(),
            pull_only_root_directory: false,
            main_branch: "main".to_string(),
            preset: temps_entities::preset::Preset::NextJs,
            preset_config: None,
            deployment_config: None,
            created_at: now,
            updated_at: now,
            slug: "test-project".to_string(),
            is_deleted: false,
            deleted_at: None,
            last_deployment: None,
            is_public_repo: false,
            git_url: None,
            git_provider_connection_id: None,
            attack_mode: false,
            shield_mode: "log".to_string(),
            ai_alert_summaries_enabled: None,
            ai_debug_chat_enabled: None,
            ai_write_actions_enabled: false,
            error_source_context_enabled: false,
            vulnerability_scanning_enabled: false,
            error_source_root: None,
            enable_preview_environments: false,
            preview_envs_on_demand: false,
            preview_envs_idle_timeout_seconds: 300,
            preview_envs_wake_timeout_seconds: 30,
            source_type: temps_entities::source_type::SourceType::Git,
            project_type: temps_entities::types::ProjectType::Server,
            allow_alternate_sources: None,
            hosting: Default::default(),
            template_slug: None,
            service_template: None,
            gitlab_webhook_id: None,
            gitlab_webhook_signing_token: None,
            gitea_webhook_signing_token: None,
            github_webhook_id: None,
            github_webhook_signing_token: None,
            bitbucket_webhook_token: None,
            bitbucket_webhook_hook_id: None,
            generic_webhook_token: None,
            cross_project_trace_sharing: true,
            serves_own_temps_api: false,
            ai_api_traffic_summary_enabled: None,
            image_retention_hours: None,
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            cloud_telemetry_fidelity:
                temps_entities::cloud_telemetry_fidelity::CloudTelemetryFidelity::Metered,
            cloud_telemetry_write_mode:
                temps_entities::cloud_telemetry_write_mode::CloudTelemetryWriteMode::Local,
            cloud_analytics_write_mode:
                temps_entities::cloud_analytics_write_mode::CloudAnalyticsWriteMode::Local,
            analytics_identity_mode: Default::default(),
            instantiation_token: None,
            cloud_telemetry_attribute_allowlist: Vec::new(),
            allowed_capabilities: Vec::new(),
            read_only_root_paths: None,
            refuse_root_images: false,
            identical_build_mode: Default::default(),
            identical_build_scope: Default::default(),
        }
    }

    fn test_environment(id: i32, project_id: i32) -> temps_entities::environments::Model {
        let now = chrono::Utc::now();
        temps_entities::environments::Model {
            id,
            name: "production".to_string(),
            slug: "production".to_string(),
            subdomain: "prod".to_string(),
            last_deployment: None,
            host: "app.example.com".to_string(),
            upstreams: Default::default(),
            created_at: now,
            updated_at: now,
            project_id,
            current_deployment_id: None,
            branch: None,
            deleted_at: None,
            deployment_config: None,
            is_preview: false,
            protected: false,
            sleeping: false,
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

    fn test_deployment(id: i32, project_id: i32, environment_id: i32) -> DeploymentModel {
        let now = chrono::Utc::now();
        DeploymentModel {
            id,
            project_id,
            environment_id,
            created_at: now,
            updated_at: now,
            slug: "deploy-1".to_string(),
            state: "ready".to_string(),
            metadata: None,
            deploying_at: None,
            ready_at: None,
            started_at: None,
            finished_at: None,
            context_vars: None,
            branch_ref: None,
            tag_ref: None,
            commit_sha: None,
            commit_message: None,
            commit_author: None,
            commit_json: None,
            cancelled_reason: None,
            static_dir_location: None,
            screenshot_location: None,
            image_name: None,
            deployment_config: None,
            promoted_from_deployment_id: None,
            upload_request_id: None,
            docker_socket_mounted: false,
            runs_as_root: false,
            image_user: None,
            resolved_image: None,
        }
    }

    fn test_route(
        project: Option<temps_entities::projects::Model>,
        environment: Option<temps_entities::environments::Model>,
        deployment: Option<DeploymentModel>,
    ) -> temps_routes::RouteInfo {
        temps_routes::RouteInfo {
            backend: temps_routes::BackendType::StaticDir {
                path: "/tmp".to_string(),
            },
            redirect_to: None,
            status_code: None,
            project: project.map(Arc::new),
            environment: environment.map(Arc::new),
            deployment: deployment.map(Arc::new),
            cert_eligible: false,
        }
    }

    /// Regression test for the silent web-vitals loss fixed alongside ADR-040:
    /// a project whose route has no deployment (nothing deployed right now, or
    /// an app Temps does not deploy at all) used to early-return `204` from
    /// both `/speed` and `/speed/update`, which looks like success to the SDK
    /// while discarding every metric. The scope must resolve with `None`s, not
    /// vanish.
    #[test]
    fn metric_scope_records_project_without_environment_or_deployment() {
        let route = test_route(Some(test_project(7)), None, None);

        let scope = metric_scope_from_route(&route)
            .expect("a project without environment/deployment must still be recorded");

        assert_eq!(
            scope,
            MetricScope {
                project_id: 7,
                environment_id: None,
                deployment_id: None,
            }
        );
    }

    /// An environment that exists but currently has nothing deployed is the
    /// other half of the same bug — `deployment_id` alone must be allowed to
    /// be `None` without losing the environment attribution.
    #[test]
    fn metric_scope_records_environment_without_deployment() {
        let route = test_route(Some(test_project(7)), Some(test_environment(3, 7)), None);

        let scope = metric_scope_from_route(&route)
            .expect("an environment without a deployment must still be recorded");

        assert_eq!(
            scope,
            MetricScope {
                project_id: 7,
                environment_id: Some(3),
                deployment_id: None,
            }
        );
    }

    #[test]
    fn metric_scope_carries_full_attribution_when_deployed() {
        let route = test_route(
            Some(test_project(7)),
            Some(test_environment(3, 7)),
            Some(test_deployment(11, 7, 3)),
        );

        let scope = metric_scope_from_route(&route).expect("fully resolved route must be recorded");

        assert_eq!(
            scope,
            MetricScope {
                project_id: 7,
                environment_id: Some(3),
                deployment_id: Some(11),
            }
        );
    }

    /// The one case that *is* still a drop: `performance_metrics.project_id` is
    /// `NOT NULL` with a real FK, so a sandbox/orphaned route has no value that
    /// could be written.
    #[test]
    fn metric_scope_drops_route_without_project() {
        let route = test_route(None, None, None);

        assert!(metric_scope_from_route(&route).is_none());
    }

    fn test_user_auth(role: Role) -> AuthContext {
        let user = temps_entities::users::Model {
            id: 1,
            name: "Test User".to_string(),
            email: "test@example.com".to_string(),
            password_hash: Some("hashed".to_string()),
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
        AuthContext::new_session(user, role)
    }

    /// A mock [`ProjectAccessChecker`] that returns a fixed outcome, mirroring
    /// `temps_authz::permission_guard::tests::MockChecker`.
    struct MockChecker {
        allow: bool,
    }

    #[async_trait]
    impl ProjectAccessChecker for MockChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(self.allow)
        }
    }

    /// Regression test for the cross-tenant IDOR this crate previously had:
    /// a plain `Role::User` holds `AnalyticsRead` instance-wide, so before
    /// wiring `project_access_guard!` in, this call would have returned `Ok`
    /// for ANY `project_id`, letting a user read another team's performance
    /// data just by passing its `project_id`.
    #[tokio::test]
    async fn require_analytics_read_denies_user_without_project_access() {
        let auth = test_user_auth(Role::User);
        let checker: Option<Arc<dyn temps_core::ProjectAccessChecker>> =
            Some(Arc::new(MockChecker { allow: false }));

        let result = require_analytics_read(&auth, 42, &checker).await;

        let (status, body) = result.expect_err("user without project access must be denied");
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body.0.error, "Project Access Denied");
    }

    #[tokio::test]
    async fn require_analytics_read_allows_user_with_project_access() {
        let auth = test_user_auth(Role::User);
        let checker: Option<Arc<dyn temps_core::ProjectAccessChecker>> =
            Some(Arc::new(MockChecker { allow: true }));

        let result = require_analytics_read(&auth, 42, &checker).await;

        assert!(result.is_ok());
    }

    /// Plain OSS: no `ProjectAccessChecker` registered — must reduce to the
    /// instance-wide permission check only (no-op for the project narrowing).
    #[tokio::test]
    async fn require_analytics_read_no_checker_registered_is_no_op() {
        let auth = test_user_auth(Role::User);

        let result = require_analytics_read(&auth, 42, &None).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn require_analytics_read_admin_bypasses_project_narrowing() {
        let auth = test_user_auth(Role::Admin);
        // Even a deny-everything checker must not block an instance admin.
        let checker: Option<Arc<dyn temps_core::ProjectAccessChecker>> =
            Some(Arc::new(MockChecker { allow: false }));

        let result = require_analytics_read(&auth, 42, &checker).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn require_analytics_read_denies_missing_permission() {
        // A role with no AnalyticsRead permission at all must be denied
        // outright, before the project-access check ever runs.
        let user = temps_entities::users::Model {
            id: 1,
            name: "Restricted User".to_string(),
            email: "restricted@example.com".to_string(),
            password_hash: Some("hashed".to_string()),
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
        let auth = AuthContext::new_session(user, Role::MetricsIngest);

        let result = require_analytics_read(&auth, 42, &None).await;

        let (status, body) = result.expect_err("role without AnalyticsRead must be denied");
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body.0.error, "Insufficient permissions");
    }

    // ── ADR-040: keyed ingest on POST /_temps/speed and /_temps/speed/update ─
    //
    // The no-key regression cases matter most: breaking web-vitals ingest for a
    // Temps-deployed app would be worse than not shipping keyed ingest at all.

    use axum::body::Body;
    use axum::http::Request;
    use axum::middleware;
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter,
    };
    use temps_analytics::ingest_keys::{AnalyticsIngestKeyService, AnalyticsIngestRateLimiter};
    use temps_test_utils::TestDatabase;
    use tower::ServiceExt;

    /// A syntactically valid key that is guaranteed not to exist.
    const UNKNOWN_KEY: &str = "pa_0000000000000000000000000000000000000000000000000000000000000000";

    async fn insert_db_project(
        db: &sea_orm::DatabaseConnection,
    ) -> temps_entities::projects::Model {
        // These tests bind samples by the ids the client sends, which only a
        // persistent project reads; a new project would otherwise start
        // cookieless. The cookieless tests use `insert_cookieless_project`.
        insert_project_with_mode(db, AnalyticsIdentityMode::Persistent).await
    }

    async fn insert_cookieless_project(
        db: &sea_orm::DatabaseConnection,
    ) -> temps_entities::projects::Model {
        insert_project_with_mode(db, AnalyticsIdentityMode::Cookieless).await
    }

    async fn insert_project_with_mode(
        db: &sea_orm::DatabaseConnection,
        mode: AnalyticsIdentityMode,
    ) -> temps_entities::projects::Model {
        temps_entities::projects::ActiveModel {
            analytics_identity_mode: Set(mode),
            name: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("test-project".to_string()),
            source_type: Set(temps_entities::source_type::SourceType::Git),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("Failed to insert test project")
    }

    fn build_state(db: Arc<sea_orm::DatabaseConnection>) -> Arc<AppState> {
        let geoip_service = Arc::new(temps_geo::GeoIpService::Mock(
            temps_geo::MockGeoIpService::new(),
        ));
        Arc::new(AppState {
            performance_service: Arc::new(crate::services::service::PerformanceService::new(
                db.clone(),
                Arc::default(),
            )),
            route_table: Arc::new(temps_routes::CachedPeerTable::new(db.clone())),
            ip_address_service: Arc::new(temps_geo::IpAddressService::new(
                db.clone(),
                geoip_service,
            )),
            project_access_checker: None,
            ingest_key_service: Arc::new(AnalyticsIngestKeyService::new(db.clone())),
            ingest_rate_limiter: Arc::new(AnalyticsIngestRateLimiter::new()),
            traffic_filters: Arc::new(
                temps_analytics_events::traffic_settings::TrafficFilterService::new(db.clone()),
            ),
            traffic_settings: Arc::new(
                temps_analytics_events::traffic_settings::ProjectAnalyticsSettingsService::new(
                    db.clone(),
                ),
            ),
            referrer_excluded_page_views: Arc::new(
                temps_analytics_events::traffic_settings::ReferrerExcludedPageViews::new(),
            ),
            cookieless_identity: Arc::new(temps_analytics::cookieless::CookielessIdentity::new(
                db.clone(),
                Arc::new(
                    temps_core::EncryptionService::new(
                        "0000000000000000000000000000000000000000000000000000000000000000",
                    )
                    .expect("valid test key"),
                ),
            )),
        })
    }

    fn test_request_metadata(headers: &HeaderMap) -> temps_core::RequestMetadata {
        let host = headers
            .get(axum::http::header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        // Tests set the client address with `x-test-client-ip`; the real
        // server derives it from the connection and proxy headers.
        let ip_address = headers
            .get("x-test-client-ip")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        temps_core::RequestMetadata {
            ip_address,
            user_agent: String::new(),
            headers: headers.clone(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: format!("http://{host}"),
            scheme: "http".to_string(),
            host,
            is_secure: false,
        }
    }

    /// The public ingest router with a middleware that fabricates the
    /// `RequestMetadata` the real server injects, deriving `host` from the
    /// request's own `Host` header so tests can exercise both branches.
    fn setup_public_app(state: Arc<AppState>) -> axum::Router {
        let metadata_middleware = middleware::from_fn(
            |mut req: Request<Body>, next: axum::middleware::Next| async move {
                let metadata = test_request_metadata(req.headers());
                req.extensions_mut().insert(metadata);
                next.run(req).await
            },
        );

        let cors = KeyedIngestCors::new(
            state.ingest_key_service.clone(),
            state.ingest_rate_limiter.clone(),
        );
        configure_public_routes(cors)
            .layer(metadata_middleware)
            .with_state(state)
    }

    fn insert_test_route(
        route_table: &temps_routes::CachedPeerTable,
        host: &str,
        project: Option<temps_entities::projects::Model>,
    ) {
        route_table.insert_route_for_test(host, test_route(project, None, None));
    }

    fn speed_payload() -> serde_json::Value {
        serde_json::json!({ "ttfb": 120.0, "lcp": 900.0, "pathname": "/pricing" })
    }

    async fn stored_metrics(
        db: &sea_orm::DatabaseConnection,
    ) -> Vec<temps_entities::performance_metrics::Model> {
        temps_entities::performance_metrics::Entity::find()
            .all(db)
            .await
            .expect("Failed to query performance metrics")
    }

    /// The visitor row event ingest creates on a page view. A late speed
    /// update finds its sample through it; without one it updates nothing.
    async fn insert_visitor(db: &sea_orm::DatabaseConnection, project_id: i32, visitor_id: &str) {
        let now = chrono::Utc::now();
        temps_entities::visitor::ActiveModel {
            visitor_id: Set(visitor_id.to_string()),
            project_id: Set(project_id),
            first_seen: Set(now),
            last_seen: Set(now),
            is_crawler: Set(false),
            has_activity: Set(true),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("inserting the visitor must succeed");
    }

    #[tokio::test]
    async fn speed_samples_from_an_excluded_ip_are_kept_out_of_speed_reports() {
        use temps_analytics_events::traffic_settings::{NewTrafficFilter, TrafficFilterKind};

        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");
        state
            .traffic_filters
            .create(
                project.id,
                NewTrafficFilter {
                    kind: TrafficFilterKind::Ip,
                    value: "203.0.113.0/24".to_string(),
                    note: None,
                },
                None,
            )
            .await
            .expect("creating the IP filter must succeed");

        let app = setup_public_app(state);
        for (client_ip, pathname) in [("203.0.113.9", "/excluded"), ("198.51.100.4", "/counted")] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/_temps/speed")
                        .header("host", "app.not-deployed-by-temps.test")
                        .header("content-type", "application/json")
                        .header("x-temps-analytics-key", &key.public_key)
                        .header("x-test-client-ip", client_ip)
                        .body(Body::from(
                            serde_json::json!({ "ttfb": 120.0, "pathname": pathname }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{client_ip}");
        }

        let metrics = stored_metrics(db.as_ref()).await;
        let excluded = |pathname: &str| {
            metrics
                .iter()
                .find(|m| m.pathname.as_deref() == Some(pathname))
                .map(|m| m.is_crawler)
        };
        assert_eq!(
            excluded("/excluded"),
            Some(true),
            "a sample from an excluded IP is stored but left out of Speed reports"
        );
        assert_eq!(
            excluded("/counted"),
            Some(false),
            "other visitors still count"
        );
        test_db.cleanup().await;
    }

    /// A Speed sample from a hosting-provider address, on a project that
    /// excludes datacenter traffic, creates no visitor row; the same sample
    /// from a home address does.
    #[tokio::test]
    async fn excluded_datacenter_speed_traffic_creates_no_visitor_row() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_cookieless_project(db.as_ref()).await;
        // The address's stored verdict: a hosting provider, classified by
        // the current rules, so the lookup keeps it.
        let now = chrono::Utc::now();
        temps_entities::ip_geolocations::ActiveModel {
            ip_address: Set("203.0.113.50".to_string()),
            country: Set("Testland".to_string()),
            is_eu: Set(false),
            is_hosting_provider: Set(Some(true)),
            hosting_classifier_version: Set(Some(temps_geo::HOSTING_CLASSIFIER_VERSION)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("inserting the hosting-provider address must succeed");
        let state = build_state(db.clone());
        assert!(
            state
                .traffic_settings
                .exclude_datacenter_traffic(project.id)
                .await,
            "datacenter traffic is excluded by default"
        );
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        // A cookieless sample is what creates its visitor's row when the
        // sample arrives first; a datacenter address must not get one.
        let app = setup_public_app(state.clone());
        for client_ip in ["203.0.113.50", "198.51.100.4"] {
            let response = app
                .clone()
                .oneshot(cookieless_speed_request(
                    "/_temps/speed",
                    &key.public_key,
                    client_ip,
                    serde_json::json!({ "ttfb": 120.0, "pathname": "/" }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{client_ip}");
        }

        let home_visitor = state
            .cookieless_identity
            .visitor_id(
                project.id,
                "198.51.100.4",
                "Mozilla/5.0 (cookieless speed test)",
            )
            .await
            .expect("deriving the cookieless visitor must succeed");
        let visitors: Vec<String> = temps_entities::visitor::Entity::find()
            .filter(temps_entities::visitor::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("visitors")
            .into_iter()
            .map(|v| v.visitor_id)
            .collect();
        assert_eq!(visitors, vec![home_visitor]);
        assert_eq!(
            stored_metrics(db.as_ref()).await.len(),
            2,
            "both samples are stored; reports drop the datacenter one at read time"
        );
        test_db.cleanup().await;
    }

    /// On a cookieless project's own host the visitors are created by ingest
    /// alone, so a spike of first visits whose Speed samples arrive before
    /// their page views must not stop at the budget for ids a client can
    /// choose: a sample beyond it would be stored with no visitor and take
    /// no late update.
    #[tokio::test]
    async fn a_cookieless_projects_own_host_links_every_first_sample_of_a_spike() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_cookieless_project(db.as_ref()).await;
        let project_id = project.id;
        let state = build_state(db.clone());
        insert_test_route(&state.route_table, "app.example.test", Some(project));

        let spike = temps_analytics_events::MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE + 5;
        let app = setup_public_app(state.clone());
        for n in 0..spike {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/_temps/speed")
                        .header("host", "app.example.test")
                        .header("content-type", "application/json")
                        .header("user-agent", "Mozilla/5.0 (cookieless speed test)")
                        // Each address is another first visit.
                        .header("x-test-client-ip", format!("198.51.100.{}", n + 1))
                        .body(Body::from(speed_payload().to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "sample {n}");
        }

        let metrics = stored_metrics(db.as_ref()).await;
        assert_eq!(metrics.len(), spike as usize);
        assert_eq!(
            metrics
                .iter()
                .filter(|metric| metric.visitor_id.is_none())
                .count(),
            0,
            "a first sample beyond the client budget was stored without its visitor"
        );
        let visitors = temps_entities::visitor::Entity::find()
            .filter(temps_entities::visitor::Column::ProjectId.eq(project_id))
            .all(db.as_ref())
            .await
            .expect("visitors");
        assert_eq!(visitors.len(), spike as usize);
        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn speed_samples_from_a_filter_hidden_visitor_are_kept_out_of_speed_reports() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let environment = temps_entities::environments::ActiveModel {
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("speed-test".to_string()),
            host: Set("speed-test.example.com".to_string()),
            upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
            project_id: Set(project.id),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test environment");
        // Hidden by a referrer rule (older SDKs send no referrer), by
        // datacenter exclusion (left to the read-time hosting check), and a
        // bot user agent, which this change leaves as it was.
        for (visitor_id, crawler_name) in [
            ("visitor-hidden-by-filter", "rule:referrer"),
            ("visitor-hidden-as-datacenter", "datacenter"),
            ("visitor-flagged-as-a-bot", "Googlebot"),
        ] {
            temps_entities::visitor::ActiveModel {
                visitor_id: Set(visitor_id.to_string()),
                project_id: Set(project.id),
                environment_id: Set(Some(environment.id)),
                first_seen: Set(chrono::Utc::now()),
                last_seen: Set(chrono::Utc::now()),
                is_crawler: Set(true),
                crawler_name: Set(Some(crawler_name.to_string())),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("Failed to insert test visitor");
        }
        let state = build_state(db.clone());
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        let app = setup_public_app(state);
        // Samples from an older SDK, which sends no referrer, and one from a
        // current SDK whose page was opened directly (`referrer: ""`).
        for (visitor_id, pathname, referrer) in [
            ("visitor-hidden-by-filter", "/hidden", None),
            ("visitor-hidden-as-datacenter", "/datacenter", None),
            ("visitor-flagged-as-a-bot", "/bot", None),
            ("visitor-hidden-by-filter", "/came-back-directly", Some("")),
        ] {
            let mut body = serde_json::json!({
                "ttfb": 120.0,
                "pathname": pathname,
                "visitorId": visitor_id,
            });
            if let Some(referrer) = referrer {
                body["referrer"] = serde_json::json!(referrer);
            }
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/_temps/speed")
                        .header("host", "app.not-deployed-by-temps.test")
                        .header("content-type", "application/json")
                        .header("x-temps-analytics-key", &key.public_key)
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{visitor_id}");
        }

        let metrics = stored_metrics(db.as_ref()).await;
        let sample = |pathname: &str| {
            metrics
                .iter()
                .find(|m| m.pathname.as_deref() == Some(pathname))
                .map(|m| (m.visitor_id.is_some(), m.is_crawler))
        };
        assert_eq!(
            sample("/hidden"),
            Some((true, true)),
            "a visitor a filter hid is left out of Speed reports"
        );
        assert_eq!(
            sample("/came-back-directly"),
            Some((true, false)),
            "a sample that carries its referrer is judged by it, not by the \
             visitor's earlier visit, which a page view still in flight may \
             be about to clear"
        );
        assert_eq!(
            sample("/datacenter"),
            Some((true, false)),
            "datacenter exclusion is applied when Speed is read, so turning it \
             off must be able to show the sample again"
        );
        assert_eq!(
            sample("/bot"),
            Some((true, false)),
            "bot-flagged visitors keep today's behaviour"
        );
        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn speed_samples_from_an_excluded_referrer_are_kept_out_of_speed_reports() {
        use temps_analytics_events::traffic_settings::{
            NewTrafficFilter, ProjectAnalyticsSettingsPatch, TrafficFilterKind,
        };

        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");
        state
            .traffic_filters
            .create(
                project.id,
                NewTrafficFilter {
                    kind: TrafficFilterKind::Referrer,
                    value: "excluded-referrer.test".to_string(),
                    note: None,
                },
                None,
            )
            .await
            .expect("creating the referrer filter must succeed");

        let app = setup_public_app(state.clone());
        let send = |pathname: &'static str, referrer: Option<&'static str>| {
            let app = app.clone();
            let key = key.public_key.clone();
            async move {
                // The same returning visitor and session for every sample:
                // only the referrer of the page measured decides.
                let mut body = serde_json::json!({
                    "ttfb": 120.0,
                    "pathname": pathname,
                    "visitorId": "visitor-returning",
                    "sessionId": "session-shared-by-tabs",
                });
                if let Some(referrer) = referrer {
                    body["referrer"] = serde_json::json!(referrer);
                }
                let response = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/_temps/speed")
                            .header("host", "app.not-deployed-by-temps.test")
                            .header("content-type", "application/json")
                            .header("x-temps-analytics-key", &key)
                            .body(Body::from(body.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::NO_CONTENT, "{pathname}");
            }
        };
        send("/rule", Some("https://Excluded-Referrer.test./landing")).await;
        send("/spam", Some("https://www.0-0.fr/")).await;
        send("/search", Some("https://search.example/?q=pricing")).await;
        send("/direct", Some("")).await;

        // Older SDKs send no referrer: their samples follow the session's
        // latest page view of the path, which event ingest matched.
        state
            .referrer_excluded_page_views
            .note_page_view(project.id, "session-shared-by-tabs", "/landing", true)
            .await;
        send("/landing", None).await;
        send("/old-sdk-counted", None).await;
        // A current SDK says which referrer its own page had, so a tab opened
        // directly is counted even when another tab's view was excluded.
        send("/landing", Some("")).await;

        // A project that turned the spam list off counts spam referrers.
        state
            .traffic_settings
            .update(
                project.id,
                ProjectAnalyticsSettingsPatch {
                    exclude_spam_referrers: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("turning the spam list off must succeed");
        send("/spam-allowed", Some("https://www.0-0.fr/")).await;

        let metrics = stored_metrics(db.as_ref()).await;
        let excluded = |pathname: &str| {
            metrics
                .iter()
                .find(|m| m.pathname.as_deref() == Some(pathname))
                .map(|m| m.is_crawler)
        };
        assert_eq!(
            excluded("/rule"),
            Some(true),
            "a referrer rule matches the referrer's host in any case"
        );
        assert_eq!(excluded("/spam"), Some(true), "the spam list applies");
        assert_eq!(
            excluded("/search"),
            Some(false),
            "a page from another referrer in the same session still counts"
        );
        assert_eq!(
            excluded("/direct"),
            Some(false),
            "no referrer, nothing to match"
        );
        let mut landing: Vec<(i32, bool)> = metrics
            .iter()
            .filter(|m| m.pathname.as_deref() == Some("/landing"))
            .map(|m| (m.id, m.is_crawler))
            .collect();
        landing.sort_unstable();
        assert_eq!(
            landing
                .iter()
                .map(|(_, excluded)| *excluded)
                .collect::<Vec<_>>(),
            vec![true, false],
            "an old-SDK sample follows the excluded page view; a current \
             SDK's sample is judged by its own page's referrer"
        );
        assert_eq!(
            excluded("/old-sdk-counted"),
            Some(false),
            "an old-SDK sample of a page view that was counted still counts"
        );
        assert_eq!(
            excluded("/spam-allowed"),
            Some(false),
            "the project's spam-list choice is honoured"
        );
        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_speed_ingest_resolves_the_keys_project_without_the_route_table() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/speed")
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key.public_key)
                    .body(Body::from(speed_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let metrics = stored_metrics(db.as_ref()).await;
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].project_id, project.id);
        assert_eq!(metrics[0].environment_id, None);
        assert_eq!(metrics[0].deployment_id, None);
        assert_eq!(
            metrics[0].host.as_deref(),
            Some("app.not-deployed-by-temps.test")
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_speed_update_accepts_the_query_param_fallback() {
        // `/speed/update` is delivered by `navigator.sendBeacon`, which cannot
        // set headers — the query param is the only usable transport there.
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        // The keyed path never carries a Temps cookie, so `visitorId` in the
        // payload is the only way to bind the update to the row the insert
        // created — see `resolve_client_identity`.
        insert_visitor(db.as_ref(), project.id, "keyed-update-test-visitor").await;
        let mut seed_payload = speed_payload();
        seed_payload["visitorId"] = serde_json::json!("keyed-update-test-visitor");

        // Seed the row the late-metrics call will update.
        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/speed")
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key.public_key)
                    .body(Body::from(seed_payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/_temps/speed/update?temps_key={}", key.public_key))
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "cls": 0.02,
                            "inp": 40.0,
                            "visitorId": "keyed-update-test-visitor",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // The update must land on the row the insert created, matched by the
        // shared client-generated visitorId — not by guessing "most recent row".
        let metrics = stored_metrics(db.as_ref()).await;
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].cls, Some(0.02));
        assert_eq!(metrics[0].inp, Some(40.0));

        test_db.cleanup().await;
    }

    /// Mirrors the fix for the cross-visitor-corruption bug this replaces:
    /// a keyed update with no resolvable identity must be rejected outright
    /// rather than silently landing on "whichever row is newest."
    #[tokio::test]
    async fn keyed_speed_update_without_identity_is_rejected() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/_temps/speed/update?temps_key={}", key.public_key))
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "cls": 0.02, "inp": 40.0 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(stored_metrics(db.as_ref()).await.len(), 0);

        test_db.cleanup().await;
    }

    /// The keyed speed requests the cookieless tests send: one client
    /// (address and browser), a body that also carries ids the server must
    /// ignore for a cookieless project.
    fn cookieless_speed_request(
        uri: &str,
        key: &str,
        client_ip: &str,
        body: serde_json::Value,
    ) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("host", "app.not-deployed-by-temps.test")
            .header("content-type", "application/json")
            .header("user-agent", "Mozilla/5.0 (cookieless speed test)")
            .header("x-temps-analytics-key", key)
            .header("x-test-client-ip", client_ip)
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    /// A cookieless project's page view is recorded under the session event
    /// ingest derives from the request, never under an id the browser sent.
    /// An older SDK's speed sample, which carries no referrer, has to follow
    /// that same session to find the page view's referrer decision.
    #[tokio::test]
    async fn cookieless_old_sdk_sample_follows_its_excluded_page_view() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_cookieless_project(db.as_ref()).await;
        let state = build_state(db.clone());
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        // What event ingest does for the page view: derive the visit from
        // the request and note the referrer exclusion under its session.
        let visit = state
            .cookieless_identity
            .visit(
                project.id,
                "203.0.113.7",
                "Mozilla/5.0 (cookieless speed test)",
            )
            .await
            .expect("deriving the cookieless visit must succeed");
        state
            .referrer_excluded_page_views
            .note_page_view(project.id, &visit.session_id, "/landing", true)
            .await;

        for pathname in ["/landing", "/counted"] {
            let response = setup_public_app(state.clone())
                .oneshot(cookieless_speed_request(
                    "/_temps/speed",
                    &key.public_key,
                    "203.0.113.7",
                    serde_json::json!({
                        "ttfb": 120.0,
                        "pathname": pathname,
                        // A tracker left in persistent mode still sends its
                        // stored ids; a cookieless project ignores them.
                        "visitorId": "browser-stored-visitor",
                        "sessionId": "browser-stored-session",
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{pathname}");
        }

        let metrics = stored_metrics(db.as_ref()).await;
        let excluded = |pathname: &str| {
            metrics
                .iter()
                .find(|m| m.pathname.as_deref() == Some(pathname))
                .map(|m| m.is_crawler)
        };
        assert_eq!(
            excluded("/landing"),
            Some(true),
            "the sample follows the page view excluded under the derived session"
        );
        assert_eq!(
            excluded("/counted"),
            Some(false),
            "a page view nobody excluded still counts"
        );
        test_db.cleanup().await;
    }

    /// Two cookieless visitors measure different pages; the first one's late
    /// CLS/INP arrives after the second one's sample. It must land on the
    /// first visitor's own sample, found by the visitor derived from the
    /// request, and a client that cannot be told apart updates nothing.
    #[tokio::test]
    async fn cookieless_late_update_lands_on_its_own_visitors_sample() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_cookieless_project(db.as_ref()).await;
        let state = build_state(db.clone());
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        // Event ingest creates each visitor's row on its page view.
        for client_ip in ["203.0.113.10", "203.0.113.20"] {
            let visitor_id = state
                .cookieless_identity
                .visitor_id(project.id, client_ip, "Mozilla/5.0 (cookieless speed test)")
                .await
                .expect("deriving the cookieless visitor must succeed");
            insert_visitor(db.as_ref(), project.id, &visitor_id).await;
        }

        for (client_ip, pathname) in [("203.0.113.10", "/page-a"), ("203.0.113.20", "/page-b")] {
            let response = setup_public_app(state.clone())
                .oneshot(cookieless_speed_request(
                    "/_temps/speed",
                    &key.public_key,
                    client_ip,
                    serde_json::json!({ "ttfb": 120.0, "pathname": pathname }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{pathname}");
        }

        let response = setup_public_app(state.clone())
            .oneshot(cookieless_speed_request(
                "/_temps/speed/update",
                &key.public_key,
                "203.0.113.10",
                serde_json::json!({
                    "cls": 0.31,
                    "inp": 480.0,
                    // Ignored for a cookieless project, as on event ingest.
                    "visitorId": "browser-stored-visitor",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // A third client with no visitor row: nothing identifies a sample.
        let response = setup_public_app(state.clone())
            .oneshot(cookieless_speed_request(
                "/_temps/speed/update",
                &key.public_key,
                "203.0.113.30",
                serde_json::json!({ "cls": 0.9, "inp": 2000.0, "visitorId": "anything" }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let metrics = stored_metrics(db.as_ref()).await;
        let late = |pathname: &str| {
            metrics
                .iter()
                .find(|m| m.pathname.as_deref() == Some(pathname))
                .map(|m| (m.cls, m.inp))
        };
        assert_eq!(
            late("/page-a"),
            Some((Some(0.31), Some(480.0))),
            "the late update lands on its own visitor's sample"
        );
        assert_eq!(
            late("/page-b"),
            Some((None, None)),
            "the newer sample of another visitor is untouched"
        );
        test_db.cleanup().await;
    }

    /// A first page's sample can be stored before the page view's ingest
    /// creates the visitor row, leaving its foreign keys NULL. The late
    /// CLS/INP update, sent once that row exists, still lands on it instead
    /// of failing; a later sample of the visitor's next page, stored with its
    /// row, then takes the following update.
    #[tokio::test]
    async fn cookieless_late_update_finds_a_sample_stored_before_its_page_view() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_cookieless_project(db.as_ref()).await;
        let state = build_state(db.clone());
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");
        let client_ip = "203.0.113.40";
        // The sample and its late update reach different servers (or one
        // that restarted in between): nothing may be kept in memory.
        let recording = state.clone();
        let updating = build_state(db.clone());
        let send = |uri: &'static str, body: serde_json::Value| {
            let state = if uri == "/_temps/speed" {
                recording.clone()
            } else {
                updating.clone()
            };
            setup_public_app(state).oneshot(cookieless_speed_request(
                uri,
                &key.public_key,
                client_ip,
                body,
            ))
        };

        // The sample wins the race: no visitor row exists yet. It creates a
        // placeholder (no attribution, no activity yet) that the page view's
        // ingest completes, and is linked to it.
        let response = send(
            "/_temps/speed",
            serde_json::json!({ "ttfb": 120.0, "pathname": "/first-page" }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let visitor_id = state
            .cookieless_identity
            .visitor_id(project.id, client_ip, "Mozilla/5.0 (cookieless speed test)")
            .await
            .expect("deriving the cookieless visitor must succeed");
        let placeholder = temps_entities::visitor::Entity::find()
            .filter(temps_entities::visitor::Column::VisitorId.eq(&visitor_id))
            .filter(temps_entities::visitor::Column::ProjectId.eq(project.id))
            .one(db.as_ref())
            .await
            .expect("visitor lookup")
            .expect("the sample created its visitor's row");
        assert!(!placeholder.has_activity, "{placeholder:?}");
        assert_eq!(placeholder.first_channel, None, "{placeholder:?}");
        assert_eq!(
            stored_metrics(db.as_ref()).await[0].visitor_id,
            Some(placeholder.id)
        );

        let response = send(
            "/_temps/speed/update",
            serde_json::json!({ "cls": 0.12, "inp": 210.0 }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // The next page's sample is stored with the visitor row.
        let response = send(
            "/_temps/speed",
            serde_json::json!({ "ttfb": 90.0, "pathname": "/second-page" }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = send(
            "/_temps/speed/update",
            serde_json::json!({ "cls": 0.02, "inp": 40.0 }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let metrics = stored_metrics(db.as_ref()).await;
        let late = |pathname: &str| {
            metrics
                .iter()
                .find(|m| m.pathname.as_deref() == Some(pathname))
                .map(|m| (m.cls, m.inp))
        };
        assert_eq!(
            late("/first-page"),
            Some((Some(0.12), Some(210.0))),
            "another server's late update finds the sample stored before the page view"
        );
        assert_eq!(
            late("/second-page"),
            Some((Some(0.02), Some(40.0))),
            "the newest sample takes the next update"
        );
        test_db.cleanup().await;
    }

    /// A returning visitor starts a new session whose row is not saved yet.
    /// Its page's late update keeps to that session: it lands on that page's
    /// sample, from any server, and an update of a session with no sample is
    /// refused instead of overwriting the previous session's CLS/INP.
    #[tokio::test]
    async fn a_late_update_of_an_unsaved_session_never_lands_on_an_earlier_one() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");
        let visitor = "returning-visitor";
        insert_visitor(db.as_ref(), project.id, visitor).await;
        db.execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO request_sessions (session_id, started_at, last_accessed_at, data) \
             VALUES ('earlier-session', now(), now(), '{}')",
            [],
        ))
        .await
        .expect("earlier session row");
        let request = |uri: String, body: serde_json::Value| {
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", "app.not-deployed-by-temps.test")
                .header("content-type", "application/json")
                .header("x-temps-analytics-key", &key.public_key)
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let send = |state: Arc<AppState>, uri: &str, body: serde_json::Value| {
            setup_public_app(state).oneshot(request(uri.to_string(), body))
        };

        for (session, pathname) in [("earlier-session", "/earlier"), ("new-session", "/new")] {
            let response = send(
                state.clone(),
                "/_temps/speed",
                serde_json::json!({
                    "ttfb": 100.0,
                    "pathname": pathname,
                    "visitorId": visitor,
                    "sessionId": session,
                }),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{pathname}");
        }

        // A session with no sample (its page's sample never arrived).
        let response = send(
            state.clone(),
            "/_temps/speed/update",
            serde_json::json!({
                "cls": 0.9,
                "inp": 2000.0,
                "visitorId": visitor,
                "sessionId": "session-without-sample",
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // The new session's update, through another server.
        let response = send(
            build_state(db.clone()),
            "/_temps/speed/update",
            serde_json::json!({
                "cls": 0.15,
                "inp": 300.0,
                "visitorId": visitor,
                "sessionId": "new-session",
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let metrics = stored_metrics(db.as_ref()).await;
        let late = |pathname: &str| {
            metrics
                .iter()
                .find(|m| m.pathname.as_deref() == Some(pathname))
                .map(|m| (m.cls, m.inp))
        };
        assert_eq!(late("/earlier"), Some((None, None)), "untouched");
        assert_eq!(late("/new"), Some((Some(0.15), Some(300.0))));
        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn invalid_speed_key_returns_401_and_never_falls_back_to_host() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());
        // The Host *would* resolve — a typo'd key must not silently use it.
        insert_test_route(&state.route_table, "app.example.test", Some(project));

        for uri in ["/_temps/speed", "/_temps/speed/update"] {
            let response = setup_public_app(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("host", "app.example.test")
                        .header("content-type", "application/json")
                        .header("x-temps-analytics-key", UNKNOWN_KEY)
                        .body(Body::from(speed_payload().to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }

        assert!(
            stored_metrics(db.as_ref()).await.is_empty(),
            "a rejected key must not fall through to Host-based resolution"
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn scoped_speed_key_enforces_the_origin_allowlist() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());

        let key = state
            .ingest_key_service
            .create(
                project.id,
                None,
                None,
                Some(vec!["https://app.example.com".to_string()]),
                None,
                None,
            )
            .await
            .expect("minting an ingest key must succeed");

        let post = |origin: Option<&'static str>| {
            let app = setup_public_app(state.clone());
            let public_key = key.public_key.clone();
            async move {
                let mut builder = Request::builder()
                    .method("POST")
                    .uri("/_temps/speed")
                    .header("host", "app.example.com")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", public_key);
                if let Some(origin) = origin {
                    builder = builder.header("origin", origin);
                }
                app.oneshot(
                    builder
                        .body(Body::from(speed_payload().to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }
        };

        assert_eq!(post(None).await, StatusCode::FORBIDDEN);
        assert_eq!(
            post(Some("https://evil.example.com")).await,
            StatusCode::FORBIDDEN
        );
        assert!(stored_metrics(db.as_ref()).await.is_empty());

        assert_eq!(
            post(Some("https://app.example.com")).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(stored_metrics(db.as_ref()).await.len(), 1);

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn speed_key_over_its_rate_limit_returns_429() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, Some(1), None)
            .await
            .expect("minting an ingest key must succeed");

        let post = || {
            let app = setup_public_app(state.clone());
            let public_key = key.public_key.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/_temps/speed")
                        .header("host", "app.example.com")
                        .header("content-type", "application/json")
                        .header("x-temps-analytics-key", public_key)
                        .body(Body::from(speed_payload().to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }
        };

        assert_eq!(post().await, StatusCode::NO_CONTENT);
        assert_eq!(post().await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(stored_metrics(db.as_ref()).await.len(), 1);

        test_db.cleanup().await;
    }

    /// Regression: no key at all resolves from Host exactly as before.
    #[tokio::test]
    async fn no_key_still_resolves_the_speed_scope_from_host() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());
        insert_test_route(
            &state.route_table,
            "app.example.test",
            Some(project.clone()),
        );

        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/speed")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    .body(Body::from(speed_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let metrics = stored_metrics(db.as_ref()).await;
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].project_id, project.id);
        assert_eq!(metrics[0].host.as_deref(), Some("app.example.test"));

        test_db.cleanup().await;
    }

    /// Regression: the no-key rejection shapes on both routes are unchanged —
    /// empty Host is 400, unknown host is 404, orphan route is a silent 204.
    #[tokio::test]
    async fn no_key_speed_rejection_shapes_are_unchanged() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let state = build_state(db.clone());
        insert_test_route(&state.route_table, "orphan.example.test", None);

        for uri in ["/_temps/speed", "/_temps/speed/update"] {
            for (host, expected) in [
                ("", StatusCode::BAD_REQUEST),
                ("unknown.example.test", StatusCode::NOT_FOUND),
                ("orphan.example.test", StatusCode::NO_CONTENT),
            ] {
                let response = setup_public_app(state.clone())
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header("host", host)
                            .header("content-type", "application/json")
                            .body(Body::from(speed_payload().to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();

                assert_eq!(response.status(), expected, "{uri} with host {host:?}");
            }
        }

        assert!(stored_metrics(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn public_speed_routes_answer_cors_preflight_without_credentials() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let state = build_state(db.clone());

        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/_temps/speed")
                    .header("host", "app.example.com")
                    .header("origin", "https://app.example.com")
                    .header("access-control-request-method", "POST")
                    .header("access-control-request-headers", "x-temps-analytics-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(response.status().is_success(), "{}", response.status());
        let headers = response.headers();
        assert_eq!(
            headers
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        assert!(
            headers.get("access-control-allow-credentials").is_none(),
            "wildcard-origin ingest must never be credentialed"
        );

        test_db.cleanup().await;
    }

    /// A browser SDK must be able to *read* `Retry-After` off a cross-origin
    /// `429`. It is not one of the CORS-safelisted response headers, so unless
    /// the ingest CORS layer names it explicitly, `response.headers.get(
    /// 'retry-after')` is `null` in the page even though the header is on the
    /// wire — and the SDK is back to guessing a backoff.
    #[tokio::test]
    async fn public_ingest_cors_exposes_retry_after() {
        let app = axum::Router::new()
            .route(
                "/_temps/speed",
                axum::routing::post(|| async { axum::http::StatusCode::TOO_MANY_REQUESTS }),
            )
            .layer(wildcard_ingest_cors());

        let response = tower::ServiceExt::oneshot(
            app,
            axum::http::Request::builder()
                .method("POST")
                .uri("/_temps/speed")
                .header(header::ORIGIN, "https://app.example.com")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

        let exposed = response
            .headers()
            .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();

        assert!(
            exposed
                .split(',')
                .map(str::trim)
                .any(|name| name == "retry-after"),
            "Retry-After must be in access-control-expose-headers, got {exposed:?}"
        );
    }
    /// gotempsh/temps#1416: the SDK beacons late Web Vitals as `text/plain`
    /// so the browser sends them cross-origin without a preflight. Both
    /// `/speed` and `/speed/update` must accept it on the keyed path, store
    /// the same data a JSON body would, and grant the site's origin
    /// credentialed CORS.
    #[tokio::test]
    async fn keyed_speed_beacons_accept_text_plain() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());
        let site = "https://shop.example.com";

        let key = state
            .ingest_key_service
            .create(
                project.id,
                None,
                None,
                Some(vec![site.to_string()]),
                None,
                None,
            )
            .await
            .expect("minting an ingest key must succeed");

        let beacon = |path: &str, body: serde_json::Value| {
            Request::builder()
                .method("POST")
                .uri(format!("{path}?temps_key={}", key.public_key))
                .header("host", "analytics.temps.test")
                .header("origin", site)
                .header("sec-fetch-site", "cross-site")
                .header("content-type", "text/plain;charset=UTF-8")
                .body(Body::from(body.to_string()))
                .unwrap()
        };

        insert_visitor(db.as_ref(), project.id, "text-plain-speed-visitor").await;
        let mut seed_payload = speed_payload();
        seed_payload["visitorId"] = serde_json::json!("text-plain-speed-visitor");
        let response = setup_public_app(state.clone())
            .oneshot(beacon("/_temps/speed", seed_payload))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-origin")
                .and_then(|value| value.to_str().ok()),
            Some(site)
        );
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-credentials")
                .and_then(|value| value.to_str().ok()),
            Some("true")
        );

        let response = setup_public_app(state.clone())
            .oneshot(beacon(
                "/_temps/speed/update",
                serde_json::json!({
                    "cls": 0.03,
                    "inp": 55.0,
                    "visitorId": "text-plain-speed-visitor",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let metrics = stored_metrics(db.as_ref()).await;
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].cls, Some(0.03));
        assert_eq!(metrics[0].inp, Some(55.0));

        // A malformed text/plain body is a clear 4xx and writes nothing.
        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/_temps/speed?temps_key={}", key.public_key))
                    .header("host", "analytics.temps.test")
                    .header("origin", site)
                    .header("content-type", "text/plain")
                    .body(Body::from("lcp=1200"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(stored_metrics(db.as_ref()).await.len(), 1);

        // Without a key, text/plain stays unsupported, exactly as before.
        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/speed")
                    .header("host", "analytics.temps.test")
                    .header("content-type", "text/plain")
                    .body(Body::from(speed_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        test_db.cleanup().await;
    }
    async fn post_speed(app: axum::Router, body: String) -> (StatusCode, String) {
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/speed")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// #2492: PostgreSQL cannot store a NUL. A sample carrying one is refused
    /// with a 400 naming the field, before anything is written.
    #[tokio::test]
    async fn a_nul_in_a_speed_sample_is_a_400_naming_the_field() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());
        insert_test_route(&state.route_table, "app.example.test", Some(project));

        let (status, body) = post_speed(
            setup_public_app(state),
            r#"{"ttfb":1,"pathname":"/a\u0000b","query":""}"#.to_string(),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let problem: serde_json::Value = serde_json::from_str(&body).expect("Problem Details");
        assert_eq!(problem["field"], "pathname");
        assert!(stored_metrics(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    /// #2492: a failed insert answers 500 without the database's message,
    /// which stays in the server log.
    #[tokio::test]
    async fn a_failed_speed_insert_does_not_return_the_database_error() {
        use sea_orm::ConnectionTrait;

        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        let state = build_state(db.clone());
        insert_test_route(&state.route_table, "app.example.test", Some(project));
        // Make the insert fail: the test's own isolated schema.
        db.execute_unprepared("DROP TABLE performance_metrics CASCADE")
            .await
            .expect("drop table");

        let (status, body) = post_speed(setup_public_app(state), speed_payload().to_string()).await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let lowered = body.to_ascii_lowercase();
        for leaked in ["performance_metrics", "database", "relation", "query"] {
            assert!(
                !lowered.contains(leaked),
                "500 body leaks {leaked:?}: {body}"
            );
        }

        test_db.cleanup().await;
    }
}

#[cfg(test)]
mod query_tests {
    use super::*;
    use axum::http::Uri;

    fn grouped(query: &str) -> GroupedPageMetricsQuery {
        let uri: Uri = format!("/performance/page-metrics?{query}")
            .parse()
            .unwrap();
        Query::<GroupedPageMetricsQuery>::try_from_uri(&uri)
            .map(|Query(q)| q)
            .unwrap_or_else(|e| panic!("query {query:?} failed to parse: {e}"))
    }

    const RANGE: &str =
        "start_date=2026-10-01T00:00:00Z&end_date=2026-10-08T00:00:00Z&project_id=5";

    #[test]
    fn grouped_query_reads_filter_path_alongside_typed_fields() {
        let q = grouped(&format!(
            "{RANGE}&environment_id=3&include_bots=true&group_by=operating_system&filter_path=%2Fpricing"
        ));
        assert_eq!(q.project_id, 5);
        assert_eq!(q.environment_id, Some(3));
        assert_eq!(q.include_bots, Some(true));
        assert_eq!(q.group_by, "operating_system");
        assert_eq!(q.segment.filter_path.as_deref(), Some("/pricing"));
    }

    #[test]
    fn grouped_query_accepts_path_alias() {
        let q = grouped(&format!(
            "{RANGE}&group_by=country&path=%2Fdocs%2Fquickstart"
        ));
        assert_eq!(q.segment.filter_path.as_deref(), Some("/docs/quickstart"));
    }

    #[test]
    fn grouped_query_without_path_filter_is_unfiltered() {
        let q = grouped(&format!("{RANGE}&group_by=path"));
        assert_eq!(q.segment.filter_path, None);
    }

    #[test]
    fn metrics_query_accepts_path_alias() {
        let uri: Uri = format!("/performance/metrics?{RANGE}&path=%2Fpricing")
            .parse()
            .unwrap();
        let Query(q) = Query::<PerformanceMetricsQuery>::try_from_uri(&uri).unwrap();
        assert_eq!(q.segment.filter_path.as_deref(), Some("/pricing"));
    }

    /// A cookieless project whose visitor cannot be derived answers 503
    /// (`identity_unavailable`); the contract, and the clients generated
    /// from it, must list it for both Speed ingest endpoints.
    #[test]
    fn speed_ingest_endpoints_declare_the_identity_unavailable_503() {
        use utoipa::OpenApi;

        let doc = PerformanceApiDoc::openapi();
        for path in ["/_temps/speed", "/_temps/speed/update"] {
            let item = doc
                .paths
                .paths
                .get(path)
                .unwrap_or_else(|| panic!("{path} is documented"));
            let post = item
                .post
                .as_ref()
                .unwrap_or_else(|| panic!("{path} documents POST"));
            assert!(
                post.responses.responses.contains_key("503"),
                "{path} lists the 503 it returns when the visitor cannot be derived"
            );
        }
    }
}
