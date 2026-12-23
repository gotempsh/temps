// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::services::{
    queries::{
        ActiveVisitorsSpec, AggregatedBucketsSpec, AnalyticsScope, DashboardProjectsSpec,
        EventTypeBreakdownSpec, EventsCountSpec, EventsTimelineSpec, HasEventsSpec,
        HourlyVisitsSpec, PropertyBreakdownSpec, PropertyTimelineSpec, SessionEventsSpec,
        TimeRange, UniqueCountsSpec,
    },
    AnalyticsEvents, AnalyticsEventsService,
};
use crate::types::{
    ActiveVisitorsQuery, ActiveVisitorsResponse, AggregatedBucketsResponse, AggregationLevel,
    AnalyticsSessionEventsResponse, ConsoleEventPayload, EventCount, EventMetricsPayload,
    EventTimeline, EventTimelineQuery, EventTypeBreakdown, EventTypeBreakdownQuery,
    EventsCountQuery, HasEventsQuery, HasEventsResponse, HourlyVisitsQuery, PropertyBreakdownQuery,
    PropertyBreakdownResponse, PropertyColumn, PropertyTimelineQuery, PropertyTimelineResponse,
    SessionEventsQuery, UniqueCountsQuery, UniqueCountsResponse,
};
use axum::Extension;
use axum::{
    extract::{Path, Query, RawQuery, State},
    http::{
        header::{self, HeaderMap},
        StatusCode,
    },
    response::{IntoResponse, Json},
    routing::{get, post},
    Router,
};
use std::sync::Arc;
use temps_analytics::ingest_keys::{
    extract_analytics_key, keyed_ingest_cors, resolve_client_identity, resolve_keyed_ingest_scope,
    stamp_retry_after_on_rate_limited, wildcard_ingest_cors, AnalyticsIngestKeyService,
    AnalyticsIngestRateLimiter, IngestBranch, IngestJson, KeyedIngestCors,
};
use temps_authz::{
    deny_deployment_token, permission_guard, project_access_guard, project_scope_guard, RequireAuth,
};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_routes::CachedPeerTable;
use tracing::error;

pub struct AppState {
    /// Read-side: queries dispatched through the trait so the storage backend
    /// can swap (TimescaleDB today, ClickHouse later) without handler edits.
    pub events_service: Arc<dyn AnalyticsEvents>,
    /// Write-side: stays a concrete service. Writes don't pick a backend at the
    /// query level; they go to PG and fan out to CH via the outbox in Phase 2.
    pub events_writer: Arc<AnalyticsEventsService>,
    pub route_table: Arc<CachedPeerTable>,
    pub ip_address_service: Arc<temps_geo::IpAddressService>,
    pub cookie_crypto: Arc<temps_core::CookieCrypto>,
    pub telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
    /// Optional checker for team-based project access (human sessions only).
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    /// ADR-040: resolves an `X-Temps-Analytics-Key` / `?temps_key=` credential
    /// to a project scope for apps Temps does not deploy, where the route table
    /// has no entry to match `Host` against.
    pub ingest_key_service: Arc<AnalyticsIngestKeyService>,
    /// Per-key sliding-window limiter for the keyed ingest path.
    pub ingest_rate_limiter: Arc<AnalyticsIngestRateLimiter>,
    /// Lock-free per-project limiter for the Host-resolved ingest path, which
    /// is the per-event hot path for every deployed site.
    pub host_ingest_rate_limiter: Arc<super::HostIngestRateLimiter>,
    /// ADR 109 D3: visitor and session ids of cookieless projects, shared
    /// with the identity settings endpoint so a mode change applies at once.
    pub cookieless_identity: Arc<temps_analytics::cookieless::CookielessIdentity>,
    /// ADR 109 D4: identify from the browser.
    pub visitor_identity: Arc<temps_analytics::visitor_identity::VisitorIdentityService>,
    /// Visitor-changing browser identify calls per project per minute.
    pub browser_identify_budget: Arc<temps_analytics::visitor_audit::EnrichWriteBudget>,
}

/// Per-project ceiling applied to the Host-resolved (keyless) ingest branch
/// of `POST /_temps/event`.
///
/// The keyed branch is limited per ingest key (default
/// [`temps_analytics::ingest_keys::DEFAULT_RATE_LIMIT_PER_MINUTE`] = 600/min,
/// operator-configurable on the key row). The Host-resolved branch has no key
/// row to carry a limit, and is just as unauthenticated: anyone can set `Host`
/// to a tracked project's hostname. It is limited per project by the
/// lock-free [`super::HostIngestRateLimiter`] (this branch is the per-event
/// hot path, so it must not take the keyed limiter's mutex), with a
/// deliberately higher ceiling (100 events/s sustained) so a
/// busy deployed site — pageviews plus periodic heartbeats from every open tab
/// — is not throttled, while a flood is still bounded to a fixed DB write rate
/// per project. Cardinality is bounded by the number of projects.
pub const HOST_RESOLVED_INGEST_RATE_LIMIT_PER_MINUTE: u32 = 6_000;

/// Request-body cap for `POST /_temps/event`.
///
/// One analytics event is a page path/query, title, referrer, a few numeric
/// dimensions and a small `event_data` object — typically well under 2 KiB.
/// 64 KiB matches the browser ceiling for the transports the SDK uses for
/// page-unload events (`navigator.sendBeacon` and `fetch(.., {keepalive})`
/// both cap in-flight bodies at 64 KiB), so no SDK-originated event can exceed
/// it, while an unauthenticated caller can no longer push axum's 2 MiB default
/// per request. Session replay (4 MiB) and Sentry envelopes (2 MiB) carry
/// genuinely larger payloads and keep their own caps.
pub const EVENT_INGEST_BODY_LIMIT: usize = 64 * 1024;

/// Get event counts with filtering
#[utoipa::path(
    get,
    path = "/projects/{project_id}/events",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("start_date" = String, Query, description = "Start date for filtering events"),
        ("end_date" = String, Query, description = "End date for filtering events"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("limit" = Option<i32>, Query, description = "Maximum number of events to return (default: 20, max: 100)"),
        ("custom_events_only" = Option<bool>, Query, description = "Only return custom events, excluding system events like page_view, page_leave, heartbeat (default: true)"),
        ("aggregation_level" = Option<String>, Query, description = "Aggregation level: events, sessions, or visitors (default: events)")
    ),
    responses(
        (status = 200, description = "Successfully retrieved event counts", body = Vec<EventCount>),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_events_count(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<EventsCountQuery>,
) -> Result<Json<Vec<EventCount>>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let spec = EventsCountSpec::new(
        TimeRange {
            start: query.start_date.into(),
            end: query.end_date.into(),
        },
        AnalyticsScope::project(project_id).with_environment(query.environment_id),
        query.aggregation_level,
        query.limit,
        query.custom_events_only,
    );
    let events = state
        .events_service
        .query_events_count(spec)
        .await
        .map_err(|e| {
            error!("Failed to get event counts: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get event counts")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(events))
}

/// Get events for a specific session
#[utoipa::path(
    get,
    path = "/sessions/{session_id}/events",
    params(
        ("session_id" = String, Path, description = "Session ID"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID")
    ),
    responses(
        (status = 200, description = "Successfully retrieved session events", body = AnalyticsSessionEventsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Session not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_session_events(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(query): Query<SessionEventsQuery>,
) -> Result<Json<AnalyticsSessionEventsResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, query.project_id);
    project_access_guard!(auth, query.project_id, state.project_access_checker);

    let spec = SessionEventsSpec {
        session_id: session_id.clone(),
        scope: AnalyticsScope::project(query.project_id).with_environment(query.environment_id),
    };
    let events_response = state
        .events_service
        .query_session_events(spec)
        .await
        .map_err(|e| {
            error!("Failed to get session events: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get session events")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    match events_response {
        Some(events) => Ok(Json(events)),
        None => Err(ErrorBuilder::new(StatusCode::NOT_FOUND)
            .title("Session not found")
            .detail(format!("No events found for session: {}", session_id))
            .build()),
    }
}

/// Check if project has any analytics events
#[utoipa::path(
    get,
    path = "/projects/{project_id}/has-events",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
    ),
    responses(
        (status = 200, description = "Successfully checked for events", body = HasEventsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn has_analytics_events(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
) -> Result<Json<HasEventsResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let spec = HasEventsSpec {
        scope: AnalyticsScope::project(project_id),
    };
    let has_events = state
        .events_service
        .query_has_events(spec)
        .await
        .map_err(|e| {
            error!("Failed to check for events: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to check for events")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(HasEventsResponse { has_events }))
}

/// Get event type breakdown
#[utoipa::path(
    get,
    path = "/projects/{project_id}/events/breakdown",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("start_date" = String, Query, description = "Start date for filtering events"),
        ("end_date" = String, Query, description = "End date for filtering events"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("aggregation_level" = Option<String>, Query, description = "Aggregation level: events, sessions, or visitors (default: events)")
    ),
    responses(
        (status = 200, description = "Successfully retrieved event type breakdown", body = Vec<EventTypeBreakdown>),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_event_type_breakdown(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<EventTypeBreakdownQuery>,
) -> Result<Json<Vec<EventTypeBreakdown>>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let spec = EventTypeBreakdownSpec {
        range: TimeRange {
            start: query.start_date.into(),
            end: query.end_date.into(),
        },
        scope: AnalyticsScope::project(project_id).with_environment(query.environment_id),
        aggregation_level: query.aggregation_level,
    };
    let breakdown = state
        .events_service
        .query_event_type_breakdown(spec)
        .await
        .map_err(|e| {
            error!("Failed to get event type breakdown: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get event type breakdown")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(breakdown))
}

/// Get events timeline
#[utoipa::path(
    get,
    path = "/projects/{project_id}/events/timeline",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("start_date" = String, Query, description = "Start date for filtering events"),
        ("end_date" = String, Query, description = "End date for filtering events"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("event_name" = Option<String>, Query, description = "Filter by specific event name"),
        ("bucket_size" = Option<String>, Query, description = "Bucket size: hour, day, or week (auto-detected if not specified)"),
        ("aggregation_level" = Option<String>, Query, description = "Aggregation level: events, sessions, or visitors (default: events)")
    ),
    responses(
        (status = 200, description = "Successfully retrieved events timeline", body = Vec<EventTimeline>),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_events_timeline(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<EventTimelineQuery>,
) -> Result<Json<Vec<EventTimeline>>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let spec = EventsTimelineSpec {
        range: TimeRange {
            start: query.start_date.into(),
            end: query.end_date.into(),
        },
        scope: AnalyticsScope::project(project_id).with_environment(query.environment_id),
        aggregation_level: query.aggregation_level,
        event_name: query.event_name,
        bucket_size: query.bucket_size,
    };
    let timeline = state
        .events_service
        .query_events_timeline(spec)
        .await
        .map_err(|e| {
            error!("Failed to get events timeline: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get events timeline")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(timeline))
}

/// Get active visitors count
#[utoipa::path(
    get,
    path = "/projects/{project_id}/active-visitors",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("deployment_id" = Option<i32>, Query, description = "Filter by deployment ID")
    ),
    responses(
        (status = 200, description = "Successfully retrieved active visitors count", body = ActiveVisitorsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_active_visitors(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<ActiveVisitorsQuery>,
) -> Result<Json<ActiveVisitorsResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let spec = ActiveVisitorsSpec {
        scope: AnalyticsScope::project(project_id)
            .with_environment(query.environment_id)
            .with_deployment(query.deployment_id),
    };
    let active_count = state
        .events_service
        .query_active_visitors(spec)
        .await
        .map_err(|e| {
            error!("Failed to get active visitors: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get active visitors")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(ActiveVisitorsResponse {
        active_visitors: active_count,
        window_minutes: 5,
    }))
}

/// Get hourly visits
#[utoipa::path(
    get,
    path = "/projects/{project_id}/hourly-visits",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("start_date" = String, Query, description = "Start date for filtering visits"),
        ("end_date" = String, Query, description = "End date for filtering visits"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("aggregation_level" = Option<String>, Query, description = "Aggregation level: events (page views), sessions (unique sessions), or visitors (unique visitors) - default: events")
    ),
    responses(
        (status = 200, description = "Successfully retrieved hourly visits", body = Vec<EventTimeline>),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_hourly_visits(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<HourlyVisitsQuery>,
) -> Result<Json<Vec<EventTimeline>>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let spec = HourlyVisitsSpec {
        range: TimeRange {
            start: query.start_date.into(),
            end: query.end_date.into(),
        },
        scope: AnalyticsScope::project(project_id).with_environment(query.environment_id),
        aggregation_level: query.aggregation_level,
    };
    let hourly_data = state
        .events_service
        .query_hourly_visits(spec)
        .await
        .map_err(|e| {
            error!("Failed to get hourly visits: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get hourly visits")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(hourly_data))
}

/// Get property breakdown by grouping events by a column
#[utoipa::path(
    get,
    path = "/projects/{project_id}/events/properties/breakdown",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("start_date" = String, Query, description = "Start date in '%Y-%m-%d %H:%M:%S' format"),
        ("end_date" = String, Query, description = "End date in '%Y-%m-%d %H:%M:%S' format"),
        ("group_by" = String, Query, description = "Column to group by (channel, device_type, browser, etc.)"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("deployment_id" = Option<i32>, Query, description = "Filter by deployment ID"),
        ("event_name" = Option<String>, Query, description = "Filter by event name"),
        ("aggregation_level" = Option<String>, Query, description = "Aggregation level: events, sessions, or visitors - default: events"),
        ("limit" = Option<i32>, Query, description = "Maximum number of results (default: 20, max: 100)"),
        ("include_crawlers" = Option<bool>, Query, description = "Include crawler/bot traffic (default: false)"),
        ("filter_country" = Option<String>, Query, description = "Filter by country (for region/city drill-downs)"),
        ("filter_region" = Option<String>, Query, description = "Filter by region (for city drill-downs)"),
        ("filter_browser" = Option<String>, Query, description = "Filter by browser name (for version drill-downs)"),
        ("filter_os" = Option<String>, Query, description = "Filter by OS name (for version drill-downs)"),
        ("filter_channel" = Option<String>, Query, description = "Filter by channel name (for channel drill-downs)"),
        ("filter_referrer" = Option<String>, Query, description = "Filter by referrer hostname (for referrer drill-downs)")
    ),
    responses(
        (status = 200, description = "Successfully retrieved property breakdown", body = PropertyBreakdownResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_property_breakdown(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<PropertyBreakdownQuery>,
) -> Result<Json<PropertyBreakdownResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let aggregation_level = query.aggregation_level.as_str();

    let filters = crate::types::PropertyBreakdownFilters {
        country: query.filter_country,
        region: query.filter_region,
        browser: query.filter_browser,
        operating_system: query.filter_os,
        channel: query.filter_channel,
        referrer: query.filter_referrer,
        custom_events_only: query.custom_events_only.unwrap_or(false),
    };

    let spec = PropertyBreakdownSpec::new(
        TimeRange {
            start: query.start_date.into(),
            end: query.end_date.into(),
        },
        AnalyticsScope::project(project_id)
            .with_environment(query.environment_id)
            .with_deployment(query.deployment_id),
        query.event_name,
        query.group_by.clone(),
        aggregation_level,
        query.limit,
        Some(filters),
    )
    .with_crawlers(query.include_crawlers.unwrap_or(false));
    let breakdown = state
        .events_service
        .query_property_breakdown(spec)
        .await
        .map_err(|e| {
            error!("Failed to get property breakdown: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get property breakdown")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(breakdown))
}

/// Get property timeline by grouping events by a column over time
#[utoipa::path(
    get,
    path = "/projects/{project_id}/events/properties/timeline",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("start_date" = String, Query, description = "Start date in '%Y-%m-%d %H:%M:%S' format"),
        ("end_date" = String, Query, description = "End date in '%Y-%m-%d %H:%M:%S' format"),
        ("group_by" = String, Query, description = "Column to group by (channel, device_type, browser, etc.)"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("deployment_id" = Option<i32>, Query, description = "Filter by deployment ID"),
        ("event_name" = Option<String>, Query, description = "Filter by event name"),
        ("aggregation_level" = Option<String>, Query, description = "Aggregation level: events, sessions, or visitors - default: events"),
        ("bucket_size" = Option<String>, Query, description = "Time bucket: hour, day, week, month (default: auto-detect)"),
        ("include_crawlers" = Option<bool>, Query, description = "Include crawler/bot traffic (default: false)")
    ),
    responses(
        (status = 200, description = "Successfully retrieved property timeline", body = PropertyTimelineResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_property_timeline(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<PropertyTimelineQuery>,
) -> Result<Json<PropertyTimelineResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let aggregation_level = query.aggregation_level.as_str();

    let spec = PropertyTimelineSpec {
        range: TimeRange {
            start: query.start_date.into(),
            end: query.end_date.into(),
        },
        scope: AnalyticsScope::project(project_id)
            .with_environment(query.environment_id)
            .with_deployment(query.deployment_id),
        event_name: query.event_name,
        group_by_column: query.group_by.clone(),
        aggregation_level: aggregation_level.to_string(),
        bucket_size: query.bucket_size,
        include_crawlers: query.include_crawlers.unwrap_or(false),
    };
    let timeline = state
        .events_service
        .query_property_timeline(spec)
        .await
        .map_err(|e| {
            error!("Failed to get property timeline: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get property timeline")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(timeline))
}

/// Get unique counts over time frame
#[utoipa::path(
    get,
    path = "/projects/{project_id}/unique-counts",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("start_date" = String, Query, description = "Start date in '%Y-%m-%d %H:%M:%S' format"),
        ("end_date" = String, Query, description = "End date in '%Y-%m-%d %H:%M:%S' format"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("deployment_id" = Option<i32>, Query, description = "Filter by deployment ID"),
        ("metric" = String, Query, description = "Metric to count: 'sessions' (unique sessions), 'visitors' (unique visitors), 'returning_visitors' (visitors seen before the range), or 'page_views' (total page views) (default: 'sessions')")
    ),
    responses(
        (status = 200, description = "Successfully retrieved count", body = UniqueCountsResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_unique_counts(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<UniqueCountsQuery>,
) -> Result<Json<UniqueCountsResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let spec = UniqueCountsSpec {
        range: TimeRange {
            start: query.start_date.into(),
            end: query.end_date.into(),
        },
        scope: AnalyticsScope::project(project_id)
            .with_environment(query.environment_id)
            .with_deployment(query.deployment_id),
        metric: query.metric.to_lowercase(),
    };
    let counts = state
        .events_service
        .query_unique_counts(spec)
        .await
        .map_err(|e| {
            error!("Failed to get unique counts: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get unique counts")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(counts))
}

/// Longest BCP-47 tag we will store. Real tags are short ("en", "pt-BR",
/// "zh-Hant-TW"); anything longer is a client sending junk.
const MAX_LANGUAGE_TAG_LEN: usize = 35;

/// Extract the highest-priority language tag from an `Accept-Language` header
/// (or from an SDK-supplied `language` field, which has the same shape).
///
/// Picks the entry with the highest `q` weight rather than simply the first:
/// browsers do send preference order, but the ordering is a convention, not a
/// guarantee, and `de;q=0.1,en;q=0.9` must resolve to `en`. Ties keep the
/// earlier entry, matching RFC 9110.
///
/// The result is **validated and normalised, not merely truncated**. Every
/// source of this value is attacker-controlled (`/_temps/event` is
/// unauthenticated) and `language` is a `GROUP BY` dimension, so unvalidated
/// input is an unbounded-cardinality hazard — worse on ClickHouse, where the
/// column is `LowCardinality(String)`. Anything that isn't a plausible BCP-47
/// tag is dropped rather than stored, and casing is normalised so `en-US`,
/// `en-us` and `EN-US` collapse to one dimension value instead of three.
fn primary_accept_language(header: &str) -> Option<String> {
    let mut best: Option<(f32, &str)> = None;

    for entry in header.split(',') {
        let mut parts = entry.split(';');
        let tag = parts.next().unwrap_or("").trim().trim_matches('"');
        if tag.is_empty() {
            continue;
        }
        // q-weight defaults to 1.0 when absent or unparsable.
        let q = parts
            .find_map(|p| {
                let p = p.trim();
                p.strip_prefix("q=").or_else(|| p.strip_prefix("Q="))
            })
            .and_then(|v| v.trim().parse::<f32>().ok())
            .unwrap_or(1.0);

        if best.is_none_or(|(best_q, _)| q > best_q) {
            best = Some((q, tag));
        }
    }

    let tag = best.map(|(_, t)| t)?;

    if tag.len() > MAX_LANGUAGE_TAG_LEN {
        return None;
    }
    // "*" is a valid Accept-Language value but carries no information.
    if tag == "*" {
        return None;
    }
    // Subtags are alphanumeric, separated by "-". Reject anything else.
    if !tag
        .split('-')
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        return None;
    }

    Some(tag.to_ascii_lowercase())
}

/// 503 for an event whose cookieless identity could not be derived (the
/// salt or session lookup failed). The event is not stored under a made-up
/// id; the tracker retries it like any other failed send.
fn identity_unavailable_response(
    project_id: i32,
    error: &temps_analytics::cookieless::CookielessIdentityError,
) -> axum::response::Response {
    ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
        .title("Visitor identity unavailable")
        .detail(format!(
            "Could not derive the cookieless visitor of an event for project {}: {}",
            project_id, error
        ))
        .build()
        .into_response()
}

/// The project an ingest request is for, resolved from its ingest key or its
/// `Host` header (ADR-040), with what the event and identify handlers need.
struct ResolvedIngest {
    project_id: i32,
    environment_id: Option<i32>,
    deployment_id: Option<i32>,
    site_hostname: Option<String>,
    branch: IngestBranch,
    identity_mode: temps_entities::analytics_identity_mode::AnalyticsIdentityMode,
}

/// Resolve the project of a public ingest request, applying the per-key or
/// per-project rate limit. `Err` is the response to send as is: 401 for an
/// unknown key, 404 for an unknown host, 429 when limited, 204 for a route
/// without a project (sandbox/orphan), 503 when a cookieless mode is unknown.
#[allow(
    clippy::result_large_err,
    reason = "the error is the finished response, sent as is; boxing it would add an allocation to every rejected request"
)]
async fn resolve_ingest(
    state: &AppState,
    host: &str,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> Result<ResolvedIngest, axum::response::Response> {
    use tracing::{debug, error};

    // ADR-040 §3. A presented ingest key resolves the scope outright; `Host` is
    // never consulted for resolution in that branch, and an unresolvable key is
    // a 401 rather than a silent fall-through to `Host` (which would either
    // mis-attribute a typo'd key's data or 404 confusingly).
    //
    // `site_hostname` is resolved alongside the scope, because what the Host
    // header *means* differs per branch. On the Host-resolved branch it is the
    // tracked site itself. On the keyed branch the request terminates at the
    // Temps server, so `metadata.host` is *Temps'* own hostname and has nothing
    // to do with the customer's site.
    if let Some(key) = extract_analytics_key(headers, raw_query) {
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
            Ok(scope) => {
                debug!(
                    "Resolved analytics ingest key {} to project={}, env={:?}, deploy={:?}",
                    scope.key_id, scope.project_id, scope.environment_id, scope.deployment_id
                );
                // No route-table entry carries this project's row, so its
                // identity mode comes from a short-lived cache.
                let identity_mode = match state
                    .cookieless_identity
                    .identity_mode(scope.project_id)
                    .await
                {
                    Ok(mode) => mode,
                    Err(e) => {
                        error!("{}", e);
                        return Err(identity_unavailable_response(scope.project_id, &e));
                    }
                };
                // No site hostname from this branch — see above. The service
                // falls back to what the SDK put in the payload.
                Ok(ResolvedIngest {
                    project_id: scope.project_id,
                    environment_id: scope.environment_id,
                    deployment_id: scope.deployment_id,
                    site_hostname: None,
                    branch: IngestBranch::keyed(headers),
                    identity_mode,
                })
            }
            Err(problem) => Err(problem.into_response()),
        }
    } else {
        if host.is_empty() {
            error!("Missing Host header");
            return Err(StatusCode::BAD_REQUEST.into_response());
        }

        // Look up project/environment/deployment from route table o(1)
        match state.route_table.get_route(host) {
            Some(route_info) => {
                // A route without a project is a sandbox/orphaned route — we can't
                // attribute the event to anything, so silently drop it (204) rather
                // than falling back to project_id=1 which FK-violates on insert.
                let Some(project) = route_info.project.as_ref() else {
                    debug!(
                        "Dropping event for host {} — route has no associated project (sandbox/orphan)",
                        host
                    );
                    return Err(StatusCode::NO_CONTENT.into_response());
                };

                let project_id = project.id;
                let environment_id = route_info.environment.as_ref().map(|e| e.id);
                let deployment_id = route_info.deployment.as_ref().map(|d| d.id);

                debug!(
                    "Resolved host {} to project={}, env={:?}, deploy={:?}",
                    host, project_id, environment_id, deployment_id
                );

                // Without a limit here, anyone who sets `Host` to a tracked
                // hostname could inject events at an unbounded rate. Checked
                // before the geolocation lookup and the insert, so a rejected
                // request costs no DB work; lock-free, so it never serializes
                // ingest across projects.
                if !state
                    .host_ingest_rate_limiter
                    .check(project_id, HOST_RESOLVED_INGEST_RATE_LIMIT_PER_MINUTE)
                {
                    tracing::warn!(
                        project_id,
                        host = %host,
                        limit_per_minute = HOST_RESOLVED_INGEST_RATE_LIMIT_PER_MINUTE,
                        "Host-resolved analytics ingest rate limit exceeded; dropping event"
                    );
                    return Err(ErrorBuilder::new(StatusCode::TOO_MANY_REQUESTS)
                        .title("Analytics ingest rate limit exceeded")
                        .detail(format!(
                            "Analytics ingest for project {} via host '{}' exceeded {} events \
                         per minute.",
                            project_id, host, HOST_RESOLVED_INGEST_RATE_LIMIT_PER_MINUTE
                        ))
                        .build()
                        .into_response());
                }

                // Unchanged: on this branch the Host header *is* the tracked
                // site, so it stays the site hostname exactly as before.
                Ok(ResolvedIngest {
                    project_id,
                    environment_id,
                    deployment_id,
                    site_hostname: (!host.is_empty()).then(|| host.to_string()),
                    branch: IngestBranch::HostResolved,
                    identity_mode: project.analytics_identity_mode,
                })
            }
            None => {
                error!("Host {} not found in route table", host);
                // Return 404 or BAD_REQUEST since we can't track events for unknown hosts
                Err(StatusCode::NOT_FOUND.into_response())
            }
        }
    }
}

/// Body of `POST /_temps/identify` (ADR 109 D4).
#[derive(Debug, Clone, serde::Deserialize, utoipa::ToSchema)]
pub struct BrowserIdentifyPayload {
    /// The app's own id for the signed-in person. At most 256 characters.
    pub user_id: String,
    /// Traits merged into the visitor's `custom_data`; `null` removes a key.
    /// At most 32 keys and 8 KB.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub traits: Option<serde_json::Value>,
    /// The tracker's stored visitor id. Read only where events read it (a
    /// keyed request); a proxied site's visitor comes from its cookie.
    #[serde(default)]
    pub visitor_id: Option<String>,
}

/// Request-body cap for `POST /_temps/identify`: a user id and a few traits.
const IDENTIFY_INGEST_BODY_LIMIT: usize = 16 * 1024;

/// Browser identify calls that change a visitor, per project per minute. A
/// real app identifies at sign-in, and the tracker skips repeats; this only
/// bounds the visitor-row writes one abusive page can cause.
pub const BROWSER_IDENTIFY_WRITES_PER_MINUTE: u32 = 600;

/// Identify the visitor of this browser (ADR 109 D4)
#[utoipa::path(
    tag = "Metrics",
    post,
    path = "/_temps/identify",
    request_body = BrowserIdentifyPayload,
    params(
        ("x-temps-analytics-key" = Option<String>, Header, description = "Analytics ingest key, as for `POST /_temps/event`."),
        ("temps_key" = Option<String>, Query, description = "Query-string fallback for the ingest key, as for `POST /_temps/event`.")
    ),
    responses(
        (status = 200, description = "What identify did. Only the visitor this request already resolves to (its cookie, or the tracker's id on a keyed request) can be identified; the page never names a visitor. `applied: false` with an `outcome` says why nothing was stored: cookieless project, browser identify refused by the project, the backend already identified the visitor as someone else, or no visitor yet.", body = temps_analytics::visitor_identity::IdentifyVisitorResponse),
        (status = 400, description = "Empty or over-long user id, or traits that are not a JSON object within 32 keys and 8 KB"),
        (status = 401, description = "Unknown ingest key"),
        (status = 404, description = "Host not tracked"),
        (status = 429, description = "Ingest rate limit, or too many visitor-changing identify calls for this project in the last minute"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn record_browser_identify(
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<temps_core::RequestMetadata>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    IngestJson(payload): IngestJson<BrowserIdentifyPayload>,
) -> axum::response::Response {
    use temps_analytics::visitor_identity::{
        validate_identify_input, IdentifyOutcome, IdentifyVisitorResponse,
    };
    use temps_entities::visitor_identity_source::VisitorIdentitySource;

    let resolved =
        match resolve_ingest(&state, &metadata.host, &headers, raw_query.as_deref()).await {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
    let project_id = resolved.project_id;
    let answer =
        |outcome: IdentifyOutcome| Json(IdentifyVisitorResponse::from(outcome)).into_response();

    // Nothing is read or stored for a cookieless project: a user id on a
    // daily visitor would link the days back together.
    if resolved.identity_mode.is_cookieless() {
        return answer(IdentifyOutcome::CookielessProject);
    }
    let input = match validate_identify_input(project_id, &payload.user_id, payload.traits.as_ref())
    {
        Ok(input) => input,
        Err(error) => return Problem::from(error).into_response(),
    };
    let Some(visitor_guid) = resolve_client_identity(
        metadata.visitor_id_cookie.clone(),
        payload.visitor_id.clone(),
        resolved.branch,
    ) else {
        return answer(IdentifyOutcome::VisitorNotFound);
    };

    let reservation = match state.browser_identify_budget.try_reserve(project_id) {
        Ok(reservation) => reservation,
        Err(refused) => {
            if refused.first_in_window {
                tracing::warn!(
                    project_id,
                    limit_per_minute = BROWSER_IDENTIFY_WRITES_PER_MINUTE,
                    "Browser identify budget exhausted; refusing identify calls until the window resets"
                );
            }
            return ErrorBuilder::new(StatusCode::TOO_MANY_REQUESTS)
                .title("Identify rate limit exceeded")
                .detail(format!(
                    "Project {} received more than {} visitor-changing identify calls from \
                     browsers in the last minute",
                    project_id, BROWSER_IDENTIFY_WRITES_PER_MINUTE
                ))
                .build()
                .into_response();
        }
    };
    match state
        .visitor_identity
        .identify(
            project_id,
            &visitor_guid,
            VisitorIdentitySource::Browser,
            &input,
        )
        .await
    {
        Ok(result) => {
            if result.outcome == IdentifyOutcome::Updated {
                reservation.commit();
            }
            answer(result.outcome)
        }
        Err(error) => {
            tracing::error!("{}", error);
            Problem::from(error).into_response()
        }
    }
}

/// Visitor and session cookies the proxy sets (`crates/temps-proxy`).
const TRACKING_COOKIES: [&str; 2] = ["_temps_visitor_id", "_temps_sid"];

/// `Set-Cookie` values that delete the proxy's tracking cookies. They match
/// what the proxy sets (host-only, `Path=/`), which is all a browser needs to
/// replace them.
fn expired_tracking_cookies(secure: bool) -> Vec<String> {
    TRACKING_COOKIES
        .iter()
        .map(|name| {
            format!(
                "{name}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax{}",
                if secure { "; Secure" } else { "" }
            )
        })
        .collect()
}

/// Forget this browser's visitor (ADR 109 D4)
#[utoipa::path(
    tag = "Metrics",
    post,
    path = "/_temps/reset",
    responses(
        (status = 204, description = "The visitor and session cookies are expired, so the next page view starts a new visitor. No visitor row is changed: the previous visitor keeps its identity. The tracker clears its own stored ids itself.")
    )
)]
pub async fn reset_browser_identity(
    Extension(metadata): Extension<temps_core::RequestMetadata>,
) -> axum::response::Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    for cookie in expired_tracking_cookies(metadata.is_secure) {
        if let Ok(value) = axum::http::HeaderValue::from_str(&cookie) {
            response
                .headers_mut()
                .append(axum::http::header::SET_COOKIE, value);
        }
    }
    response
}

/// Record analytics event
#[utoipa::path(
    tag = "Metrics",
    post,
    path = "/_temps/event",
    request_body = EventMetricsPayload,
    params(
        ("x-temps-analytics-key" = Option<String>, Header, description = "Analytics ingest key (ADR-040), `pa_` followed by 64 hex characters. An alternative to Host-based project resolution, for apps Temps does not deploy and which therefore have no route-table entry. When present it takes precedence and the Host header is not consulted for resolution; a key that does not resolve to an active row is a 401, never a fallback to Host. The value is public by design — it ships in client JS — and is write-only: it grants analytics ingest for one project (optionally one environment) and nothing else."),
        ("temps_key" = Option<String>, Query, description = "Query-string fallback for the analytics ingest key, for clients that cannot set custom headers (`navigator.sendBeacon`, used for page-unload events). Consulted only when the `x-temps-analytics-key` header is absent; identical precedence and error semantics.")
    ),
    responses(
        (status = 204, description = "Event recorded successfully"),
        (status = 400, description = "Bad request"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn record_event_metrics(
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<temps_core::RequestMetadata>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    IngestJson(payload): IngestJson<EventMetricsPayload>,
) -> impl IntoResponse {
    use tracing::{debug, error};

    debug!(
        "Recording event metrics: {} path: {}",
        payload.event_name, payload.request_path
    );

    // Resolve the host from request metadata. The middleware has already
    // stripped the ":port" suffix so it can be used as a route-table key
    // directly — a raw Host header would break on non-default ports like the
    // local dev proxy's :8080, which is what the route table never contains.
    let host = metadata.host.clone();

    // `site_hostname` is `None` on the keyed branch: there the Host header is
    // Temps' own hostname, and passing it through would make every keyed event
    // look like it happened on the analytics backend and turn the customer's
    // internal navigation into "Referral" instead of a self-referral.
    let ResolvedIngest {
        project_id,
        environment_id,
        deployment_id,
        site_hostname,
        branch,
        identity_mode,
    } = match resolve_ingest(&state, &host, &headers, raw_query.as_deref()).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };

    // Extract user agent and referrer from headers
    let user_agent = headers
        .get("user-agent")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string());

    let referrer_header = headers
        .get("referer")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string());

    // Priority for referrer:
    // 1. event_data.referrer - the actual referrer from where the user came (captured by JS)
    // 2. payload.referrer - top-level referrer field if provided
    // 3. HTTP Referer header - fallback (usually just the current page making the request)
    let event_data_referrer = payload
        .event_data
        .get("referrer")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let referrer = event_data_referrer
        .or(payload.referrer.clone())
        .or(referrer_header);

    // Resolve the visitor's language from the payload, then event_data, then
    // the Accept-Language header — and validate whichever one wins.
    //
    // The header fallback exists because older SDKs send no `language` at all,
    // which left this column NULL on every event and the breakdown 100%
    // "Unknown". Newer SDKs do send it on the payload.
    //
    // Validation is applied to the RESOLVED value rather than to any single
    // branch. All three sources are attacker-controlled — `/_temps/event` is
    // unauthenticated, so `payload.language` and `event_data.language` are just
    // as forgeable as the header — and `language` is a GROUP BY dimension, so
    // an unvalidated value here is an unbounded-cardinality hazard on a box we
    // expect to run in 4 GB. Validating only the header would have left the
    // guard covering the branch least likely to be taken.
    let language = payload
        .language
        .or_else(|| {
            payload
                .event_data
                .get("language")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .or_else(|| {
            headers
                .get("accept-language")
                .and_then(|h| h.to_str().ok())
                .map(|h| h.to_string())
        })
        .and_then(|raw| primary_accept_language(&raw));

    // Lookup IP geolocation. The network attributes (ASN, country, hosting
    // verdict) ride along from the same (memory-cached) lookup, so datacenter
    // detection and the project's traffic filters cost no extra I/O.
    let (ip_geolocation_id, client_network) = if !metadata.ip_address.is_empty() {
        match state
            .ip_address_service
            .get_or_create_ip(&metadata.ip_address)
            .await
        {
            Ok(ip_info) => {
                debug!(
                    "Resolved IP {} to geolocation: country={:?}, city={:?}, asn={:?}, hosting={:?}",
                    metadata.ip_address,
                    ip_info.country,
                    ip_info.city,
                    ip_info.asn_number,
                    ip_info.is_hosting_provider
                );
                let client_network = crate::services::ClientNetwork {
                    ip: metadata.ip_address.parse().ok(),
                    asn_number: ip_info.asn_number.and_then(|asn| u32::try_from(asn).ok()),
                    country_code: ip_info.country_code.clone(),
                    is_hosting_provider: ip_info.is_hosting_provider,
                };
                (Some(ip_info.id), Some(client_network))
            }
            Err(e) => {
                error!(
                    "Failed to lookup IP geolocation for {}: {}",
                    metadata.ip_address, e
                );
                // IP rules still apply when geolocation is unavailable.
                let client_network = crate::services::ClientNetwork {
                    ip: metadata.ip_address.parse().ok(),
                    ..Default::default()
                };
                (None, Some(client_network))
            }
        }
    } else {
        (None, None)
    };

    // ADR 109 D3: a cookieless project's visitor and session come from the
    // request alone. Any id the browser sends, cookie or payload, is ignored,
    // so a tracker left in persistent mode cannot bring stored ids back.
    // On its own host ingest is also the only creator of that project's
    // visitor rows, so they have a budget of their own.
    let (session_id, visitor_id, visitor_budget) = if identity_mode.is_cookieless() {
        match state
            .cookieless_identity
            .visit(
                project_id,
                &metadata.ip_address,
                user_agent.as_deref().unwrap_or_default(),
            )
            .await
        {
            Ok(visit) => (
                Some(visit.session_id),
                Some(visit.visitor_id),
                crate::services::VisitorBudget::for_derived_id(branch),
            ),
            Err(e) => {
                error!("{}", e);
                return identity_unavailable_response(project_id, &e);
            }
        }
    } else {
        (
            resolve_client_identity(
                metadata.session_id_cookie,
                payload.session_id.clone(),
                branch,
            ),
            resolve_client_identity(
                metadata.visitor_id_cookie,
                payload.visitor_id.clone(),
                branch,
            ),
            crate::services::VisitorBudget::Client,
        )
    };

    // The SDK sends `domain` as a sibling of `event_data`, not nested inside
    // it, but `resolve_site_hostname`'s data-derived fallback (ADR-040 §3)
    // only looks inside `event_data`. Fold it in here rather than widening
    // that function's signature, so the fallback works for real browser
    // traffic on the keyed path instead of only in tests that construct
    // `event_data.domain` directly.
    let mut event_data = payload.event_data;
    if let (Some(domain), serde_json::Value::Object(map)) = (&payload.domain, &mut event_data) {
        map.entry("domain")
            .or_insert_with(|| serde_json::Value::String(domain.clone()));
    }

    match state
        .events_writer
        .record_event(
            project_id,
            environment_id,
            deployment_id,
            session_id,
            visitor_id,
            visitor_budget,
            &payload.event_name,
            event_data,
            &payload.request_path,
            &payload.request_query,
            // The tracked site's own host — lets the service detect
            // self-referrals and attribute channels. `None` on the keyed path,
            // where the Host header names the Temps server rather than the
            // customer's site (ADR-040 §3).
            site_hostname.as_deref(),
            payload.screen_width,
            payload.screen_height,
            payload.viewport_width,
            payload.viewport_height,
            language,
            payload.page_title,
            ip_geolocation_id,
            client_network,
            user_agent,
            referrer,
            // Performance metrics (web vitals)
            payload.ttfb,
            payload.lcp,
            payload.fid,
            payload.fcp,
            payload.cls,
            payload.inp,
        )
        .await
    {
        Ok(_) => {
            debug!(
                "Event recorded: {} for host: {} path: {} (project={}, env={:?}, deploy={:?})",
                payload.event_name,
                host,
                payload.request_path,
                project_id,
                environment_id,
                deployment_id
            );
            // Once-per-instance: this event means "analytics is in use on this
            // instance", not "an analytics event arrived". Guard it so it fires
            // once in the instance's lifetime, not on every pageview.
            state.telemetry.report_once(
                "analytics_first_event_received",
                temps_core::telemetry::TelemetryEvent::new(
                    temps_core::telemetry::TelemetryEventKind::AnalyticsFirstEventReceived,
                ),
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            error!("Failed to record event: {:?}", e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Record an analytics event via the console API with explicit project ID.
///
/// The app backend forwards the user's encrypted Temps cookies, so visitor/session
/// identity is resolved automatically by middleware. No geolocation or user-agent
/// enrichment is performed — this is a lightweight server-side ingestion path.
#[utoipa::path(
    tag = "Events",
    post,
    path = "/projects/{project_id}/events/ingest",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
    ),
    request_body = ConsoleEventPayload,
    responses(
        (status = 200, description = "Event recorded successfully"),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn record_console_event(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Json(payload): Json<ConsoleEventPayload>,
) -> Result<impl IntoResponse, Problem> {
    use tracing::{debug, warn};

    permission_guard!(auth, AnalyticsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    debug!(
        "Recording console event: {} for project {} path: {}",
        payload.event_name, project_id, payload.request_path
    );

    // ADR 109 D3: a cookieless project keeps no visitor across days, so the
    // ids a backend forwards (issued before the switch, or by an old tracker)
    // are not stored. This path has no client address or user agent to derive
    // a daily visitor from, so the event is recorded without one.
    let cookieless = state
        .cookieless_identity
        .identity_mode(project_id)
        .await
        .map_err(|error| {
            error!("{error}");
            ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
                .title("Identity Mode Unavailable")
                .detail(format!(
                    "Could not read the identity mode of project {project_id}; retry shortly"
                ))
                .build()
        })?
        .is_cookieless();
    let (forwarded_visitor, forwarded_session) = if cookieless {
        (None, None)
    } else {
        (payload.visitor_id.as_deref(), payload.session_id.as_deref())
    };

    // Decrypt the encrypted cookie values if provided.
    // Generate fallback UUIDs when cookies are absent or decryption fails,
    // because the events hypertable enforces NOT NULL on session_id.
    let visitor_id =
        forwarded_visitor.and_then(|encrypted| match state.cookie_crypto.decrypt(encrypted) {
            Ok(decrypted) => Some(decrypted),
            Err(e) => {
                warn!(
                    "Failed to decrypt visitor_id cookie for project {}: {}",
                    project_id, e
                );
                None
            }
        });

    let session_id = forwarded_session
        .and_then(|encrypted| match state.cookie_crypto.decrypt(encrypted) {
            Ok(decrypted) => Some(decrypted),
            Err(e) => {
                warn!(
                    "Failed to decrypt session_id cookie for project {}: {}",
                    project_id, e
                );
                None
            }
        })
        .or_else(|| Some(temps_core::uuid::Uuid::new_v4().to_string()));

    state
        .events_writer
        .record_event(
            project_id,
            Some(payload.environment_id),
            Some(payload.deployment_id),
            session_id,
            visitor_id,
            crate::services::VisitorBudget::Client,
            &payload.event_name,
            payload.event_data,
            &payload.request_path,
            &payload.request_query,
            // No site hostname on the server-side path: the caller is the app
            // backend, not the browser, and it sends no referrer either — so
            // there is no self-referral to detect.
            None, // site_hostname
            None, // screen_width
            None, // screen_height
            None, // viewport_width
            None, // viewport_height
            None, // language
            None, // page_title
            None, // ip_geolocation_id
            None, // client_network
            None, // user_agent
            None, // referrer
            None, // ttfb
            None, // lcp
            None, // fid
            None, // fcp
            None, // cls
            None, // inp
        )
        .await
        .map_err(|e| {
            error!("Failed to record console event: {:?}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to record event")
                .detail(format!(
                    "Error recording event for project {}: {}",
                    project_id, e
                ))
                .build()
        })?;

    debug!(
        "Console event recorded: {} for project {} env={}",
        payload.event_name, project_id, payload.environment_id
    );
    // Once-per-instance (see record_event): guard so this fires once, not on
    // every console-ingested event.
    state.telemetry.report_once(
        "analytics_first_event_received",
        temps_core::telemetry::TelemetryEvent::new(
            temps_core::telemetry::TelemetryEventKind::AnalyticsFirstEventReceived,
        ),
    );

    Ok(StatusCode::OK)
}

/// Get aggregated metrics by time bucket
#[utoipa::path(
    get,
    path = "/projects/{project_id}/aggregated-buckets",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("start_date" = String, Query, description = "Start date for the query range"),
        ("end_date" = String, Query, description = "End date for the query range"),
        ("environment_id" = Option<i32>, Query, description = "Optional environment filter"),
        ("deployment_id" = Option<i32>, Query, description = "Optional deployment filter"),
        ("aggregation_level" = Option<String>, Query, description = "Aggregation level: events, sessions, or visitors (default: events)"),
        ("bucket_size" = Option<String>, Query, description = "Time bucket size: '1 hour', '1 day', '1 week', etc. (default: '1 hour')")
    ),
    responses(
        (status = 200, description = "Successfully retrieved aggregated buckets", body = AggregatedBucketsResponse),
        (status = 400, description = "Invalid range, or a bucket size that would return too many points"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_aggregated_buckets(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<crate::types::AggregatedBucketsQuery>,
) -> Result<Json<crate::types::AggregatedBucketsResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let spec = AggregatedBucketsSpec {
        range: TimeRange {
            start: query.start_date.into(),
            end: query.end_date.into(),
        },
        scope: AnalyticsScope::project(project_id)
            .with_environment(query.environment_id)
            .with_deployment(query.deployment_id),
        aggregation_level: query.aggregation_level,
        bucket_size: query.bucket_size,
    };
    // Both storage backends build one row per bucket in memory, so this is
    // checked here rather than in each of them.
    temps_core::time_window::check_series_points(
        spec.range.start,
        spec.range.end,
        &spec.bucket_size,
    )
    .map_err(|e| {
        ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Invalid Time Series Request")
            .detail(format!("Project {project_id}: {e}"))
            .build()
    })?;
    let result = state
        .events_service
        .query_aggregated_buckets(spec)
        .await
        .map_err(|e| {
            error!("Failed to get aggregated buckets: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get aggregated buckets")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(result))
}

/// Get dashboard analytics for multiple projects in a single batch request
///
/// Returns unique visitor counts and hourly sparkline data for all requested projects
/// using only 2 SQL queries instead of 2×N per-project queries.
#[utoipa::path(
    get,
    path = "/dashboard/projects-analytics",
    params(
        ("project_ids" = String, Query, description = "Comma-separated list of project IDs"),
        ("start_date" = String, Query, description = "Start date for filtering"),
        ("end_date" = String, Query, description = "End date for filtering"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved batch analytics", body = crate::types::DashboardProjectsAnalyticsResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_dashboard_projects_analytics(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<crate::types::DashboardProjectsAnalyticsQuery>,
) -> Result<Json<crate::types::DashboardProjectsAnalyticsResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    // This batch endpoint accepts an arbitrary list of project_ids, so there is
    // no single project to scope a deployment token against. A project-bound
    // machine credential has no business querying cross-project dashboards;
    // require a real user / API-key session.
    deny_deployment_token!(auth);

    let project_ids: Vec<i32> = query
        .project_ids
        .split(',')
        .filter_map(|s| s.trim().parse::<i32>().ok())
        .collect();

    if project_ids.is_empty() {
        return Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Invalid project IDs")
            .detail("project_ids must contain at least one valid integer")
            .build());
    }

    if project_ids.len() > 100 {
        return Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Too many project IDs")
            .detail("Maximum 100 project IDs per request")
            .build());
    }

    let spec = DashboardProjectsSpec {
        project_ids: project_ids.clone(),
        range: TimeRange {
            start: query.start_date.into(),
            end: query.end_date.into(),
        },
    };
    let result = state
        .events_service
        .query_dashboard_projects(spec)
        .await
        .map_err(|e| {
            error!("Failed to get dashboard projects analytics: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get dashboard analytics")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    Ok(Json(result))
}

/// Configure admin routes for events (authenticated queries / management).
pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/dashboard/projects-analytics",
            get(get_dashboard_projects_analytics),
        )
        .route("/projects/{project_id}/events", get(get_events_count))
        .route(
            "/projects/{project_id}/events/breakdown",
            get(get_event_type_breakdown),
        )
        .route(
            "/projects/{project_id}/events/timeline",
            get(get_events_timeline),
        )
        .route(
            "/projects/{project_id}/events/properties/breakdown",
            get(get_property_breakdown),
        )
        .route(
            "/projects/{project_id}/events/properties/timeline",
            get(get_property_timeline),
        )
        .route(
            "/projects/{project_id}/aggregated-buckets",
            get(get_aggregated_buckets),
        )
        .route(
            "/projects/{project_id}/unique-counts",
            get(get_unique_counts),
        )
        .route(
            "/projects/{project_id}/active-visitors",
            get(get_active_visitors),
        )
        .route(
            "/projects/{project_id}/hourly-visits",
            get(get_hourly_visits),
        )
        .route(
            "/projects/{project_id}/has-events",
            get(has_analytics_events),
        )
        .route(
            "/projects/{project_id}/events/ingest",
            post(record_console_event),
        )
        .route("/sessions/{session_id}/events", get(get_session_events))
}

/// Configure public ingest routes for events.
///
/// These are called by browser SDKs on customer sites and must be reachable
/// without authentication — the project is resolved from the Host header, or
/// from an `X-Temps-Analytics-Key` / `?temps_key=` ingest key (ADR-040).
///
/// CORS is two layers: the wildcard policy every request has always had, and,
/// outside it, the keyed policy that grants credentialed CORS to the origins an
/// ingest key admits (gotempsh/temps#1416). See
/// [`temps_analytics::ingest_keys::cors`].
pub fn configure_public_routes(cors: KeyedIngestCors) -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/_temps/event",
            post(record_event_metrics).layer(axum::extract::DefaultBodyLimit::max(
                EVENT_INGEST_BODY_LIMIT,
            )),
        )
        .route(
            "/_temps/identify",
            post(record_browser_identify).layer(axum::extract::DefaultBodyLimit::max(
                IDENTIFY_INGEST_BODY_LIMIT,
            )),
        )
        .route("/_temps/reset", post(reset_browser_identity))
        .layer(axum::middleware::map_response(
            stamp_retry_after_on_rate_limited,
        ))
        .layer(wildcard_ingest_cors())
        .layer(axum::middleware::from_fn_with_state(
            cors,
            keyed_ingest_cors,
        ))
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        get_events_count,
        get_event_type_breakdown,
        get_events_timeline,
        get_property_breakdown,
        get_property_timeline,
        get_aggregated_buckets,
        get_unique_counts,
        get_active_visitors,
        get_hourly_visits,
        record_event_metrics,
        record_browser_identify,
        reset_browser_identity,
        record_console_event,
        get_session_events,
        has_analytics_events,
        get_dashboard_projects_analytics,
    ),
    components(
        schemas(
            EventCount,
            EventsCountQuery,
            EventTypeBreakdown,
            EventTypeBreakdownQuery,
            EventTimeline,
            EventTimelineQuery,
            PropertyBreakdownQuery,
            PropertyBreakdownResponse,
            PropertyTimelineQuery,
            PropertyTimelineResponse,
            PropertyColumn,
            AggregationLevel,
            UniqueCountsQuery,
            UniqueCountsResponse,
            crate::types::AggregatedBucketsQuery,
            crate::types::AggregatedBucketsResponse,
            crate::types::AggregatedBucketItem,
            ActiveVisitorsResponse,
            ActiveVisitorsQuery,
            HourlyVisitsQuery,
            EventMetricsPayload,
            BrowserIdentifyPayload,
            ConsoleEventPayload,
            AnalyticsSessionEventsResponse,
            SessionEventsQuery,
            HasEventsResponse,
            HasEventsQuery,
            crate::types::DashboardProjectsAnalyticsQuery,
            crate::types::DashboardProjectsAnalyticsResponse,
            crate::types::ProjectDashboardAnalytics,
        )
    ),
    tags(
        (name = "Events", description = "Analytics events tracking endpoints"),
        (name = "Metrics", description = "Analytics metrics collection endpoints including performance web vitals")
    )
)]
pub struct EventsApiDoc;

#[cfg(test)]
mod tests {
    use super::*;

    fn test_visitor_identity(
        db: Arc<sea_orm::DatabaseConnection>,
    ) -> Arc<temps_analytics::visitor_identity::VisitorIdentityService> {
        Arc::new(
            temps_analytics::visitor_identity::VisitorIdentityService::new(
                db,
                Arc::new(
                    temps_core::CookieCrypto::new("test_key_32_bytes_long_for_tests")
                        .expect("valid test key"),
                ),
            ),
        )
    }

    fn test_cookieless_identity(
        db: Arc<sea_orm::DatabaseConnection>,
    ) -> Arc<temps_analytics::cookieless::CookielessIdentity> {
        let encryption = Arc::new(
            temps_core::EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("valid test key"),
        );
        Arc::new(temps_analytics::cookieless::CookielessIdentity::new(
            db, encryption,
        ))
    }
    use axum::body::Body;
    use axum::http::Request;
    use axum::middleware;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
    use temps_entities::projects;
    use temps_test_utils::TestDatabase;
    use tower::ServiceExt;

    #[test]
    fn test_primary_accept_language_takes_highest_priority_tag() {
        // Browsers send preference order already, so the first entry wins and
        // the q-weight is dropped.
        assert_eq!(
            primary_accept_language("en-US,en;q=0.9,es;q=0.8").as_deref(),
            Some("en-us")
        );
        // Highest q wins even when it is not first — browser ordering is a
        // convention, not a guarantee.
        assert_eq!(
            primary_accept_language("de;q=0.1,en;q=0.9").as_deref(),
            Some("en")
        );
        // Ties keep the earlier entry (RFC 9110).
        assert_eq!(primary_accept_language("fr,de").as_deref(), Some("fr"));
        // Casing is normalised so one language is one dimension value.
        assert_eq!(primary_accept_language("EN-US").as_deref(), Some("en-us"));
        assert_eq!(
            primary_accept_language("en-us").as_deref(),
            primary_accept_language("EN-us").as_deref()
        );
        assert_eq!(primary_accept_language("fr").as_deref(), Some("fr"));
        assert_eq!(
            primary_accept_language("  pt-BR ;q=1.0 ").as_deref(),
            Some("pt-br")
        );
        assert_eq!(
            primary_accept_language("zh-Hant-TW,zh;q=0.9").as_deref(),
            Some("zh-hant-tw")
        );
    }

    #[test]
    fn test_primary_accept_language_rejects_junk() {
        // `language` is a GROUP BY dimension — unvalidated input is a
        // cardinality bomb, so anything implausible is dropped, not stored.
        assert_eq!(primary_accept_language(""), None);
        assert_eq!(primary_accept_language("   "), None);
        assert_eq!(primary_accept_language("*"), None);
        assert_eq!(primary_accept_language(";q=0.9"), None);
        assert_eq!(primary_accept_language("en_US"), None); // underscore, not BCP-47
        assert_eq!(primary_accept_language("en-"), None); // empty subtag
        assert_eq!(primary_accept_language("<script>"), None);
        assert_eq!(primary_accept_language("'; DROP TABLE events--"), None);
        assert_eq!(primary_accept_language(&"a".repeat(36)), None); // over the cap
        assert_eq!(
            primary_accept_language(&"a".repeat(35)).as_deref(),
            Some("a".repeat(35).as_str())
        );
    }

    fn create_test_auth_context() -> temps_authz::AuthContext {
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
        temps_authz::AuthContext::new_session(user, temps_authz::Role::Admin)
    }

    async fn setup_test_app(
        db: Arc<sea_orm::DatabaseConnection>,
    ) -> (axum::Router, Arc<AppState>, Arc<temps_core::CookieCrypto>) {
        let events_writer = Arc::new(crate::services::AnalyticsEventsService::new(db.clone()));
        let events_service: Arc<dyn crate::services::AnalyticsEvents> = events_writer.clone();
        let route_table = Arc::new(temps_routes::CachedPeerTable::new(db.clone()));
        let geoip_service = Arc::new(temps_geo::GeoIpService::Mock(
            temps_geo::MockGeoIpService::new(),
        ));
        let ip_address_service =
            Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip_service));
        let cookie_crypto =
            Arc::new(temps_core::CookieCrypto::new("test_key_32_bytes_long_for_tests").unwrap());

        let app_state = Arc::new(AppState {
            events_service,
            events_writer,
            route_table,
            ip_address_service,
            cookie_crypto: cookie_crypto.clone(),
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            project_access_checker: None,
            ingest_key_service: Arc::new(AnalyticsIngestKeyService::new(db.clone())),
            ingest_rate_limiter: Arc::new(AnalyticsIngestRateLimiter::new()),
            host_ingest_rate_limiter: Arc::new(crate::handlers::HostIngestRateLimiter::new()),
            cookieless_identity: test_cookieless_identity(db.clone()),
            visitor_identity: test_visitor_identity(db.clone()),
            browser_identify_budget: Arc::new(
                temps_analytics::visitor_audit::EnrichWriteBudget::new(
                    BROWSER_IDENTIFY_WRITES_PER_MINUTE,
                    std::time::Duration::from_secs(60),
                ),
            ),
        });

        let auth_middleware = middleware::from_fn(
            |mut req: Request<Body>, next: axum::middleware::Next| async move {
                let auth_context = create_test_auth_context();
                req.extensions_mut().insert(auth_context);
                next.run(req).await
            },
        );

        let app = configure_routes()
            .layer(auth_middleware)
            .with_state(app_state.clone());

        (app, app_state, cookie_crypto)
    }

    async fn insert_test_environment(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
    ) -> temps_entities::environments::Model {
        use temps_entities::{environments, upstream_config::UpstreamList};
        environments::ActiveModel {
            project_id: Set(project_id),
            name: Set("production".to_string()),
            branch: Set(Some("main".to_string())),
            slug: Set("production".to_string()),
            subdomain: Set("prod".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            is_preview: Set(false),
            current_deployment_id: Set(None),
            deleted_at: Set(None),
            deployment_config: Set(None),
            last_deployment: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("Failed to insert test environment")
    }

    async fn insert_test_deployment(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
        environment_id: i32,
    ) -> temps_entities::deployments::Model {
        use temps_entities::deployments;
        deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            slug: Set(format!("test-deploy-{}", uuid::Uuid::new_v4())),
            state: Set("ready".to_string()),
            metadata: Set(Some(
                temps_entities::deployments::DeploymentMetadata::default(),
            )),
            deploying_at: Set(None),
            ready_at: Set(Some(chrono::Utc::now())),
            started_at: Set(Some(chrono::Utc::now())),
            finished_at: Set(Some(chrono::Utc::now())),
            context_vars: Set(None),
            branch_ref: Set(Some("main".to_string())),
            tag_ref: Set(None),
            commit_sha: Set(None),
            commit_message: Set(None),
            commit_author: Set(None),
            commit_json: Set(None),
            cancelled_reason: Set(None),
            static_dir_location: Set(None),
            screenshot_location: Set(None),
            image_name: Set(None),
            deployment_config: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("Failed to insert test deployment")
    }

    async fn insert_test_project(db: &sea_orm::DatabaseConnection) -> projects::Model {
        projects::ActiveModel {
            name: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            preset_config: Set(None),
            deployment_config: Set(None),
            slug: Set("test-project".to_string()),
            is_deleted: Set(false),
            deleted_at: Set(None),
            last_deployment: Set(None),
            is_public_repo: Set(false),
            git_url: Set(None),
            git_provider_connection_id: Set(None),
            attack_mode: Set(false),
            error_source_context_enabled: Set(false),
            error_source_root: Set(None),
            enable_preview_environments: Set(false),
            source_type: Set(temps_entities::source_type::SourceType::Git),
            // These tests exercise stored visitor ids; a new project would
            // otherwise start cookieless. The cookieless tests switch it.
            analytics_identity_mode: Set(
                temps_entities::analytics_identity_mode::AnalyticsIdentityMode::Persistent,
            ),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("Failed to insert test project")
    }

    /// Build an app whose auth middleware injects a deployment token bound to
    /// `token_project_id` with FullAccess — the worst case for cross-tenant IDOR.
    fn setup_deployment_token_app(state: Arc<AppState>, token_project_id: i32) -> axum::Router {
        let auth_middleware = middleware::from_fn(
            move |mut req: Request<Body>, next: axum::middleware::Next| async move {
                let auth_context = temps_authz::AuthContext::new_deployment_token(
                    token_project_id,
                    None,
                    None,
                    1,
                    "test-deployment-token".to_string(),
                    vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
                );
                req.extensions_mut().insert(auth_context);
                next.run(req).await
            },
        );

        configure_routes().layer(auth_middleware).with_state(state)
    }

    #[tokio::test]
    async fn test_full_access_deployment_token_cannot_read_other_project_analytics() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        // Token is bound to a DIFFERENT project than the one in the path.
        let other_project_id = project.id + 1;
        let app = setup_deployment_token_app(state.clone(), other_project_id);

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/projects/{}/has-events", project.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Even with FullAccess, the token must be denied cross-project access.
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "a FullAccess deployment token bound to project {} must not read project {}",
            other_project_id,
            project.id
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn test_deployment_token_can_read_its_own_project_analytics() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        // Token bound to the SAME project as the path — should be allowed.
        let app = setup_deployment_token_app(state.clone(), project.id);

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/projects/{}/has-events", project.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a deployment token bound to project {} must be able to read its own analytics",
            project.id
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn test_console_event_ingest_success() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let environment = insert_test_environment(db.as_ref(), project.id).await;
        let deployment = insert_test_deployment(db.as_ref(), project.id, environment.id).await;
        let (app, _state, _crypto) = setup_test_app(db.clone()).await;

        let payload = serde_json::json!({
            "event_name": "purchase",
            "event_data": { "plan": "pro", "amount": 49.99 },
            "environment_id": environment.id,
            "deployment_id": deployment.id,
            "request_path": "/checkout",
            "request_query": ""
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/projects/{}/events/ingest", project.id))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "Expected 200, got {}. Body: {}",
            status,
            String::from_utf8_lossy(&body)
        );

        // Verify the event was stored in the database
        let events: Vec<temps_entities::events::Model> = temps_entities::events::Entity::find()
            .filter(temps_entities::events::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("Failed to query events");

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_name.as_deref(), Some("purchase"));
        assert_eq!(events[0].pathname, "/checkout");
        assert_eq!(events[0].project_id, project.id);
        assert_eq!(events[0].environment_id, Some(environment.id));
        assert!(events[0].visitor_id.is_none());

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn test_console_event_with_encrypted_visitor_id() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        use temps_entities::visitor;
        let environment = insert_test_environment(db.as_ref(), project.id).await;
        let deployment = insert_test_deployment(db.as_ref(), project.id, environment.id).await;
        let (app, _state, cookie_crypto) = setup_test_app(db.clone()).await;

        // Create a visitor in the DB first
        let visitor_uuid = uuid::Uuid::new_v4().to_string();
        let _visitor = visitor::ActiveModel {
            visitor_id: Set(visitor_uuid.clone()),
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            first_seen: Set(chrono::Utc::now()),
            last_seen: Set(chrono::Utc::now()),
            has_activity: Set(false),
            is_crawler: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test visitor");

        // Encrypt the visitor_id like the browser cookie would have
        let encrypted_visitor_id = cookie_crypto.encrypt(&visitor_uuid).unwrap();
        let session_uuid = uuid::Uuid::new_v4().to_string();
        let encrypted_session_id = cookie_crypto.encrypt(&session_uuid).unwrap();

        let payload = serde_json::json!({
            "event_name": "add_to_cart",
            "event_data": { "item": "widget" },
            "visitor_id": encrypted_visitor_id,
            "session_id": encrypted_session_id,
            "environment_id": environment.id,
            "deployment_id": deployment.id,
            "request_path": "/products/widget"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/projects/{}/events/ingest", project.id))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        // Verify the event was stored with the correct visitor
        let events: Vec<temps_entities::events::Model> = temps_entities::events::Entity::find()
            .filter(temps_entities::events::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("Failed to query events");

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_name.as_deref(), Some("add_to_cart"));
        assert_eq!(events[0].pathname, "/products/widget");
        // Visitor should be resolved from the encrypted cookie
        assert!(events[0].visitor_id.is_some());
        // Session should be decrypted and stored
        assert_eq!(events[0].session_id.as_deref(), Some(session_uuid.as_str()));

        // Verify visitor's has_activity was updated
        let updated_visitor: temps_entities::visitor::Model = visitor::Entity::find()
            .filter(visitor::Column::VisitorId.eq(&visitor_uuid))
            .one(db.as_ref())
            .await
            .expect("Failed to query visitor")
            .expect("Visitor not found");
        assert!(updated_visitor.has_activity);

        test_db.cleanup().await;
    }

    /// ADR 109 D3: a backend forwarding a visitor's old cookies to a
    /// cookieless project does not bring that visitor back.
    #[tokio::test]
    async fn test_console_event_for_a_cookieless_project_stores_no_forwarded_ids() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let environment = insert_test_environment(db.as_ref(), project.id).await;
        let deployment = insert_test_deployment(db.as_ref(), project.id, environment.id).await;
        use sea_orm::ConnectionTrait;
        db.execute_unprepared(&format!(
            "UPDATE projects SET analytics_identity_mode = 'cookieless' WHERE id = {}",
            project.id
        ))
        .await
        .expect("switch the project to cookieless");
        let (app, _state, cookie_crypto) = setup_test_app(db.clone()).await;

        let visitor_uuid = uuid::Uuid::new_v4().to_string();
        temps_entities::visitor::ActiveModel {
            visitor_id: Set(visitor_uuid.clone()),
            project_id: Set(project.id),
            environment_id: Set(Some(environment.id)),
            first_seen: Set(chrono::Utc::now()),
            last_seen: Set(chrono::Utc::now()),
            has_activity: Set(false),
            is_crawler: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("Failed to insert test visitor");
        let session_uuid = uuid::Uuid::new_v4().to_string();
        let payload = serde_json::json!({
            "event_name": "add_to_cart",
            "visitor_id": cookie_crypto.encrypt(&visitor_uuid).unwrap(),
            "session_id": cookie_crypto.encrypt(&session_uuid).unwrap(),
            "environment_id": environment.id,
            "deployment_id": deployment.id,
            "request_path": "/products/widget"
        });
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/projects/{}/events/ingest", project.id))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let events: Vec<temps_entities::events::Model> = temps_entities::events::Entity::find()
            .filter(temps_entities::events::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("Failed to query events");
        assert_eq!(events.len(), 1);
        assert!(
            events[0].visitor_id.is_none(),
            "the forwarded visitor is not stored"
        );
        assert_ne!(events[0].session_id.as_deref(), Some(session_uuid.as_str()));

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn test_console_event_with_invalid_encrypted_cookies_still_succeeds() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let environment = insert_test_environment(db.as_ref(), project.id).await;
        let deployment = insert_test_deployment(db.as_ref(), project.id, environment.id).await;
        let (app, _state, _crypto) = setup_test_app(db.clone()).await;

        // Send garbage encrypted values — should warn but not fail
        let payload = serde_json::json!({
            "event_name": "page_view",
            "environment_id": environment.id,
            "deployment_id": deployment.id,
            "visitor_id": "not_a_valid_encrypted_value",
            "session_id": "also_garbage"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/projects/{}/events/ingest", project.id))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Should succeed — invalid cookies are treated as absent
        assert_eq!(response.status(), StatusCode::OK);

        let events: Vec<temps_entities::events::Model> = temps_entities::events::Entity::find()
            .filter(temps_entities::events::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("Failed to query events");

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_name.as_deref(), Some("page_view"));
        assert!(events[0].visitor_id.is_none());
        // session_id gets a generated UUID fallback when cookie decryption fails
        assert!(events[0].session_id.is_some());

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn test_console_event_with_environment_id() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let environment = insert_test_environment(db.as_ref(), project.id).await;
        let deployment = insert_test_deployment(db.as_ref(), project.id, environment.id).await;
        let (app, _state, _crypto) = setup_test_app(db.clone()).await;

        let payload = serde_json::json!({
            "event_name": "deploy_complete",
            "event_data": { "version": "1.2.3" },
            "environment_id": environment.id,
            "deployment_id": deployment.id,
            "request_path": "/deploy"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/projects/{}/events/ingest", project.id))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let events: Vec<temps_entities::events::Model> = temps_entities::events::Entity::find()
            .filter(temps_entities::events::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("Failed to query events");

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].environment_id, Some(environment.id));
        assert_eq!(events[0].event_name.as_deref(), Some("deploy_complete"));

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn test_console_event_without_auth_returns_401() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;

        let events_writer = Arc::new(crate::services::AnalyticsEventsService::new(db.clone()));
        let events_service: Arc<dyn crate::services::AnalyticsEvents> = events_writer.clone();
        let route_table = Arc::new(temps_routes::CachedPeerTable::new(db.clone()));
        let geoip_service = Arc::new(temps_geo::GeoIpService::Mock(
            temps_geo::MockGeoIpService::new(),
        ));
        let ip_address_service =
            Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip_service));
        let cookie_crypto =
            Arc::new(temps_core::CookieCrypto::new("test_key_32_bytes_long_for_tests").unwrap());
        let app_state = Arc::new(AppState {
            events_service,
            events_writer,
            route_table,
            ip_address_service,
            cookie_crypto,
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            project_access_checker: None,
            ingest_key_service: Arc::new(AnalyticsIngestKeyService::new(db.clone())),
            ingest_rate_limiter: Arc::new(AnalyticsIngestRateLimiter::new()),
            host_ingest_rate_limiter: Arc::new(crate::handlers::HostIngestRateLimiter::new()),
            cookieless_identity: test_cookieless_identity(db.clone()),
            visitor_identity: test_visitor_identity(db.clone()),
            browser_identify_budget: Arc::new(
                temps_analytics::visitor_audit::EnrichWriteBudget::new(
                    BROWSER_IDENTIFY_WRITES_PER_MINUTE,
                    std::time::Duration::from_secs(60),
                ),
            ),
        });

        // No auth middleware — should return 401
        let app = configure_routes().with_state(app_state);

        let payload = serde_json::json!({
            "event_name": "should_fail"
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/projects/{}/events/ingest", project.id))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn test_console_event_minimal_payload() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let environment = insert_test_environment(db.as_ref(), project.id).await;
        let deployment = insert_test_deployment(db.as_ref(), project.id, environment.id).await;
        let (app, _state, _crypto) = setup_test_app(db.clone()).await;

        // Minimum payload — event_name + environment_id + deployment_id
        let payload = serde_json::json!({
            "event_name": "heartbeat",
            "environment_id": environment.id,
            "deployment_id": deployment.id
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/projects/{}/events/ingest", project.id))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let events: Vec<temps_entities::events::Model> = temps_entities::events::Entity::find()
            .filter(temps_entities::events::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("Failed to query events");

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_name.as_deref(), Some("heartbeat"));
        // Defaults
        assert_eq!(events[0].pathname, "/");
        assert!(events[0].screen_width.is_none());
        assert!(events[0].user_agent.is_none());
        assert!(events[0].ip_geolocation_id.is_none());

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn test_console_events_appear_in_query_results() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let environment = insert_test_environment(db.as_ref(), project.id).await;
        let deployment = insert_test_deployment(db.as_ref(), project.id, environment.id).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        // Ingest 3 events
        for event_name in &["signup", "purchase", "purchase"] {
            let payload = serde_json::json!({
                "event_name": event_name,
                "event_data": {},
                "environment_id": environment.id,
                "deployment_id": deployment.id,
                "request_path": "/api/track"
            });

            let app_clone = configure_routes()
                .layer(middleware::from_fn(
                    |mut req: Request<Body>, next: axum::middleware::Next| async move {
                        req.extensions_mut().insert(create_test_auth_context());
                        next.run(req).await
                    },
                ))
                .with_state(state.clone());

            let response = app_clone
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/projects/{}/events/ingest", project.id))
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_string(&payload).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
        }

        // Verify via has-events endpoint
        let app_query = configure_routes()
            .layer(middleware::from_fn(
                |mut req: Request<Body>, next: axum::middleware::Next| async move {
                    req.extensions_mut().insert(create_test_auth_context());
                    next.run(req).await
                },
            ))
            .with_state(state.clone());

        let response = app_query
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/projects/{}/has-events", project.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let has_events: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(has_events["has_events"], true);

        // Verify all 3 events are in the database
        let events: Vec<temps_entities::events::Model> = temps_entities::events::Entity::find()
            .filter(temps_entities::events::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("Failed to query events");

        assert_eq!(events.len(), 3);

        let event_names: Vec<&str> = events
            .iter()
            .filter_map(|e| e.event_name.as_deref())
            .collect();
        assert_eq!(event_names.iter().filter(|n| **n == "signup").count(), 1);
        assert_eq!(event_names.iter().filter(|n| **n == "purchase").count(), 2);

        test_db.cleanup().await;
    }

    // ── ADR-040: keyed ingest on POST /_temps/event ──────────────────────
    //
    // Two things are under test here, and the second matters more than the
    // first: that a key resolves the scope without the route table, and that
    // the *no-key* path is byte-for-byte what it was before keys existed.
    // Breaking a Temps-deployed app's analytics would be worse than not
    // shipping keyed ingest at all.

    /// Test-only request header carrying the plaintext a `_temps_sid` cookie
    /// would decrypt to; see `test_request_metadata`.
    const TEST_SESSION_COOKIE_HEADER: &str = "x-test-session-cookie";

    /// A syntactically valid key that is guaranteed not to exist.
    const UNKNOWN_KEY: &str = "pa_0000000000000000000000000000000000000000000000000000000000000000";

    fn test_request_metadata(headers: &axum::http::HeaderMap) -> temps_core::RequestMetadata {
        let host = headers
            .get(axum::http::header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        // Stands in for the decrypted `_temps_sid` cookie the real middleware
        // would extract, so tests can prove when a cookie is (not) honoured.
        let session_id_cookie = headers
            .get(TEST_SESSION_COOKIE_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        temps_core::RequestMetadata {
            ip_address: String::new(),
            user_agent: String::new(),
            headers: headers.clone(),
            visitor_id_cookie: None,
            session_id_cookie,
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

    fn event_payload() -> serde_json::Value {
        serde_json::json!({
            "event_name": "page_view",
            "event_data": {},
            "request_path": "/pricing",
            "request_query": ""
        })
    }

    async fn stored_events(db: &sea_orm::DatabaseConnection) -> Vec<temps_entities::events::Model> {
        temps_entities::events::Entity::find()
            .all(db)
            .await
            .expect("Failed to query events")
    }

    /// Register a host in the route table so the no-key branch can resolve it,
    /// without needing a real deployment to exist.
    fn insert_test_route(
        route_table: &temps_routes::CachedPeerTable,
        host: &str,
        project: Option<projects::Model>,
    ) {
        route_table.insert_route_for_test(
            host,
            temps_routes::RouteInfo {
                backend: temps_routes::BackendType::StaticDir {
                    path: "/tmp".to_string(),
                },
                redirect_to: None,
                status_code: None,
                project: project.map(Arc::new),
                environment: None,
                deployment: None,
                cert_eligible: false,
            },
        );
    }

    #[tokio::test]
    async fn keyed_event_ingest_resolves_the_keys_project_without_the_route_table() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        // Deliberately a host the route table has never heard of — this is the
        // whole point of ADR-040.
        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key.public_key)
                    .body(Body::from(event_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let events = stored_events(db.as_ref()).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].project_id, project.id);
        assert_eq!(events[0].environment_id, None);
        assert_eq!(events[0].deployment_id, None);
        // On the keyed path the request terminates at Temps, so the Host header
        // is *Temps'* hostname, not the customer's site. It must not be
        // inherited as the event's site hostname: doing so would break
        // self-referral detection and misreport every keyed event's origin.
        assert_ne!(
            events[0].hostname, "app.not-deployed-by-temps.test",
            "a keyed event must not inherit the Temps server's own hostname"
        );

        test_db.cleanup().await;
    }

    /// Records the target and level of every tracing event emitted while it is
    /// the active subscriber.
    #[derive(Clone, Default)]
    struct CapturedLevels(Arc<std::sync::Mutex<Vec<(String, tracing::Level)>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CapturedLevels {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.0
                .lock()
                .expect("captured-level mutex should not be poisoned")
                .push((
                    event.metadata().target().to_string(),
                    *event.metadata().level(),
                ));
        }
    }

    /// Ingest runs once per page view on every tracked site, so a successful
    /// event must not write INFO lines (one of them used to carry the visitor's
    /// IP address): at production log levels that was several log lines and
    /// their allocations per event.
    #[tokio::test]
    async fn a_recorded_event_logs_nothing_at_info_or_above() {
        use tracing::instrument::WithSubscriber;
        use tracing_subscriber::layer::SubscriberExt;

        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        let captured = CapturedLevels::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key.public_key)
                    .body(Body::from(event_payload().to_string()))
                    .unwrap(),
            )
            .with_subscriber(subscriber)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(stored_events(db.as_ref()).await.len(), 1);
        let events = captured.0.lock().unwrap().clone();
        assert!(
            events.iter().any(|(target, level)| {
                target.starts_with("temps_analytics_events") && *level == tracing::Level::DEBUG
            }),
            "the capture layer must see the handler's debug lines, got {events:?}"
        );
        let loud: Vec<_> = events
            .iter()
            .filter(|(target, level)| {
                target.starts_with("temps_analytics_events") && *level <= tracing::Level::INFO
            })
            .collect();
        assert!(
            loud.is_empty(),
            "a successful event must log only at debug, got {loud:?}"
        );

        test_db.cleanup().await;
    }

    /// The site's real domain reaches the stored event through the payload, not
    /// through `Host`, on the keyed path.
    #[tokio::test]
    async fn keyed_event_ingest_takes_its_hostname_from_the_payload_domain() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        let mut payload = event_payload();
        payload["event_data"] = serde_json::json!({ "domain": "shop.example.com" });

        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    // The Temps server's own hostname, as the browser would
                    // send it on a cross-origin POST.
                    .header("host", "analytics.temps.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key.public_key)
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let events = stored_events(db.as_ref()).await;
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].hostname, "shop.example.com",
            "the customer's own domain must win over the Temps host"
        );

        test_db.cleanup().await;
    }

    /// The SDK actually sends `domain` as a sibling of `event_data`, not
    /// nested inside it (see `Analytics.ts`'s request body construction) —
    /// this is the shape real browser traffic uses, unlike the previous test.
    #[tokio::test]
    async fn keyed_event_ingest_takes_its_hostname_from_the_top_level_domain_field() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        let mut payload = event_payload();
        payload["domain"] = serde_json::json!("shop.example.com");

        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "analytics.temps.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key.public_key)
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let events = stored_events(db.as_ref()).await;
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].hostname, "shop.example.com",
            "the top-level `domain` field the real SDK sends must be folded \
             into event_data so the site's own hostname is stored, not \
             \"localhost\""
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_event_ingest_accepts_the_query_param_fallback() {
        // `navigator.sendBeacon` cannot set headers, so `?temps_key=` is the
        // only way the page-unload event can authenticate.
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/_temps/event?temps_key={}", key.public_key))
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .body(Body::from(event_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(stored_events(db.as_ref()).await.len(), 1);

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn invalid_event_key_returns_401_and_never_falls_back_to_host() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        // The Host *would* resolve. A typo'd key must still be a loud 401
        // rather than silently mis-attributed data.
        insert_test_route(
            &state.route_table,
            "app.example.test",
            Some(project.clone()),
        );

        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", UNKNOWN_KEY)
                    .body(Body::from(event_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(
            stored_events(db.as_ref()).await.is_empty(),
            "a rejected key must not fall through to Host-based resolution"
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn malformed_event_key_returns_401() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        insert_test_route(&state.route_table, "app.example.test", Some(project));

        // A `tk_` admin API key pasted into the analytics header must never be
        // accepted, and must never be looked up against `api_keys` either.
        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", "tk_not_an_analytics_key")
                    .body(Body::from(event_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(stored_events(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn scoped_event_key_enforces_the_origin_allowlist() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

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
                    .uri("/_temps/event")
                    .header("host", "app.example.com")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", public_key);
                if let Some(origin) = origin {
                    builder = builder.header("origin", origin);
                }
                app.oneshot(
                    builder
                        .body(Body::from(event_payload().to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }
        };

        // No Origin at all against a non-empty allowlist.
        assert_eq!(post(None).await, StatusCode::FORBIDDEN);
        // Wrong origin.
        assert_eq!(
            post(Some("https://evil.example.com")).await,
            StatusCode::FORBIDDEN
        );
        assert!(
            stored_events(db.as_ref()).await.is_empty(),
            "rejected origins must not store an event"
        );

        // Matching origin passes.
        assert_eq!(
            post(Some("https://app.example.com")).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(stored_events(db.as_ref()).await.len(), 1);

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn event_key_over_its_rate_limit_returns_429() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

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
                        .uri("/_temps/event")
                        .header("host", "app.example.com")
                        .header("content-type", "application/json")
                        .header("x-temps-analytics-key", public_key)
                        .body(Body::from(event_payload().to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }
        };

        assert_eq!(post().await, StatusCode::NO_CONTENT);
        assert_eq!(post().await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(stored_events(db.as_ref()).await.len(), 1);

        test_db.cleanup().await;
    }

    /// Regression: no key at all must behave exactly as it did before ADR-040 —
    /// resolve from Host, record the event with that project.
    #[tokio::test]
    async fn no_key_still_resolves_the_event_scope_from_host() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        insert_test_route(
            &state.route_table,
            "app.example.test",
            Some(project.clone()),
        );

        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    .body(Body::from(event_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let events = stored_events(db.as_ref()).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].project_id, project.id);
        assert_eq!(events[0].hostname, "app.example.test");

        test_db.cleanup().await;
    }

    /// F-011: the Host-resolved branch is rate limited per project, and a
    /// rejected event is never stored.
    #[tokio::test]
    async fn host_resolved_ingest_over_its_rate_limit_returns_429() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        insert_test_route(
            &state.route_table,
            "app.example.test",
            Some(project.clone()),
        );

        // Exhaust the project's budget directly (in memory) rather than
        // inserting thousands of rows.
        for _ in 0..HOST_RESOLVED_INGEST_RATE_LIMIT_PER_MINUTE {
            assert!(state
                .host_ingest_rate_limiter
                .check(project.id, HOST_RESOLVED_INGEST_RATE_LIMIT_PER_MINUTE));
        }

        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    .body(Body::from(event_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            response.headers().contains_key(header::RETRY_AFTER),
            "the public route's Retry-After stamping must cover this branch too"
        );
        assert!(stored_events(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    /// F-020: the unkeyed branch is subject to the explicit body cap.
    #[tokio::test]
    async fn host_resolved_ingest_over_the_body_limit_is_a_413() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        insert_test_route(&state.route_table, "app.example.test", Some(project));

        let mut payload = event_payload();
        payload["page_title"] = serde_json::json!("a".repeat(EVENT_INGEST_BODY_LIMIT + 1));
        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(stored_events(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    /// Regression: the three no-key rejection shapes are unchanged — empty Host
    /// is 400, an unknown host is 404, and a sandbox/orphan route silently
    /// drops with 204.
    #[tokio::test]
    async fn no_key_rejection_shapes_are_unchanged() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        insert_test_route(&state.route_table, "orphan.example.test", None);

        // Empty Host -> 400.
        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "")
                    .header("content-type", "application/json")
                    .body(Body::from(event_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Unknown host -> 404.
        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "unknown.example.test")
                    .header("content-type", "application/json")
                    .body(Body::from(event_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // Route without a project -> 204, silently dropped.
        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", "orphan.example.test")
                    .header("content-type", "application/json")
                    .body(Body::from(event_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        assert!(stored_events(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    /// The preflight the browser sends before a cross-origin keyed POST must
    /// succeed, and must not advertise credentialed CORS.
    #[tokio::test]
    async fn public_ingest_answers_cors_preflight_without_credentials() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/_temps/event")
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
                "/_temps/event",
                axum::routing::post(|| async { axum::http::StatusCode::TOO_MANY_REQUESTS }),
            )
            .layer(wildcard_ingest_cors());

        let response = tower::ServiceExt::oneshot(
            app,
            axum::http::Request::builder()
                .method("POST")
                .uri("/_temps/event")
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

    // ── gotempsh/temps#1416: unload beacons on keyed cross-origin ingest ──
    //
    // `navigator.sendBeacon` is always credentialed. The SDK now beacons
    // `text/plain` (no preflight); SDKs already in the field beacon
    // `application/json`, which needs a credentialed CORS grant. Both must
    // work, and neither may change the unkeyed path.

    const SITE_ORIGIN: &str = "https://shop.example.com";
    const TEMPS_HOST: &str = "analytics.temps.test";

    async fn mint_key(state: &AppState, project_id: i32, origins: Option<Vec<&str>>) -> String {
        state
            .ingest_key_service
            .create(
                project_id,
                None,
                None,
                origins.map(|list| list.into_iter().map(str::to_string).collect()),
                None,
                None,
            )
            .await
            .expect("minting an ingest key must succeed")
            .public_key
    }

    /// A beacon as a browser sends it: key in the query string, credentialed,
    /// from the customer's site to the Temps host.
    fn beacon(key: &str, content_type: &str, origin: &str, body: String) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/_temps/event?temps_key={key}"))
            .header("host", TEMPS_HOST)
            .header("origin", origin)
            .header("sec-fetch-site", "cross-site")
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap()
    }

    fn keyed_preflight(key: &str, origin: &str) -> Request<Body> {
        Request::builder()
            .method("OPTIONS")
            .uri(format!("/_temps/event?temps_key={key}"))
            .header("host", TEMPS_HOST)
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", "content-type")
            .body(Body::empty())
            .unwrap()
    }

    fn header_value(response: &axum::response::Response, name: &str) -> Option<String> {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    }

    fn assert_credentialed_grant(response: &axum::response::Response, origin: &str) {
        assert_eq!(
            header_value(response, "access-control-allow-origin").as_deref(),
            Some(origin),
            "a credentialed request needs its own origin echoed, never `*`"
        );
        assert_eq!(
            header_value(response, "access-control-allow-credentials").as_deref(),
            Some("true")
        );
        let vary = header_value(response, "vary").unwrap_or_default();
        assert!(
            vary.contains("origin"),
            "Vary must include Origin: {vary:?}"
        );
    }

    fn assert_no_cors_grant(response: &axum::response::Response) {
        assert_eq!(
            header_value(response, "access-control-allow-origin"),
            None,
            "an origin the key rejects must get no ACAO at all"
        );
        assert_eq!(
            header_value(response, "access-control-allow-credentials"),
            None
        );
    }

    macro_rules! test_db_or_skip {
        () => {
            match TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(e) => {
                    println!("Database not available, skipping test: {}", e);
                    return;
                }
            }
        };
    }

    #[tokio::test]
    async fn keyed_text_plain_beacon_is_stored_and_needs_no_preflight() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = mint_key(&state, project.id, Some(vec![SITE_ORIGIN])).await;

        let mut payload = event_payload();
        payload["event_name"] = serde_json::json!("page_leave");
        let response = setup_public_app(state.clone())
            .oneshot(beacon(
                &key,
                "text/plain;charset=UTF-8",
                SITE_ORIGIN,
                payload.to_string(),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        // Not needed by a no-cors beacon, but harmless and consistent.
        assert_credentialed_grant(&response, SITE_ORIGIN);
        let events = stored_events(db.as_ref()).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_name.as_deref(), Some("page_leave"));
        assert_eq!(events[0].project_id, project.id);

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_application_json_beacon_from_an_old_sdk_is_credentialed() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = mint_key(&state, project.id, Some(vec![SITE_ORIGIN])).await;

        // The preflight the browser sends first for an `application/json`
        // beacon. This is the request that used to fail with `*`.
        let preflight = setup_public_app(state.clone())
            .oneshot(keyed_preflight(&key, SITE_ORIGIN))
            .await
            .unwrap();
        assert!(preflight.status().is_success(), "{}", preflight.status());
        assert_credentialed_grant(&preflight, SITE_ORIGIN);
        let methods = header_value(&preflight, "access-control-allow-methods").unwrap_or_default();
        assert!(methods.contains("POST"), "{methods:?}");
        assert!(
            stored_events(db.as_ref()).await.is_empty(),
            "a preflight must never reach the handler"
        );

        let response = setup_public_app(state.clone())
            .oneshot(beacon(
                &key,
                "application/json",
                SITE_ORIGIN,
                event_payload().to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_credentialed_grant(&response, SITE_ORIGIN);
        assert_eq!(stored_events(db.as_ref()).await.len(), 1);

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_preflight_and_beacon_from_a_disallowed_origin_get_no_grant() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = mint_key(&state, project.id, Some(vec![SITE_ORIGIN])).await;
        let stranger = "https://copied-the-key.example.net";

        let preflight = setup_public_app(state.clone())
            .oneshot(keyed_preflight(&key, stranger))
            .await
            .unwrap();
        assert_eq!(preflight.status(), StatusCode::FORBIDDEN);
        assert_no_cors_grant(&preflight);

        // A `text/plain` beacon skips the preflight, so the handler's own
        // allowlist check is what stops it.
        let response = setup_public_app(state.clone())
            .oneshot(beacon(
                &key,
                "text/plain",
                stranger,
                event_payload().to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_no_cors_grant(&response);
        assert!(stored_events(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_preflight_for_a_key_without_an_allowlist_mirrors_the_origin() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = mint_key(&state, project.id, None).await;

        for origin in [SITE_ORIGIN, "http://localhost:5173"] {
            let preflight = setup_public_app(state.clone())
                .oneshot(keyed_preflight(&key, origin))
                .await
                .unwrap();
            assert!(preflight.status().is_success(), "{}", preflight.status());
            assert_credentialed_grant(&preflight, origin);
        }

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_preflight_with_an_unknown_key_keeps_the_wildcard() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        let preflight = setup_public_app(state)
            .oneshot(keyed_preflight(UNKNOWN_KEY, SITE_ORIGIN))
            .await
            .unwrap();
        assert_eq!(
            header_value(&preflight, "access-control-allow-origin").as_deref(),
            Some("*")
        );
        assert_eq!(
            header_value(&preflight, "access-control-allow-credentials"),
            None,
            "an unknown key must never earn a credentialed grant"
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_text_plain_with_invalid_json_is_a_400_and_stores_nothing() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = mint_key(&state, project.id, None).await;

        for (body, expected) in [
            ("{not json".to_string(), StatusCode::BAD_REQUEST),
            // Valid JSON, wrong shape: the same schema validation as JSON.
            (
                r#"{"event_name":"x"}"#.to_string(),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let response = setup_public_app(state.clone())
                .oneshot(beacon(&key, "text/plain", SITE_ORIGIN, body))
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        assert!(stored_events(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_text_plain_over_the_body_limit_is_a_413() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = mint_key(&state, project.id, None).await;

        // The route's explicit cap (`EVENT_INGEST_BODY_LIMIT`) applies to
        // this route, exactly as it does to an `application/json` body — and
        // it is well below axum's 2 MiB default.
        let mut payload = event_payload();
        payload["page_title"] = serde_json::json!("a".repeat(EVENT_INGEST_BODY_LIMIT + 1));
        for content_type in ["text/plain", "application/json"] {
            let response = setup_public_app(state.clone())
                .oneshot(beacon(&key, content_type, SITE_ORIGIN, payload.to_string()))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::PAYLOAD_TOO_LARGE,
                "{content_type}"
            );
        }
        assert!(stored_events(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_text_plain_with_a_bad_key_is_still_a_401() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;

        let response = setup_public_app(state)
            .oneshot(beacon(
                UNKNOWN_KEY,
                "text/plain",
                SITE_ORIGIN,
                event_payload().to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(stored_events(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    /// The unkeyed path takes identity from Temps' cookies, so it must keep
    /// refusing `text/plain` — a simple request any third-party page could
    /// fire with the visitor's cookies attached — and keep its wildcard CORS.
    #[tokio::test]
    async fn unkeyed_ingest_is_unchanged() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        insert_test_route(&state.route_table, "app.example.com", Some(project));

        let unkeyed = |content_type: &'static str| {
            Request::builder()
                .method("POST")
                .uri("/_temps/event")
                .header("host", "app.example.com")
                .header("origin", "https://app.example.com")
                .header("content-type", content_type)
                .body(Body::from(event_payload().to_string()))
                .unwrap()
        };

        let rejected = setup_public_app(state.clone())
            .oneshot(unkeyed("text/plain"))
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(stored_events(db.as_ref()).await.is_empty());

        let accepted = setup_public_app(state.clone())
            .oneshot(unkeyed("application/json"))
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            header_value(&accepted, "access-control-allow-origin").as_deref(),
            Some("*")
        );
        assert_eq!(
            header_value(&accepted, "access-control-allow-credentials"),
            None,
            "the unkeyed path must never become credentialed"
        );
        assert_eq!(stored_events(db.as_ref()).await.len(), 1);

        let preflight = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/_temps/event")
                    .header("host", "app.example.com")
                    .header("origin", "https://elsewhere.example.net")
                    .header("access-control-request-method", "POST")
                    .header("access-control-request-headers", "content-type")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            header_value(&preflight, "access-control-allow-origin").as_deref(),
            Some("*")
        );
        assert_eq!(
            header_value(&preflight, "access-control-allow-credentials"),
            None
        );

        test_db.cleanup().await;
    }

    /// A credentialed cross-origin beacon arrives with whatever cookies the
    /// browser holds for the Temps host. They must not decide identity: any
    /// page holding the public key could otherwise write into the visitor's
    /// real session, and the SDK's never-credentialed `fetch` events would
    /// land on a different session than its unload beacons.
    #[tokio::test]
    async fn cross_origin_keyed_ingest_ignores_temps_cookies() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = mint_key(&state, project.id, None).await;

        let mut payload = event_payload();
        payload["sessionId"] = serde_json::json!("sdk-session-0001");
        let mut request = beacon(&key, "text/plain", SITE_ORIGIN, payload.to_string());
        request.headers_mut().insert(
            TEST_SESSION_COOKIE_HEADER,
            axum::http::HeaderValue::from_static("cookie-session-0001"),
        );

        let response = setup_public_app(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let events = stored_events(db.as_ref()).await;
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].session_id.as_deref(),
            Some("sdk-session-0001"),
            "a cross-origin keyed request must take identity from the payload, never the cookie"
        );

        test_db.cleanup().await;
    }

    /// The same request from the Temps host's own origin keeps preferring the
    /// cookie, as keyed same-origin ingest always has.
    #[tokio::test]
    async fn same_origin_keyed_ingest_still_prefers_temps_cookies() {
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = mint_key(&state, project.id, None).await;

        let mut payload = event_payload();
        payload["sessionId"] = serde_json::json!("sdk-session-0002");
        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/event")
                    .header("host", TEMPS_HOST)
                    .header("origin", format!("https://{TEMPS_HOST}"))
                    .header("sec-fetch-site", "same-origin")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key)
                    .header(TEST_SESSION_COOKIE_HEADER, "cookie-session-0002")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let events = stored_events(db.as_ref()).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].session_id.as_deref(), Some("cookie-session-0002"));

        test_db.cleanup().await;
    }

    /// ADR 109 D3: for a cookieless project the server derives the visitor
    /// and session itself. Ids sent by the browser, cookie or payload, never
    /// decide them, and the same browser stays in one session.
    #[tokio::test]
    async fn cookieless_ingest_ignores_sent_ids_and_derives_its_own() {
        use sea_orm::ConnectionTrait;
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        db.execute_unprepared(&format!(
            "UPDATE projects SET analytics_identity_mode = 'cookieless' WHERE id = {}",
            project.id
        ))
        .await
        .expect("switch the project to cookieless");
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = mint_key(&state, project.id, None).await;

        let send = |user_agent: &'static str| {
            let mut payload = event_payload();
            payload["sessionId"] = serde_json::json!("sdk-session-0003");
            payload["visitorId"] = serde_json::json!("sdk-visitor-0003");
            let mut request = beacon(&key, "application/json", SITE_ORIGIN, payload.to_string());
            let headers = request.headers_mut();
            headers.insert(
                TEST_SESSION_COOKIE_HEADER,
                axum::http::HeaderValue::from_static("cookie-session-0003"),
            );
            headers.insert(
                axum::http::header::USER_AGENT,
                axum::http::HeaderValue::from_static(user_agent),
            );
            request
        };
        const BROWSER_A: &str = "Mozilla/5.0 (X11; Linux x86_64) Firefox/131.0";
        const BROWSER_B: &str = "Mozilla/5.0 (Macintosh) Safari/605.1.15";

        for user_agent in [BROWSER_A, BROWSER_A, BROWSER_B] {
            let response = setup_public_app(state.clone())
                .oneshot(send(user_agent))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
        }

        let events = stored_events(db.as_ref()).await;
        assert_eq!(events.len(), 3);
        for event in &events {
            let session = event.session_id.as_deref().unwrap_or_default();
            assert_ne!(
                session, "sdk-session-0003",
                "the payload id must be ignored"
            );
            assert_ne!(session, "cookie-session-0003", "the cookie must be ignored");
        }
        let mut by_time = events.clone();
        by_time.sort_by_key(|event| event.timestamp);
        assert_eq!(
            by_time[0].session_id, by_time[1].session_id,
            "the same browser stays in one session"
        );
        assert_ne!(by_time[0].session_id, by_time[2].session_id);
        assert_eq!(by_time[0].visitor_id, by_time[1].visitor_id);
        assert_ne!(by_time[0].visitor_id, by_time[2].visitor_id);

        let visitors = temps_entities::visitor::Entity::find()
            .all(db.as_ref())
            .await
            .expect("visitors");
        assert_eq!(visitors.len(), 2);
        for visitor in visitors {
            assert!(
                visitor
                    .visitor_id
                    .starts_with(temps_analytics::cookieless::COOKIELESS_VISITOR_PREFIX),
                "a cookieless visitor id is derived, not taken from the browser: {}",
                visitor.visitor_id
            );
        }

        test_db.cleanup().await;
    }

    /// A cookieless project's visitor rows are created by ingest alone: the
    /// proxy sets no cookie and writes no row for it. On the project's own
    /// host a spike of first visits therefore must not stop at the budget for
    /// ids a client can choose, or every visit beyond it is stored without a
    /// visitor and left out of the visitor counts. A request with an ingest
    /// key keeps that budget, as before.
    #[tokio::test]
    async fn a_cookieless_projects_own_host_links_every_first_visit_of_a_spike() {
        use crate::services::MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE;
        use sea_orm::{ConnectionTrait, PaginatorTrait};
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let mut project = insert_test_project(db.as_ref()).await;
        db.execute_unprepared(&format!(
            "UPDATE projects SET analytics_identity_mode = 'cookieless' WHERE id = {}",
            project.id
        ))
        .await
        .expect("switch the project to cookieless");
        project.analytics_identity_mode =
            temps_entities::analytics_identity_mode::AnalyticsIdentityMode::Cookieless;
        let project_id = project.id;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        insert_test_route(&state.route_table, "app.example.test", Some(project));

        // Each browser is a first visit: the derived id differs by user agent.
        let browser = |n: i32| format!("Mozilla/5.0 (X11; Linux x86_64) Firefox/{}.0", 100 + n);
        let spike = MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE + 5;
        for n in 0..spike {
            let response = setup_public_app(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/_temps/event")
                        .header("host", "app.example.test")
                        .header("content-type", "application/json")
                        .header("user-agent", browser(n))
                        .body(Body::from(event_payload().to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(response.status().is_success(), "first visit {n}");
        }

        let events = stored_events(db.as_ref()).await;
        assert_eq!(events.len(), spike as usize);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.visitor_id.is_none())
                .count(),
            0,
            "a first visit beyond the client budget was stored without its visitor"
        );
        let visitors = || async {
            temps_entities::visitor::Entity::find()
                .filter(temps_entities::visitor::Column::ProjectId.eq(project_id))
                .count(db.as_ref())
                .await
                .expect("count visitors")
        };
        assert_eq!(visitors().await, spike as u64);

        // The same project through an ingest key: the client budget, which
        // the spike left untouched, admits its full size and then refuses.
        let key = mint_key(&state, project_id, None).await;
        for n in 0..=MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE {
            let mut request = beacon(
                &key,
                "application/json",
                SITE_ORIGIN,
                event_payload().to_string(),
            );
            request.headers_mut().insert(
                axum::http::header::USER_AGENT,
                axum::http::HeaderValue::from_str(&browser(1_000 + n)).expect("user agent"),
            );
            let response = setup_public_app(state.clone())
                .oneshot(request)
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "keyed visit {n}");
        }
        assert_eq!(
            visitors().await,
            (spike + MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE) as u64,
            "keyed ingest creates visitors up to the client budget and no further"
        );
        let unlinked = stored_events(db.as_ref())
            .await
            .iter()
            .filter(|event| event.visitor_id.is_none())
            .count();
        assert_eq!(unlinked, 1, "the keyed visit over the client budget");

        test_db.cleanup().await;
    }

    fn identify_request(key: &str, body: serde_json::Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/_temps/identify?temps_key={key}"))
            .header("host", TEMPS_HOST)
            .header("origin", SITE_ORIGIN)
            .header("sec-fetch-site", "cross-site")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn identify_outcome(response: axum::response::Response) -> serde_json::Value {
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json answer")
    }

    /// ADR 109 D4: the browser labels the visitor its request resolves to,
    /// and a cookieless project stores nothing.
    #[tokio::test]
    async fn browser_identify_labels_the_requesting_visitor_and_never_a_cookieless_one() {
        use sea_orm::ConnectionTrait;
        let mut test_db: TestDatabase = test_db_or_skip!();
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = mint_key(&state, project.id, None).await;

        // The visitor exists once it has sent an event.
        let mut payload = event_payload();
        payload["visitorId"] = serde_json::json!("sdk-visitor-0101");
        let response = setup_public_app(state.clone())
            .oneshot(beacon(
                &key,
                "application/json",
                SITE_ORIGIN,
                payload.to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let identify = |body: serde_json::Value| {
            let state = state.clone();
            let request = identify_request(&key, body);
            async move { setup_public_app(state).oneshot(request).await.unwrap() }
        };
        let answer = identify_outcome(
            identify(serde_json::json!({
                "user_id": "u_9",
                "traits": {"plan": "pro"},
                "visitor_id": "sdk-visitor-0101"
            }))
            .await,
        )
        .await;
        assert_eq!(answer["outcome"], "updated", "{answer}");
        assert_eq!(answer["applied"], true);

        let visitor = temps_entities::visitor::Entity::find()
            .filter(temps_entities::visitor::Column::VisitorId.eq("sdk-visitor-0101"))
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("visitor");
        assert_eq!(visitor.user_id.as_deref(), Some("u_9"));
        assert_eq!(
            visitor.identity_source,
            Some(temps_entities::visitor_identity_source::VisitorIdentitySource::Browser)
        );
        assert_eq!(
            visitor.trait_sources,
            Some(serde_json::json!({"plan": "browser"}))
        );

        // A visitor that never sent an event is not created by identify.
        let unknown = identify_outcome(
            identify(serde_json::json!({"user_id": "u_9", "visitor_id": "sdk-visitor-0102"})).await,
        )
        .await;
        assert_eq!(unknown["outcome"], "visitor_not_found");

        // An empty user id is refused before anything is read.
        let empty =
            identify(serde_json::json!({"user_id": " ", "visitor_id": "sdk-visitor-0101"})).await;
        assert_eq!(empty.status(), StatusCode::BAD_REQUEST);

        // Cookieless: nothing is stored, whatever the browser sends.
        db.execute_unprepared(&format!(
            "UPDATE projects SET analytics_identity_mode = 'cookieless' WHERE id = {}",
            project.id
        ))
        .await
        .expect("switch the project to cookieless");
        state
            .cookieless_identity
            .forget_identity_mode(project.id)
            .await;
        let cookieless = identify_outcome(
            identify(serde_json::json!({
                "user_id": "u_other",
                "traits": {"email": "someone@example.com"},
                "visitor_id": "sdk-visitor-0101"
            }))
            .await,
        )
        .await;
        assert_eq!(cookieless["outcome"], "cookieless_project");
        assert_eq!(cookieless["applied"], false);
        let unchanged = temps_entities::visitor::Entity::find_by_id(visitor.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("visitor");
        assert_eq!(unchanged.user_id.as_deref(), Some("u_9"));
        assert_eq!(
            unchanged.custom_data,
            Some(serde_json::json!({"plan": "pro"}))
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn reset_expires_both_tracking_cookies() {
        let response = reset_browser_identity(Extension(test_request_metadata(
            &axum::http::HeaderMap::new(),
        )))
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let cookies: Vec<String> = response
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok().map(str::to_string))
            .collect();
        assert_eq!(cookies.len(), 2);
        for (cookie, name) in cookies.iter().zip(["_temps_visitor_id", "_temps_sid"]) {
            assert!(cookie.starts_with(&format!("{name}=;")), "{cookie}");
            assert!(
                cookie.contains("Max-Age=0") && cookie.contains("Path=/"),
                "{cookie}"
            );
        }
        assert!(expired_tracking_cookies(true)
            .iter()
            .all(|cookie| cookie.ends_with("; Secure")));
    }

    /// #2492: PostgreSQL cannot store a NUL, in `text` or in `jsonb`. An
    /// event carrying one, in any field, is a 400 naming the field, and
    /// nothing is stored.
    #[tokio::test]
    async fn an_event_with_a_nul_in_any_field_is_a_400_naming_it() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_test_project(db.as_ref()).await;
        let (_app, state, _crypto) = setup_test_app(db.clone()).await;
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        let cases = [
            (
                "event_name",
                r#"{"event_name":"a\u0000b","event_data":{},"request_path":"/","request_query":""}"#,
            ),
            (
                "request_path",
                r#"{"event_name":"x","event_data":{},"request_path":"/a\u0000b","request_query":""}"#,
            ),
            (
                "event_data.k",
                r#"{"event_name":"x","event_data":{"k":"v\u0000w"},"request_path":"/","request_query":""}"#,
            ),
        ];
        for (field, body) in cases {
            let response = setup_public_app(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/_temps/event")
                        .header("host", "app.not-deployed-by-temps.test")
                        .header("content-type", "application/json")
                        .header("x-temps-analytics-key", &key.public_key)
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let problem: serde_json::Value =
                serde_json::from_slice(&bytes).expect("Problem Details");
            assert_eq!(problem["field"], field);
        }
        assert!(stored_events(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }
}
