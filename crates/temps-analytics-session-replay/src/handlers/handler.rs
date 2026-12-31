// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::types::AppState;
use crate::services::service::{
    Screen, SessionMetadata, SessionReplayError, SessionReplayInfo, SessionReplayWithEvents,
    SessionReplayWithVisitor, Viewport,
};
use axum::{
    extract::{DefaultBodyLimit, Path, Query, RawQuery, State},
    http::{
        header::{self, HeaderMap},
        StatusCode,
    },
    response::Json,
    routing::{get, post, put},
    Extension, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_analytics::ingest_keys::{
    extract_analytics_key, keyed_ingest_cors, resolve_client_identity, resolve_keyed_ingest_scope,
    stamp_retry_after_on_rate_limited, wildcard_ingest_cors, IngestBranch, IngestJson,
    KeyedIngestCors,
};
use temps_authz::{
    deny_deployment_token, permission_guard, project_access_guard, project_scope_guard, RequireAuth,
};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::{RequestMetadata, UtcDateTime};
use tracing::debug;
use utoipa::{OpenApi, ToSchema};

/// OpenAPI documentation for session replay endpoints
#[derive(OpenApi)]
#[openapi(
    paths(
        get_visitor_sessions,
        get_session_replay,
        get_session_replay_events,
        update_session_duration,
        delete_session_replay,
        add_events,
        get_project_session_replays,
        init_session_replay,
        add_session_replay_events
    ),
    components(
        schemas(
            GetVisitorSessionsQuery,
            GetVisitorSessionsResponse,
            GetSessionReplayResponse,
            UpdateSessionDurationRequest,
            UpdateSessionDurationResponse,
            SessionReplayInfoDto,
            SessionEventDto,
            SessionReplayWithEventsDto,
            SessionReplayWithVisitorDto,
            ErrorResponse,
            AddEventsRequest,
            AddEventsResponse,
            GetProjectSessionReplaysQuery,
            GetProjectSessionReplaysResponse,
            SessionReplayInitRequest,
            SessionReplayInitResponse,
            SessionReplayEventsRequest
        )
    ),
    tags(
        (name = "Analytics", description = "Analytics and session replay management")
    )
)]
pub struct SessionReplayApiDoc;

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct GetProjectSessionReplaysQuery {
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub page: Option<u64>,
    pub per_page: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct GetProjectSessionReplaysResponse {
    pub sessions: Vec<SessionReplayWithVisitorDto>,
    pub page: u64,
    pub per_page: u64,
    pub total_count: u64,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct GetVisitorSessionsQuery {
    pub page: Option<u64>,
    pub per_page: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct GetVisitorSessionsResponse {
    pub sessions: Vec<SessionReplayWithVisitorDto>,
    pub page: u64,
    pub per_page: u64,
    pub total_count: usize,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct GetSessionReplayResponse {
    pub session: SessionReplayWithVisitorDto,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateSessionDurationRequest {
    pub duration: i32,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateSessionDurationResponse {
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct SessionReplayInfoDto {
    pub id: String,
    pub visitor_id: i32,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub created_at: Option<UtcDateTime>,
    pub user_agent: Option<String>,
    pub viewport_width: Option<i32>,
    pub viewport_height: Option<i32>,
    pub screen_width: Option<i32>,
    pub screen_height: Option<i32>,
    pub language: Option<String>,
    pub timezone: Option<String>,
    pub url: Option<String>,
    pub duration: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct SessionEventDto {
    pub id: i32,
    pub session_id: i32,
    pub data: serde_json::Value,
    pub timestamp: i64,
    pub event_type: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct SessionReplayWithEventsDto {
    pub session: SessionReplayWithVisitorDto,
    pub events: Vec<SessionEventDto>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct SessionReplayWithVisitorDto {
    pub id: i32,
    pub session_replay_id: String,
    pub visitor_id: i32,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub created_at: Option<UtcDateTime>,
    pub user_agent: Option<String>,
    pub viewport_width: Option<i32>,
    pub viewport_height: Option<i32>,
    pub screen_width: Option<i32>,
    pub screen_height: Option<i32>,
    pub language: Option<String>,
    pub timezone: Option<String>,
    pub url: Option<String>,
    pub duration: Option<i32>,
    // Parsed user agent fields
    pub browser: Option<String>,
    pub browser_version: Option<String>,
    pub operating_system: Option<String>,
    pub operating_system_version: Option<String>,
    pub device_type: Option<String>,
    // Visitor info merged
    pub visitor_uuid: String,
    pub visitor_project_id: i32,
    pub visitor_environment_id: Option<i32>,
    #[schema(value_type = String, format = DateTime)]
    pub visitor_first_seen: UtcDateTime,
    #[schema(value_type = String, format = DateTime)]
    pub visitor_last_seen: UtcDateTime,
    pub visitor_is_crawler: bool,
    pub visitor_crawler_name: Option<String>,
    pub visitor_custom_data: Option<serde_json::Value>,
    // Geolocation fields
    pub visitor_city: Option<String>,
    pub visitor_country: Option<String>,
    pub visitor_country_code: Option<String>,
    pub visitor_region: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ErrorResponse {
    pub error: String,
    pub details: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AddEventsRequest {
    pub events: String, // Base64 encoded, compressed events
    /// Client-generated id, stable across retries of the same batch. When
    /// present the append is idempotent; omitted, delivery is at-least-once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AddEventsResponse {
    pub event_count: usize,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionReplayInitRequest {
    pub session_id: String,
    /// Client-generated visitor id, used only when the request carries no
    /// Temps-issued `_temps_visitor_id` cookie — i.e. Temps is used purely as
    /// an analytics backend for an app it doesn't deploy/proxy (gotempsh/temps#848).
    /// The SDK already sends this today via `getSessionMetadata()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visitor_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_depth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewport_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewport_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct SessionReplayInitResponse {
    pub session_id: String,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionReplayEventsRequest {
    pub session_id: String,
    pub events: String, // Base64 encoded, compressed events
    /// Client-generated id, stable across retries of the same batch. When
    /// present the append is idempotent; omitted, delivery is at-least-once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
}

impl From<SessionReplayInfo> for SessionReplayInfoDto {
    fn from(info: SessionReplayInfo) -> Self {
        Self {
            id: info.session_replay_id,
            visitor_id: info.visitor_id,
            created_at: info.created_at,
            user_agent: info.user_agent,
            viewport_width: info.viewport_width,
            viewport_height: info.viewport_height,
            screen_width: info.screen_width,
            screen_height: info.screen_height,
            language: info.language,
            timezone: info.timezone,
            url: info.url,
            duration: info.duration,
        }
    }
}

impl From<SessionReplayWithEvents> for SessionReplayWithEventsDto {
    fn from(replay: SessionReplayWithEvents) -> Self {
        // Convert SessionReplayInfo to SessionReplayWithVisitor for the DTO
        let session_with_visitor = SessionReplayWithVisitor {
            id: replay.session.id,
            visitor_internal_id: replay.session.visitor.id,
            visitor_user_agent: replay.session.visitor.user_agent,
            session_replay_id: replay.session.session_replay_id,
            visitor_id: replay.session.visitor_id,
            created_at: replay.session.created_at,
            user_agent: replay.session.user_agent,
            viewport_width: replay.session.viewport_width,
            viewport_height: replay.session.viewport_height,
            screen_width: replay.session.screen_width,
            screen_height: replay.session.screen_height,
            language: replay.session.language,
            timezone: replay.session.timezone,
            url: replay.session.url,
            duration: replay.session.duration,
            // These fields would need to be fetched from DB or set to defaults
            browser: None,
            browser_version: None,
            operating_system: None,
            operating_system_version: None,
            device_type: None,
            // Visitor info from the nested visitor
            visitor_uuid: replay.session.visitor.visitor_id,
            visitor_project_id: replay.session.visitor.project_id,
            visitor_environment_id: replay.session.visitor.environment_id,
            visitor_first_seen: replay.session.visitor.first_seen,
            visitor_last_seen: replay.session.visitor.last_seen,
            visitor_is_crawler: replay.session.visitor.is_crawler,
            visitor_crawler_name: replay.session.visitor.crawler_name,
            visitor_custom_data: replay.session.visitor.custom_data,
            // Geolocation not available through this path
            visitor_city: None,
            visitor_country: None,
            visitor_country_code: None,
            visitor_region: None,
        };

        Self {
            session: session_with_visitor.into(),
            events: replay
                .events
                .into_iter()
                .map(|event| SessionEventDto {
                    id: event.id,
                    session_id: event.session_id,
                    data: event.data,
                    timestamp: event.timestamp,
                    event_type: event.event_type,
                })
                .collect(),
        }
    }
}

impl From<SessionReplayWithVisitor> for SessionReplayWithVisitorDto {
    fn from(replay: SessionReplayWithVisitor) -> Self {
        Self {
            id: replay.id,
            session_replay_id: replay.session_replay_id,
            visitor_id: replay.visitor_id,
            created_at: replay.created_at,
            user_agent: replay.user_agent,
            viewport_width: replay.viewport_width,
            viewport_height: replay.viewport_height,
            screen_width: replay.screen_width,
            screen_height: replay.screen_height,
            language: replay.language,
            timezone: replay.timezone,
            url: replay.url,
            duration: replay.duration,
            // Parsed user agent fields
            browser: replay.browser,
            browser_version: replay.browser_version,
            operating_system: replay.operating_system,
            operating_system_version: replay.operating_system_version,
            device_type: replay.device_type,
            // Visitor info merged
            visitor_uuid: replay.visitor_uuid,
            visitor_project_id: replay.visitor_project_id,
            visitor_environment_id: replay.visitor_environment_id,
            visitor_first_seen: replay.visitor_first_seen,
            visitor_last_seen: replay.visitor_last_seen,
            visitor_is_crawler: replay.visitor_is_crawler,
            visitor_crawler_name: replay.visitor_crawler_name,
            visitor_custom_data: replay.visitor_custom_data,
            // Geolocation fields
            visitor_city: replay.visitor_city,
            visitor_country: replay.visitor_country,
            visitor_country_code: replay.visitor_country_code,
            visitor_region: replay.visitor_region,
        }
    }
}

impl From<SessionReplayError> for Problem {
    fn from(error: SessionReplayError) -> Self {
        let (status, message) = match &error {
            SessionReplayError::VisitorNotFound(_) => (StatusCode::NOT_FOUND, "Visitor not found"),
            SessionReplayError::SessionNotFound(_) => (StatusCode::NOT_FOUND, "Session not found"),
            SessionReplayError::InvalidVisitorId { .. } => {
                (StatusCode::BAD_REQUEST, "Invalid visitor id")
            }
            SessionReplayError::VisitorCreationRateLimited { .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "Visitor creation rate limit exceeded",
            ),
            // Cross-project access attempts are surfaced as 404 to avoid
            // disclosing the existence of sessions belonging to other tenants.
            SessionReplayError::CrossProjectAccess { .. } => {
                (StatusCode::NOT_FOUND, "Session not found")
            }
            SessionReplayError::InvalidPackedData(_) => {
                (StatusCode::BAD_REQUEST, "Invalid packed data")
            }
            SessionReplayError::DecompressionError(_) => {
                (StatusCode::BAD_REQUEST, "Decompression failed")
            }
            SessionReplayError::JsonError(_) => (StatusCode::BAD_REQUEST, "Invalid JSON data"),
            SessionReplayError::Base64Error(_) => {
                (StatusCode::BAD_REQUEST, "Invalid base64 encoding")
            }
            SessionReplayError::Database(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Database error")
            }
            SessionReplayError::IoError(_) => (StatusCode::INTERNAL_SERVER_ERROR, "IO error"),
            SessionReplayError::InvalidBatchId { .. } => {
                (StatusCode::BAD_REQUEST, "Invalid batch id")
            }
            SessionReplayError::BatchTooLarge { .. } => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "Session replay batch too large",
            ),
        };

        ErrorBuilder::new(status)
            .title(message)
            .detail(error.to_string())
            .build()
    }
}

/// Get session replays for a project
#[utoipa::path(
    get,
    path = "/session-replays",
    params(
        ("project_id" = i32, Query, description = "Project ID"),
        ("environment_id" = Option<i32>, Query, description = "Environment ID (optional)"),
        ("page" = Option<u64>, Query, description = "Page number (1-based)"),
        ("per_page" = Option<u64>, Query, description = "Items per page")
    ),
    responses(
        (status = 200, description = "Session replays retrieved successfully", body = GetProjectSessionReplaysResponse),
        (status = 400, description = "Bad request", body = ErrorResponse),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    tag = "Analytics",
    security(("bearer_auth" = []))
)]
pub async fn get_project_session_replays(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<GetProjectSessionReplaysQuery>,
) -> Result<Json<GetProjectSessionReplaysResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, query.project_id);
    project_access_guard!(auth, query.project_id, state.project_access_checker);

    debug!("Getting session replays for project: {}", query.project_id);

    let page = query.page.unwrap_or(1);
    let per_page = query.per_page.unwrap_or(50).clamp(1, 100);

    match state
        .session_replay_service
        .get_sessions_for_project(query.project_id, query.environment_id, page, per_page)
        .await
    {
        Ok((sessions, total_count)) => {
            let sessions_dto: Vec<SessionReplayWithVisitorDto> =
                sessions.into_iter().map(Into::into).collect();

            Ok(Json(GetProjectSessionReplaysResponse {
                sessions: sessions_dto,
                page,
                per_page,
                total_count,
            }))
        }
        Err(e) => Err(e.into()),
    }
}

/// Get session replays for a visitor
#[utoipa::path(
    get,
    path = "/visitors/{visitor_id}/session-replays",
    params(
        ("visitor_id" = i32, Path, description = "Visitor ID"),
        ("page" = Option<u64>, Query, description = "Page number (1-based)"),
        ("per_page" = Option<u64>, Query, description = "Items per page")
    ),
    responses(
        (status = 200, description = "Session replays retrieved successfully", body = GetVisitorSessionsResponse),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    tag = "Analytics",
    security(("bearer_auth" = []))
)]
pub async fn get_visitor_sessions(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(visitor_id): Path<i32>,
    Query(query): Query<GetVisitorSessionsQuery>,
) -> Result<Json<GetVisitorSessionsResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    // No project_id is available on this route (only visitor_id) — deny
    // project-scoped deployment tokens outright rather than skip scoping.
    deny_deployment_token!(auth);
    // Resolve the project this visitor belongs to so team scoping applies:
    // without it, any holder of instance-wide AnalyticsRead could read
    // another team's visitors by walking visitor ids.
    let project_id = state
        .session_replay_service
        .project_id_for_visitor(visitor_id)
        .await?;
    project_access_guard!(auth, project_id, state.project_access_checker);

    debug!("Getting session replays for visitor: {}", visitor_id);

    let page = query.page.unwrap_or(1);
    let per_page = query.per_page.unwrap_or(50).clamp(1, 100);

    match state
        .session_replay_service
        .get_sessions_for_visitor(visitor_id, page, per_page)
        .await
    {
        Ok(sessions) => {
            let total_count = sessions.len();
            let sessions_dto: Vec<SessionReplayWithVisitorDto> =
                sessions.into_iter().map(Into::into).collect();

            Ok(Json(GetVisitorSessionsResponse {
                sessions: sessions_dto,
                page,
                per_page,
                total_count,
            }))
        }
        Err(e) => Err(e.into()),
    }
}

/// Get session replay data with visitor info (without events)
#[utoipa::path(
    get,
    path = "/visitors/{visitor_id}/session-replays/{session_id}",
    params(
        ("visitor_id" = i32, Path, description = "Visitor ID"),
        ("session_id" = i32, Path, description = "Session ID")
    ),
    responses(
        (status = 200, description = "Session replay retrieved successfully", body = GetSessionReplayResponse),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 404, description = "Session not found", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    tag = "Analytics",
    security(("bearer_auth" = []))
)]
pub async fn get_session_replay(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((visitor_id, session_id)): Path<(i32, i32)>,
) -> Result<Json<GetSessionReplayResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    deny_deployment_token!(auth);
    let project_id = state
        .session_replay_service
        .project_id_for_session_pk(session_id)
        .await?;
    project_access_guard!(auth, project_id, state.project_access_checker);

    debug!(
        "Getting session replay: {} for visitor: {}",
        session_id, visitor_id
    );

    match state
        .session_replay_service
        .get_session_replay_without_events(session_id)
        .await
    {
        Ok(session_replay) => Ok(Json(GetSessionReplayResponse {
            session: session_replay.into(),
        })),
        Err(e) => Err(e.into()),
    }
}

/// Get session replay events (with session and visitor metadata)
#[utoipa::path(
    get,
    path = "/visitors/{visitor_id}/session-replays/{session_id}/events",
    params(
        ("visitor_id" = i32, Path, description = "Visitor ID"),
        ("session_id" = i32, Path, description = "Session ID")
    ),
    responses(
        (status = 200, description = "Session replay with events retrieved successfully", body = SessionReplayWithEventsDto),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 404, description = "Session not found", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    tag = "Analytics",
    security(("bearer_auth" = []))
)]
pub async fn get_session_replay_events(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((visitor_id, session_id)): Path<(i32, i32)>,
) -> Result<Json<SessionReplayWithEventsDto>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    deny_deployment_token!(auth);
    let project_id = state
        .session_replay_service
        .project_id_for_session_pk(session_id)
        .await?;
    project_access_guard!(auth, project_id, state.project_access_checker);

    debug!(
        "Getting session replay events: {} for visitor: {}",
        session_id, visitor_id
    );

    match state
        .session_replay_service
        .get_session_replay(session_id)
        .await
    {
        Ok(session_replay_with_events) => Ok(Json(session_replay_with_events.into())),
        Err(e) => Err(e.into()),
    }
}

/// Update session duration
#[utoipa::path(
    put,
    path = "/visitors/{visitor_id}/session-replays/{session_id}/duration",
    params(
        ("visitor_id" = i32, Path, description = "Visitor ID"),
        ("session_id" = String, Path, description = "Session ID")
    ),
    request_body = UpdateSessionDurationRequest,
    responses(
        (status = 200, description = "Session duration updated successfully", body = UpdateSessionDurationResponse),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 404, description = "Session not found", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    tag = "Analytics",
    security(("bearer_auth" = []))
)]
pub async fn update_session_duration(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((visitor_id, session_id)): Path<(i32, String)>,
    Json(request): Json<UpdateSessionDurationRequest>,
) -> Result<Json<UpdateSessionDurationResponse>, Problem> {
    permission_guard!(auth, AnalyticsWrite);
    deny_deployment_token!(auth);
    let project_id = state
        .session_replay_service
        .project_id_for_session_replay_id(&session_id)
        .await?;
    project_access_guard!(auth, project_id, state.project_access_checker);

    debug!(
        "Updating duration for session: {} for visitor: {}",
        session_id, visitor_id
    );

    match state
        .session_replay_service
        .update_session_duration(&session_id, request.duration)
        .await
    {
        Ok(()) => Ok(Json(UpdateSessionDurationResponse {
            message: "Session duration updated successfully".to_string(),
        })),
        Err(e) => Err(e.into()),
    }
}

/// Delete a session replay
#[utoipa::path(
    delete,
    path = "/visitors/{visitor_id}/session-replays/{session_id}",
    params(
        ("visitor_id" = i32, Path, description = "Visitor ID"),
        ("session_id" = String, Path, description = "Session ID")
    ),
    responses(
        (status = 200, description = "Session replay deleted successfully"),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 404, description = "Session not found", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    tag = "Analytics",
    security(("bearer_auth" = []))
)]
pub async fn delete_session_replay(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((visitor_id, session_id)): Path<(i32, String)>,
) -> Result<StatusCode, Problem> {
    permission_guard!(auth, AnalyticsWrite);
    deny_deployment_token!(auth);
    let project_id = state
        .session_replay_service
        .project_id_for_session_replay_id(&session_id)
        .await?;
    project_access_guard!(auth, project_id, state.project_access_checker);

    debug!(
        "Deleting session replay: {} for visitor: {}",
        session_id, visitor_id
    );

    match state
        .session_replay_service
        .delete_session_replay(&session_id)
        .await
    {
        Ok(()) => Ok(StatusCode::OK),
        Err(e) => Err(e.into()),
    }
}

/// Add events to an existing session
#[utoipa::path(
    post,
    path = "/visitors/{visitor_id}/session-replays/{session_id}/events",
    params(
        ("visitor_id" = i32, Path, description = "Visitor ID"),
        ("session_id" = String, Path, description = "Session ID")
    ),
    request_body = AddEventsRequest,
    responses(
        (status = 200, description = "Events added successfully", body = AddEventsResponse),
        (status = 400, description = "Bad request", body = ErrorResponse),
        (status = 401, description = "Authentication required", body = ErrorResponse),
        (status = 403, description = "Insufficient permissions", body = ErrorResponse),
        (status = 404, description = "Session not found", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    tag = "Analytics",
    security(("bearer_auth" = []))
)]
pub async fn add_events(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((visitor_id, session_id)): Path<(i32, String)>,
    Json(request): Json<AddEventsRequest>,
) -> Result<Json<AddEventsResponse>, Problem> {
    permission_guard!(auth, AnalyticsWrite);
    deny_deployment_token!(auth);

    debug!(
        "Adding events to session: {} for visitor: {}",
        session_id, visitor_id
    );

    // Resolve the project that owns this session so that add_session_events
    // can enforce the project-ownership check consistently across both the
    // public ingest path and the admin path.
    let project_id = state
        .session_replay_service
        .get_project_id_for_session(&session_id)
        .await
        .map_err(Problem::from)?;
    // Sixth handler on this route group keyed by session id rather than
    // project id — same scoping gap as the five reads, and this one writes.
    project_access_guard!(auth, project_id, state.project_access_checker);

    match state
        .session_replay_service
        .add_session_events(
            project_id,
            &session_id,
            &request.events,
            request.batch_id.as_deref(),
        )
        .await
    {
        Ok(event_count) => Ok(Json(AddEventsResponse {
            event_count,
            message: format!("Successfully added {} events", event_count),
        })),
        Err(e) => Err(e.into()),
    }
}

/// Initialize session replay with metadata
#[utoipa::path(
    post,
    path = "/_temps/session-replay/init",
    request_body = SessionReplayInitRequest,
    params(
        ("x-temps-analytics-key" = Option<String>, Header, description = "Analytics ingest key (ADR-040), `pa_` followed by 64 hex characters. An alternative to Host-based project resolution, for apps Temps does not deploy and which therefore have no route-table entry. When present it takes precedence and the Host header is not consulted for resolution; a key that does not resolve to an active row is a 401, never a fallback to Host. The value is public by design — it ships in client JS — and is write-only: it grants analytics ingest for one project (optionally one environment) and nothing else."),
        ("temps_key" = Option<String>, Query, description = "Query-string fallback for the analytics ingest key, for clients that cannot set custom headers (`navigator.sendBeacon`). Consulted only when the `x-temps-analytics-key` header is absent; identical precedence and error semantics.")
    ),
    responses(
        (status = 201, description = "Session initialized successfully", body = SessionReplayInitResponse),
        (status = 400, description = "Bad request", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    tag = "Analytics"
)]
pub async fn init_session_replay(
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    IngestJson(request): IngestJson<SessionReplayInitRequest>,
) -> Result<(StatusCode, Json<SessionReplayInitResponse>), Problem> {
    debug!(
        "Initializing session replay for session: {}",
        request.session_id
    );

    // ADR-040 §3. Resolved before the payload checks below so a bad credential
    // is answered as such, and so an invalid key can never fall through to the
    // `Host` path. The no-key branch is untouched: when no key is presented
    // this resolves to `None` and the original ordering (visitor check, then
    // route table) stands exactly as before.
    let keyed_scope = match extract_analytics_key(&headers, raw_query.as_deref()) {
        Some(key) => {
            let origin = headers
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok());
            Some(
                resolve_keyed_ingest_scope(
                    state.ingest_key_service.as_ref(),
                    state.ingest_rate_limiter.as_ref(),
                    &key,
                    origin,
                )
                .await?,
            )
        }
        None => None,
    };
    let branch = if keyed_scope.is_some() {
        IngestBranch::keyed(&headers)
    } else {
        IngestBranch::HostResolved
    };

    // ADR 109 D3: a replay needs an id stored on the device, which a
    // cookieless project never has. Checked before the visitor check, so an
    // outdated tracker is told why rather than to send a visitor id.
    refuse_cookieless_replay(
        &state,
        keyed_scope.as_ref().map(|scope| scope.project_id),
        &metadata.host,
        &request.session_id,
    )
    .await?;

    // Only reject the request if the client sent neither a cookie nor a
    // fallback id, which means it's an SDK version too old to generate one
    // (or, on the Host-resolved branch, that no cookie is present at all —
    // the fallback id is never trusted there; see `resolve_client_identity`).
    let visitor_id = resolve_client_identity(
        metadata.visitor_id_cookie,
        request.visitor_id.clone(),
        branch,
    )
    .ok_or_else(|| {
        ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Visitor ID is required")
            .detail(
                "No _temps_visitor_id cookie and no visitorId in the request body. \
                     Update the Temps analytics SDK to a version that sends a \
                     client-generated visitorId fallback.",
            )
            .build()
    })?;

    // A resolved key replaces Host-based resolution outright (ADR-040 §3); the
    // route table is not consulted at all in that case.
    let (project_id, environment_id, deployment_id) = match keyed_scope {
        Some(scope) => {
            debug!(
                "Resolved analytics ingest key {} to project={}, env={:?}, deploy={:?}",
                scope.key_id, scope.project_id, scope.environment_id, scope.deployment_id
            );
            (scope.project_id, scope.environment_id, scope.deployment_id)
        }
        // Resolve project, environment, and deployment from route table
        None => match state.route_table.get_route(&metadata.host) {
            Some(route_info) => {
                let Some(project) = route_info.project.as_ref() else {
                    return Err(ErrorBuilder::new(StatusCode::NOT_FOUND)
                        .title("No project associated with host")
                        .detail(format!(
                            "Host {} resolved but has no project (sandbox/orphan route)",
                            metadata.host
                        ))
                        .build());
                };
                let project_id = project.id;
                let environment_id = route_info.environment.as_ref().map(|e| e.id);
                let deployment_id = route_info.deployment.as_ref().map(|d| d.id);

                debug!(
                    "Resolved host {} to project={}, env={:?}, deploy={:?}",
                    metadata.host, project_id, environment_id, deployment_id
                );

                (project_id, environment_id, deployment_id)
            }
            None => {
                return Err(ErrorBuilder::new(StatusCode::NOT_FOUND)
                    .title("Host not found in route table")
                    .detail(format!("Host {} not found", metadata.host))
                    .build());
            }
        },
    };

    let session_metadata = SessionMetadata {
        visitor_id,
        user_agent: request.user_agent.unwrap_or_else(|| "Unknown".to_string()),
        language: request.language.unwrap_or_else(|| "en".to_string()),
        timezone: request.timezone.unwrap_or_else(|| "UTC".to_string()),
        screen: Screen {
            width: request.screen_width.unwrap_or(1920),
            height: request.screen_height.unwrap_or(1080),
            color_depth: request.color_depth.unwrap_or(24),
        },
        viewport: Viewport {
            width: request.viewport_width.unwrap_or(1200),
            height: request.viewport_height.unwrap_or(800),
        },
        timestamp: request
            .timestamp
            .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
        url: request.url.unwrap_or_else(|| "/".to_string()),
    };

    match state
        .session_replay_service
        .initialize_session(
            &request.session_id,
            session_metadata,
            project_id,
            environment_id,
            deployment_id,
            &metadata.ip_address,
        )
        .await
    {
        Ok(session_id) => {
            debug!("Successfully initialized session replay: {}", session_id);
            // Once-per-instance: "session replay is in use here", not "a session
            // started". Guard so it fires once, not on every replay session.
            state.telemetry.report_once(
                "session_replay_first_session",
                temps_core::telemetry::TelemetryEvent::new(
                    temps_core::telemetry::TelemetryEventKind::SessionReplayFirstSession,
                ),
            );
            Ok((
                StatusCode::CREATED,
                Json(SessionReplayInitResponse {
                    session_id,
                    message: "Session initialized successfully".to_string(),
                }),
            ))
        }
        Err(e) => Err(e.into()),
    }
}

/// ADR 109 D3: refuse replay data for a cookieless project, at init and on
/// every batch, so a recorder started before the project switched stops
/// being stored. The keyed path reads the mode through the shared cache; the
/// Host path from the route table.
async fn refuse_cookieless_replay(
    state: &AppState,
    keyed_project_id: Option<i32>,
    host: &str,
    session_id: &str,
) -> Result<(), Problem> {
    let cookieless = match keyed_project_id {
        Some(project_id) => state
            .cookieless_identity
            .identity_mode(project_id)
            .await
            .map_err(|e| {
                ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
                    .title("Visitor identity unavailable")
                    .detail(e.to_string())
                    .build()
            })?
            .is_cookieless(),
        None => state
            .route_table
            .get_route(host)
            .and_then(|route| {
                route
                    .project
                    .as_ref()
                    .map(|project| project.analytics_identity_mode.is_cookieless())
            })
            .unwrap_or(false),
    };
    if cookieless {
        return Err(ErrorBuilder::new(StatusCode::FORBIDDEN)
            .title("Session replay is off for cookieless projects")
            .detail(format!(
                "Session {session_id} was not recorded: the project on host {host} tracks \
                 visitors without cookies, and a replay needs an id stored on the device."
            ))
            .build());
    }
    Ok(())
}

/// Add events to existing session replay
#[utoipa::path(
    post,
    path = "/_temps/session-replay/events",
    request_body = SessionReplayEventsRequest,
    params(
        ("x-temps-analytics-key" = Option<String>, Header, description = "Analytics ingest key (ADR-040), `pa_` followed by 64 hex characters. An alternative to Host-based project resolution, for apps Temps does not deploy and which therefore have no route-table entry. When present it takes precedence and the Host header is not consulted for resolution; a key that does not resolve to an active row is a 401, never a fallback to Host. The value is public by design — it ships in client JS — and is write-only: it grants analytics ingest for one project (optionally one environment) and nothing else."),
        ("temps_key" = Option<String>, Query, description = "Query-string fallback for the analytics ingest key, for clients that cannot set custom headers (`navigator.sendBeacon`, used to flush the final replay batch on page unload). Consulted only when the `x-temps-analytics-key` header is absent; identical precedence and error semantics.")
    ),
    responses(
        (status = 200, description = "Events added successfully", body = AddEventsResponse),
        (status = 400, description = "Bad request", body = ErrorResponse),
        (status = 403, description = "The project tracks visitors cookieless, so replay data is not stored", body = ErrorResponse),
        (status = 404, description = "Session not found", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    ),
    tag = "Analytics"
)]
pub async fn add_session_replay_events(
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    IngestJson(request): IngestJson<SessionReplayEventsRequest>,
) -> Result<Json<AddEventsResponse>, Problem> {
    debug!(
        "Adding events to session replay for session: {}",
        request.session_id
    );

    // ADR-040 §3: an ingest key resolves the owning project outright and the
    // Host header is not consulted. The binding is just as tight as the Host
    // path below — `add_session_events` still enforces that the session belongs
    // to the resolved project — so a key for project A cannot append events to
    // project B's session.
    let keyed_scope = match extract_analytics_key(&headers, raw_query.as_deref()) {
        Some(key) => {
            let origin = headers
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok());
            Some(
                resolve_keyed_ingest_scope(
                    state.ingest_key_service.as_ref(),
                    state.ingest_rate_limiter.as_ref(),
                    &key,
                    origin,
                )
                .await?,
            )
        }
        None => None,
    };

    // Resolve the project from the Host header — the same path used by
    // init_session_replay.  This binds the event-append operation to the
    // project that owns the originating host, preventing a cross-tenant
    // attacker from injecting rrweb events into another project's session.
    let keyed_project_id = keyed_scope.as_ref().map(|scope| scope.project_id);
    let project_id = match keyed_scope {
        Some(scope) => scope.project_id,
        None => match state.route_table.get_route(&metadata.host) {
            Some(route_info) => {
                let Some(project) = route_info.project.as_ref() else {
                    return Err(ErrorBuilder::new(StatusCode::NOT_FOUND)
                        .title("No project associated with host")
                        .detail(format!(
                            "Host {} resolved but has no project (sandbox/orphan route)",
                            metadata.host
                        ))
                        .build());
                };
                project.id
            }
            None => {
                return Err(ErrorBuilder::new(StatusCode::NOT_FOUND)
                    .title("Host not found in route table")
                    .detail(format!("Host {} not found", metadata.host))
                    .build());
            }
        },
    };

    refuse_cookieless_replay(
        &state,
        keyed_project_id,
        &metadata.host,
        &request.session_id,
    )
    .await?;

    match state
        .session_replay_service
        .add_session_events(
            project_id,
            &request.session_id,
            &request.events,
            request.batch_id.as_deref(),
        )
        .await
    {
        Ok(event_count) => {
            debug!(
                "Successfully added {} events to session: {}",
                event_count, request.session_id
            );
            Ok(Json(AddEventsResponse {
                event_count,
                message: format!("Successfully added {} events", event_count),
            }))
        }
        Err(e) => Err(e.into()),
    }
}

/// Admin routes for session replay (dashboard queries / management).
pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/session-replays", get(get_project_session_replays))
        .route(
            "/visitors/{visitor_id}/session-replays",
            get(get_visitor_sessions),
        )
        .route(
            "/visitors/{visitor_id}/session-replays/{session_id}",
            get(get_session_replay).delete(delete_session_replay),
        )
        .route(
            "/visitors/{visitor_id}/session-replays/{session_id}/events",
            get(get_session_replay_events).post(add_events),
        )
        .route(
            "/visitors/{visitor_id}/session-replays/{session_id}/duration",
            put(update_session_duration),
        )
}

/// Largest request body accepted on the unauthenticated replay ingest routes.
///
/// Caps the compressed payload before axum buffers it, so a client cannot hold
/// a worker thread by drip-feeding a huge body. The service applies a second,
/// independent cap to the *decompressed* size — this limit alone would not
/// bound that, since zlib expands roughly 1000:1 on repetitive input.
const SESSION_REPLAY_INGEST_BODY_LIMIT: usize = 4 * 1024 * 1024;

/// Public ingest routes for session replay — called directly by browser SDKs.
///
/// CORS is two layers: the wildcard policy every request has always had, and,
/// outside it, the keyed policy that grants credentialed CORS to the origins an
/// ingest key admits (gotempsh/temps#1416). See
/// [`temps_analytics::ingest_keys::cors`].
pub fn configure_public_routes(cors: KeyedIngestCors) -> Router<Arc<AppState>> {
    Router::new()
        .route("/_temps/session-replay/init", post(init_session_replay))
        .route(
            "/_temps/session-replay/events",
            post(add_session_replay_events),
        )
        .layer(DefaultBodyLimit::max(SESSION_REPLAY_INGEST_BODY_LIMIT))
        .layer(axum::middleware::map_response(
            stamp_retry_after_on_rate_limited,
        ))
        .layer(wildcard_ingest_cors())
        .layer(axum::middleware::from_fn_with_state(
            cors,
            keyed_ingest_cors,
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::service::VisitorInfo;

    #[tokio::test]
    async fn test_session_replay_dto_conversion() {
        let session_info = SessionReplayInfo {
            id: 1,
            session_replay_id: "test-session".to_string(),
            visitor_id: 123,
            created_at: Some(chrono::Utc::now()),
            user_agent: Some("Test Agent".to_string()),
            viewport_width: Some(1200),
            viewport_height: Some(800),
            screen_width: Some(1920),
            screen_height: Some(1080),
            language: Some("en".to_string()),
            timezone: Some("UTC".to_string()),
            url: Some("https://example.com".to_string()),
            duration: Some(30000),
            // event_count: 42, // Field doesn't exist on SessionReplayInfo
            visitor: VisitorInfo {
                id: 123,
                visitor_id: "visitor123".to_string(),
                project_id: 1,
                environment_id: Some(1),
                first_seen: chrono::Utc::now(),
                last_seen: chrono::Utc::now(),
                user_agent: Some("Mozilla/5.0".to_string()),
                is_crawler: false,
                crawler_name: None,
                custom_data: None,
            },
        };

        let dto: SessionReplayInfoDto = session_info.into();
        assert_eq!(dto.id, "test-session");
        assert_eq!(dto.visitor_id, 123);
    }

    /// #2460: every timestamp in a replay is ISO 8601 with a `Z`, as
    /// everywhere else in the API: not chrono's `... UTC` display form for
    /// the visitor's times, and not `+00:00` for `created_at`.
    #[test]
    fn replay_timestamps_are_iso_8601_with_z() {
        use chrono::TimeZone;
        let at = |seconds: u32| {
            chrono::Utc
                .with_ymd_and_hms(2026, 12, 13, 18, 34, seconds)
                .single()
                .expect("valid time")
                + chrono::Duration::microseconds(484_080)
        };
        let replay = SessionReplayWithVisitor {
            id: 1,
            session_replay_id: "replay-1".to_string(),
            visitor_id: 7,
            created_at: Some(at(32)),
            user_agent: None,
            viewport_width: None,
            viewport_height: None,
            screen_width: None,
            screen_height: None,
            language: None,
            timezone: None,
            url: None,
            duration: None,
            browser: None,
            browser_version: None,
            operating_system: None,
            operating_system_version: None,
            device_type: None,
            visitor_internal_id: 7,
            visitor_user_agent: None,
            visitor_uuid: "visitor-uuid".to_string(),
            visitor_project_id: 1,
            visitor_environment_id: None,
            visitor_first_seen: at(30),
            visitor_last_seen: at(34),
            visitor_is_crawler: false,
            visitor_crawler_name: None,
            visitor_custom_data: None,
            visitor_city: None,
            visitor_country: None,
            visitor_country_code: None,
            visitor_region: None,
        };
        let json =
            serde_json::to_value(SessionReplayWithVisitorDto::from(replay)).expect("serialize");
        assert_eq!(json["created_at"], "2026-12-13T18:34:32.484080Z");
        assert_eq!(json["visitor_first_seen"], "2026-12-13T18:34:30.484080Z");
        assert_eq!(json["visitor_last_seen"], "2026-12-13T18:34:34.484080Z");
    }

    #[test]
    fn test_error_conversion() {
        let error = SessionReplayError::VisitorNotFound("123".to_string());
        let problem: Problem = error.into();

        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
        assert_eq!(
            problem.body.get("title").and_then(|v| v.as_str()),
            Some("Visitor not found")
        );
    }

    /// CrossProjectAccess must produce HTTP 404, not 403, so that callers
    /// cannot distinguish "session does not exist" from "session belongs to
    /// another project" — preventing cross-tenant existence probing.
    #[test]
    fn cross_project_access_maps_to_404_not_403() {
        let error = SessionReplayError::CrossProjectAccess {
            session_replay_id: "some-session-id".to_string(),
            project_id: 99,
        };
        let problem: Problem = error.into();

        assert_eq!(
            problem.status_code,
            StatusCode::NOT_FOUND,
            "CrossProjectAccess must return 404 to avoid existence disclosure"
        );
        assert_eq!(
            problem.body.get("title").and_then(|v| v.as_str()),
            Some("Session not found"),
            "title must be identical to SessionNotFound title"
        );
    }

    // ── ADR-040: keyed ingest on POST /_temps/session-replay/{init,events} ──
    //
    // The no-key regression cases matter most: breaking session replay for a
    // Temps-deployed app would be worse than not shipping keyed ingest at all.

    use axum::body::Body;
    use axum::http::Request;
    use axum::middleware;
    use base64::Engine;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use temps_analytics::ingest_keys::{AnalyticsIngestKeyService, AnalyticsIngestRateLimiter};
    use temps_test_utils::TestDatabase;
    use tower::ServiceExt;

    /// A syntactically valid key that is guaranteed not to exist.
    const UNKNOWN_KEY: &str = "pa_0000000000000000000000000000000000000000000000000000000000000000";

    async fn insert_db_project(
        db: &sea_orm::DatabaseConnection,
    ) -> temps_entities::projects::Model {
        temps_entities::projects::ActiveModel {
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
            // Session replay needs a stored visitor id; a new project would
            // otherwise start cookieless.
            analytics_identity_mode: Set(
                temps_entities::analytics_identity_mode::AnalyticsIdentityMode::Persistent,
            ),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("Failed to insert test project")
    }

    /// `initialize_session` upserts the visitor row on a lookup miss (issue
    /// #980), so seeding one is no longer required for `/init` to succeed —
    /// but most tests here still do it up front so they exercise only the
    /// scope-resolution branch under test rather than also touching the
    /// upsert path (covered separately by
    /// `session_replay_init_upserts_visitor_on_lookup_miss`).
    async fn insert_db_visitor(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
        visitor_id: &str,
    ) -> temps_entities::visitor::Model {
        temps_entities::visitor::ActiveModel {
            visitor_id: Set(visitor_id.to_string()),
            project_id: Set(project_id),
            environment_id: Set(None),
            first_seen: Set(chrono::Utc::now()),
            last_seen: Set(chrono::Utc::now()),
            has_activity: Set(false),
            is_crawler: Set(false),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("Failed to insert test visitor")
    }

    /// A no-op audit logger — the public ingest routes never write audit logs,
    /// but `AppState` is shared with the admin router that does.
    struct NoopAuditLogger;

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for NoopAuditLogger {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    fn build_state(db: Arc<sea_orm::DatabaseConnection>) -> Arc<AppState> {
        Arc::new(AppState {
            session_replay_service: Arc::new(crate::services::SessionReplayService::new(
                db.clone(),
            )),
            audit_service: Arc::new(NoopAuditLogger),
            route_table: Arc::new(temps_routes::CachedPeerTable::new(db.clone())),
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            project_access_checker: None,
            ingest_key_service: Arc::new(AnalyticsIngestKeyService::new(db.clone())),
            ingest_rate_limiter: Arc::new(AnalyticsIngestRateLimiter::new()),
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

    /// Test-only stand-in for the `_temps_visitor_id` cookie header, since this
    /// harness fabricates `RequestMetadata` from plain request headers rather
    /// than decrypting a real cookie. Never a real header name — it exists so
    /// Host-resolved-path tests can simulate "the Temps proxy already issued
    /// this visitor a cookie" without pulling in `CookieCrypto`.
    const TEST_VISITOR_ID_COOKIE_HEADER: &str = "x-test-visitor-id-cookie";

    fn test_request_metadata(headers: &HeaderMap) -> RequestMetadata {
        let host = headers
            .get(axum::http::header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let visitor_id_cookie = headers
            .get(TEST_VISITOR_ID_COOKIE_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(|s| s.to_string());
        RequestMetadata {
            ip_address: String::new(),
            user_agent: String::new(),
            headers: headers.clone(),
            visitor_id_cookie,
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

    fn init_payload(session_id: &str) -> serde_json::Value {
        serde_json::json!({
            "sessionId": session_id,
            "visitorId": "client-generated-visitor",
            "url": "/pricing"
        })
    }

    /// Base64(zlib(json)) — the wire format `add_session_events` expects.
    fn encoded_events() -> String {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;

        let json =
            serde_json::json!([{ "type": 2, "timestamp": 1_700_000_000_000i64, "data": {} }])
                .to_string();
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(json.as_bytes())
            .expect("zlib write must succeed");
        let compressed = encoder.finish().expect("zlib finish must succeed");
        base64::engine::general_purpose::STANDARD.encode(compressed)
    }

    async fn stored_sessions(
        db: &sea_orm::DatabaseConnection,
    ) -> Vec<temps_entities::session_replay_sessions::Model> {
        temps_entities::session_replay_sessions::Entity::find()
            .all(db)
            .await
            .expect("Failed to query session replay sessions")
    }

    async fn stored_visitors(
        db: &sea_orm::DatabaseConnection,
    ) -> Vec<temps_entities::visitor::Model> {
        temps_entities::visitor::Entity::find()
            .all(db)
            .await
            .expect("Failed to query visitors")
    }

    #[tokio::test]
    async fn keyed_session_replay_init_resolves_the_keys_project_without_the_route_table() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        insert_db_visitor(db.as_ref(), project.id, "client-generated-visitor").await;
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
                    .uri("/_temps/session-replay/init")
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key.public_key)
                    .body(Body::from(init_payload("session-a").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);

        let sessions = stored_sessions(db.as_ref()).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].project_id, project.id);
        // The `unwrap_or(0)` sentinel is gone: no environment means NULL, not a
        // pointer at a nonexistent `environments.id = 0`.
        assert_eq!(sessions[0].environment_id, None);
        assert_eq!(sessions[0].deployment_id, None);

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn a_cookieless_project_records_no_replay() {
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
        insert_db_visitor(db.as_ref(), project.id, "client-generated-visitor").await;
        db.execute_unprepared(&format!(
            "UPDATE projects SET analytics_identity_mode = 'cookieless' WHERE id = {}",
            project.id
        ))
        .await
        .expect("switch the project to cookieless");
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
                    .uri("/_temps/session-replay/init")
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key.public_key)
                    .body(Body::from(init_payload("session-c").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(stored_sessions(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn keyed_session_replay_events_append_accepts_the_query_param_fallback() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        insert_db_visitor(db.as_ref(), project.id, "client-generated-visitor").await;
        let state = build_state(db.clone());

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/session-replay/init")
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key.public_key)
                    .body(Body::from(init_payload("session-b").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/_temps/session-replay/events?temps_key={}",
                        key.public_key
                    ))
                    .header("host", "app.not-deployed-by-temps.test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "sessionId": "session-b",
                            "events": encoded_events(),
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["event_count"], 1);

        test_db.cleanup().await;
    }

    /// A recorder started while the project was persistent stops being
    /// stored once the project switches to cookieless (ADR 109 D3).
    #[tokio::test]
    async fn replay_batches_are_refused_after_a_switch_to_cookieless() {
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
        insert_db_visitor(db.as_ref(), project.id, "client-generated-visitor").await;
        let state = build_state(db.clone());
        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");
        let send = |uri: String, body: serde_json::Value| {
            let state = state.clone();
            let key = key.public_key.clone();
            async move {
                setup_public_app(state)
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header("host", "app.not-deployed-by-temps.test")
                            .header("content-type", "application/json")
                            .header("x-temps-analytics-key", key)
                            .body(Body::from(body.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                    .status()
            }
        };
        assert_eq!(
            send(
                "/_temps/session-replay/init".into(),
                init_payload("session-s")
            )
            .await,
            StatusCode::CREATED
        );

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

        let batch = serde_json::json!({ "sessionId": "session-s", "events": encoded_events() });
        assert_eq!(
            send("/_temps/session-replay/events".into(), batch).await,
            StatusCode::FORBIDDEN
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn invalid_session_replay_key_returns_401_and_never_falls_back_to_host() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        insert_db_visitor(db.as_ref(), project.id, "client-generated-visitor").await;
        let state = build_state(db.clone());
        // The Host *would* resolve — a typo'd key must not silently use it.
        insert_test_route(&state.route_table, "app.example.test", Some(project));

        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/session-replay/init")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", UNKNOWN_KEY)
                    .body(Body::from(init_payload("session-c").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/session-replay/events")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    // A `tk_` admin secret pasted here must never authenticate,
                    // and must never be looked up against `api_keys` either.
                    .header("x-temps-analytics-key", "tk_not_an_analytics_key")
                    .body(Body::from(
                        serde_json::json!({
                            "sessionId": "session-c",
                            "events": encoded_events(),
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        assert!(
            stored_sessions(db.as_ref()).await.is_empty(),
            "a rejected key must not fall through to Host-based resolution"
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn scoped_session_replay_key_enforces_the_origin_allowlist() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        insert_db_visitor(db.as_ref(), project.id, "client-generated-visitor").await;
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

        let post = |origin: Option<&'static str>, session: &'static str| {
            let app = setup_public_app(state.clone());
            let public_key = key.public_key.clone();
            async move {
                let mut builder = Request::builder()
                    .method("POST")
                    .uri("/_temps/session-replay/init")
                    .header("host", "app.example.com")
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", public_key);
                if let Some(origin) = origin {
                    builder = builder.header("origin", origin);
                }
                app.oneshot(
                    builder
                        .body(Body::from(init_payload(session).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }
        };

        assert_eq!(post(None, "session-d").await, StatusCode::FORBIDDEN);
        assert_eq!(
            post(Some("https://evil.example.com"), "session-e").await,
            StatusCode::FORBIDDEN
        );
        assert!(stored_sessions(db.as_ref()).await.is_empty());

        assert_eq!(
            post(Some("https://app.example.com"), "session-f").await,
            StatusCode::CREATED
        );
        assert_eq!(stored_sessions(db.as_ref()).await.len(), 1);

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn session_replay_key_over_its_rate_limit_returns_429() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        insert_db_visitor(db.as_ref(), project.id, "client-generated-visitor").await;
        let state = build_state(db.clone());

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, Some(1), None)
            .await
            .expect("minting an ingest key must succeed");

        let post = |session: &'static str| {
            let app = setup_public_app(state.clone());
            let public_key = key.public_key.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/_temps/session-replay/init")
                        .header("host", "app.example.com")
                        .header("content-type", "application/json")
                        .header("x-temps-analytics-key", public_key)
                        .body(Body::from(init_payload(session).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }
        };

        assert_eq!(post("session-g").await, StatusCode::CREATED);
        assert_eq!(post("session-h").await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(stored_sessions(db.as_ref()).await.len(), 1);

        test_db.cleanup().await;
    }

    /// Regression: no key at all resolves from Host exactly as before — via
    /// the Temps-issued cookie, exactly as it always did. The client-supplied
    /// `visitorId` fallback (ADR-040 §3) is keyed-path-only: a Host-resolved
    /// request without a cookie is now a 400, never a silent trust of
    /// whatever `visitorId` the request body claims (see
    /// `no_key_session_replay_init_without_a_cookie_requires_one`).
    #[tokio::test]
    async fn no_key_still_resolves_the_session_replay_scope_from_host() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        insert_db_visitor(db.as_ref(), project.id, "client-generated-visitor").await;
        let state = build_state(db.clone());
        insert_test_route(
            &state.route_table,
            "app.example.test",
            Some(project.clone()),
        );

        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/session-replay/init")
                    .header("host", "app.example.test")
                    .header(TEST_VISITOR_ID_COOKIE_HEADER, "client-generated-visitor")
                    .header("content-type", "application/json")
                    .body(Body::from(init_payload("session-i").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
        let sessions = stored_sessions(db.as_ref()).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].project_id, project.id);

        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/session-replay/events")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "sessionId": "session-i",
                            "events": encoded_events(),
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        test_db.cleanup().await;
    }

    /// Regression for issue #980: the browser SDK fires `/event` and
    /// `session-replay/init` in the same page load with no ordering between
    /// them, so a first-time visitor's `init` commonly arrives before
    /// `/event` has created the `visitor` row. `init` must upsert that row
    /// itself instead of 404ing — deliberately not calling
    /// `insert_db_visitor` here, so this test only passes if the lookup-miss
    /// path creates the row.
    #[tokio::test]
    async fn session_replay_init_upserts_visitor_on_lookup_miss() {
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

        assert!(
            stored_visitors(db.as_ref()).await.is_empty(),
            "test must start with no visitor row for the race to be exercised"
        );

        let response = setup_public_app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/session-replay/init")
                    .header("host", "app.example.test")
                    .header(TEST_VISITOR_ID_COOKIE_HEADER, "client-generated-visitor")
                    .header("content-type", "application/json")
                    .body(Body::from(init_payload("session-k").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "init must upsert the missing visitor instead of 404ing"
        );

        let sessions = stored_sessions(db.as_ref()).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].project_id, project.id);

        let visitors = stored_visitors(db.as_ref()).await;
        assert_eq!(visitors.len(), 1);
        assert_eq!(visitors[0].visitor_id, "client-generated-visitor");
        assert_eq!(visitors[0].project_id, project.id);
        assert_eq!(
            visitors[0].environment_id, None,
            "a route with no environment must store NULL, not a `0` sentinel"
        );
        assert_eq!(sessions[0].visitor_id, visitors[0].id);

        test_db.cleanup().await;
    }

    /// Security regression: `session-replay/init` is unauthenticated, and its
    /// lookup-miss path (added for issue #980, above) now creates a `visitor`
    /// row per distinct `visitorId`. Without a cap, a client that keeps
    /// inventing fresh ids could grow the `visitor` table without bound.
    /// Calls the service directly (not through HTTP) to drive the cap to
    /// exhaustion quickly, mirroring
    /// `EventsService`'s `test_record_event_caps_new_visitor_creation_per_project`.
    #[tokio::test]
    async fn session_replay_init_caps_new_visitor_creation_per_project() {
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

        // Drive the cap to exhaustion with distinct client-supplied visitor
        // ids from distinct IPs, each a genuine lookup miss -- distinct IPs
        // so this exercises the project-wide cap in isolation, never the
        // per-IP sub-limit (see `session_replay_init_ip_sublimit_trips_before_project_cap`
        // for that one).
        for i in 0..120 {
            state
                .session_replay_service
                .initialize_session(
                    &format!("cap-test-session-{i}"),
                    SessionMetadata {
                        visitor_id: format!("cap-test-visitor-{i}"),
                        user_agent: "Mozilla/5.0".to_string(),
                        language: "en-US".to_string(),
                        timezone: "UTC".to_string(),
                        screen: Screen {
                            width: 1920,
                            height: 1080,
                            color_depth: 24,
                        },
                        viewport: Viewport {
                            width: 1280,
                            height: 720,
                        },
                        timestamp: chrono::Utc::now().to_rfc3339(),
                        url: "/".to_string(),
                    },
                    project.id,
                    None,
                    None,
                    &format!("203.0.113.{i}"),
                )
                .await
                .expect("initialize_session must succeed while under the cap");
        }
        assert_eq!(stored_visitors(db.as_ref()).await.len(), 120);

        // One more distinct visitor id from a fresh IP, now over budget:
        // must not create another row, and must surface as a retryable 429
        // rather than a silent no-op.
        let result = state
            .session_replay_service
            .initialize_session(
                "cap-test-session-over-budget",
                SessionMetadata {
                    visitor_id: "cap-test-visitor-over-budget".to_string(),
                    user_agent: "Mozilla/5.0".to_string(),
                    language: "en-US".to_string(),
                    timezone: "UTC".to_string(),
                    screen: Screen {
                        width: 1920,
                        height: 1080,
                        color_depth: 24,
                    },
                    viewport: Viewport {
                        width: 1280,
                        height: 720,
                    },
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    url: "/".to_string(),
                },
                project.id,
                None,
                None,
                "203.0.113.200",
            )
            .await;

        assert!(
            matches!(
                result,
                Err(SessionReplayError::VisitorCreationRateLimited { .. })
            ),
            "expected VisitorCreationRateLimited once the per-project cap is exhausted, got: {result:?}"
        );
        assert_eq!(
            stored_visitors(db.as_ref()).await.len(),
            120,
            "the over-cap request must not have created a 121st row"
        );

        test_db.cleanup().await;
    }

    /// Security regression: the project-wide visitor-creation cap tested
    /// above is a *shared* budget with no per-caller limit, so one
    /// unauthenticated IP sending fresh `visitorId`s could otherwise exhaust
    /// it alone and deny legitimate first-time visitors from other IPs. The
    /// per-(project, ip) sub-limit must trip well before the 120-per-project
    /// cap when every request comes from the same IP.
    #[tokio::test]
    async fn session_replay_init_ip_sublimit_trips_before_project_cap() {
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
        let attacker_ip = "198.51.100.7";

        for i in 0..20 {
            state
                .session_replay_service
                .initialize_session(
                    &format!("ip-cap-test-session-{i}"),
                    SessionMetadata {
                        visitor_id: format!("ip-cap-test-visitor-{i}"),
                        user_agent: "Mozilla/5.0".to_string(),
                        language: "en-US".to_string(),
                        timezone: "UTC".to_string(),
                        screen: Screen {
                            width: 1920,
                            height: 1080,
                            color_depth: 24,
                        },
                        viewport: Viewport {
                            width: 1280,
                            height: 720,
                        },
                        timestamp: chrono::Utc::now().to_rfc3339(),
                        url: "/".to_string(),
                    },
                    project.id,
                    None,
                    None,
                    attacker_ip,
                )
                .await
                .expect("initialize_session must succeed while under the per-IP cap");
        }
        assert_eq!(stored_visitors(db.as_ref()).await.len(), 20);

        let result = state
            .session_replay_service
            .initialize_session(
                "ip-cap-test-session-over-budget",
                SessionMetadata {
                    visitor_id: "ip-cap-test-visitor-over-budget".to_string(),
                    user_agent: "Mozilla/5.0".to_string(),
                    language: "en-US".to_string(),
                    timezone: "UTC".to_string(),
                    screen: Screen {
                        width: 1920,
                        height: 1080,
                        color_depth: 24,
                    },
                    viewport: Viewport {
                        width: 1280,
                        height: 720,
                    },
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    url: "/".to_string(),
                },
                project.id,
                None,
                None,
                attacker_ip,
            )
            .await;

        assert!(
            matches!(
                result,
                Err(SessionReplayError::VisitorCreationRateLimited { .. })
            ),
            "expected VisitorCreationRateLimited once this IP's sub-cap is exhausted, got: {result:?}"
        );
        assert_eq!(
            stored_visitors(db.as_ref()).await.len(),
            20,
            "the over-cap request must not have created a 21st row"
        );

        // A different IP for the same project is unaffected -- the
        // sub-limit is per-(project, ip), not a project-wide lockout.
        let other_ip_result = state
            .session_replay_service
            .initialize_session(
                "ip-cap-test-session-other-ip",
                SessionMetadata {
                    visitor_id: "ip-cap-test-visitor-other-ip".to_string(),
                    user_agent: "Mozilla/5.0".to_string(),
                    language: "en-US".to_string(),
                    timezone: "UTC".to_string(),
                    screen: Screen {
                        width: 1920,
                        height: 1080,
                        color_depth: 24,
                    },
                    viewport: Viewport {
                        width: 1280,
                        height: 720,
                    },
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    url: "/".to_string(),
                },
                project.id,
                None,
                None,
                "198.51.100.8",
            )
            .await;
        assert!(
            other_ip_result.is_ok(),
            "a different IP must not be blocked by another IP's exhausted sub-cap: {other_ip_result:?}"
        );

        test_db.cleanup().await;
    }

    fn cap_test_metadata(visitor_id: String) -> SessionMetadata {
        SessionMetadata {
            visitor_id,
            user_agent: "Mozilla/5.0".to_string(),
            language: "en-US".to_string(),
            timezone: "UTC".to_string(),
            screen: Screen {
                width: 1920,
                height: 1080,
                color_depth: 24,
            },
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            timestamp: chrono::Utc::now().to_rfc3339(),
            url: "/".to_string(),
        }
    }

    /// Security regression: the per-IP sub-limit must be checked *before*
    /// the shared project-wide budget is consumed, not after. Each rate
    /// limiter's `check()` both tests and consumes a slot in the same call,
    /// so if the project-wide check ran first, an attacker IP already over
    /// its own sub-cap could keep sending requests that get rejected by the
    /// IP check afterward -- but each one would have already burned a slot
    /// from the *shared* project budget for nothing, letting one blocked
    /// caller drain capacity meant for other IPs. Proves the fix
    /// behaviorally: after one IP is driven past its own sub-cap (spending
    /// some rejected requests along the way), exactly
    /// `120 - (that IP's successes)` more distinct-IP requests must still
    /// fit under the project cap -- not fewer.
    #[tokio::test]
    async fn session_replay_init_rejected_ip_requests_do_not_consume_project_budget() {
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
        let attacker_ip = "198.51.100.9";

        // Drive the attacker's own per-IP sub-cap (20) to exhaustion, then
        // keep hammering from the same IP well past it -- every one of
        // these extra calls must be rejected by the IP check without ever
        // reaching (and consuming) the shared project-wide budget.
        for i in 0..25 {
            let result = state
                .session_replay_service
                .initialize_session(
                    &format!("budget-test-attacker-session-{i}"),
                    cap_test_metadata(format!("budget-test-attacker-visitor-{i}")),
                    project.id,
                    None,
                    None,
                    attacker_ip,
                )
                .await;
            if i < 20 {
                assert!(result.is_ok(), "call {i} must succeed (under the IP cap)");
            } else {
                assert!(
                    matches!(
                        result,
                        Err(SessionReplayError::VisitorCreationRateLimited { .. })
                    ),
                    "call {i} must be rejected by the IP cap, got: {result:?}"
                );
            }
        }
        assert_eq!(
            stored_visitors(db.as_ref()).await.len(),
            20,
            "only the attacker's first 20 calls should have created a row"
        );

        // The shared project budget is 120; the attacker legitimately used
        // 20 of it. If the fix holds, exactly 100 more requests from fresh,
        // distinct IPs must still succeed -- the attacker's 5 rejected
        // retries above must not have silently eaten into this budget too.
        for i in 0..100 {
            let result = state
                .session_replay_service
                .initialize_session(
                    &format!("budget-test-legit-session-{i}"),
                    cap_test_metadata(format!("budget-test-legit-visitor-{i}")),
                    project.id,
                    None,
                    None,
                    &format!("203.0.113.{i}"),
                )
                .await;
            assert!(
                result.is_ok(),
                "legitimate request {i} from a fresh IP must fit in the remaining project budget: {result:?}"
            );
        }
        assert_eq!(stored_visitors(db.as_ref()).await.len(), 120);

        // The 101st fresh-IP request is the true 121st project-wide upsert
        // attempt (20 + 100 + 1) and must now hit the project cap.
        let over_budget = state
            .session_replay_service
            .initialize_session(
                "budget-test-legit-session-over",
                cap_test_metadata("budget-test-legit-visitor-over".to_string()),
                project.id,
                None,
                None,
                "203.0.113.250",
            )
            .await;
        assert!(
            matches!(
                over_budget,
                Err(SessionReplayError::VisitorCreationRateLimited { .. })
            ),
            "the project cap must trip at exactly 120, proving the attacker's rejected \
             retries consumed none of the shared budget: {over_budget:?}"
        );

        test_db.cleanup().await;
    }

    /// Security regression: an oversized `visitorId` on the lookup-miss path
    /// would otherwise reach an `INSERT` into `visitor`, which is uniquely
    /// indexed on `(visitor_id, project_id)` -- Postgres' btree tuple limit
    /// (~2704 bytes) would turn a sufficiently long id into a 500 instead of
    /// a clean 400. Must be rejected before it reaches the database, and
    /// before it consumes the per-project rate-limit budget tested above.
    #[tokio::test]
    async fn session_replay_init_rejects_oversized_visitor_id() {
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

        let result = state
            .session_replay_service
            .initialize_session(
                "session-oversized",
                SessionMetadata {
                    visitor_id: "v".repeat(129),
                    user_agent: "Mozilla/5.0".to_string(),
                    language: "en-US".to_string(),
                    timezone: "UTC".to_string(),
                    screen: Screen {
                        width: 1920,
                        height: 1080,
                        color_depth: 24,
                    },
                    viewport: Viewport {
                        width: 1280,
                        height: 720,
                    },
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    url: "/".to_string(),
                },
                project.id,
                None,
                None,
                "203.0.113.1",
            )
            .await;

        assert!(
            matches!(result, Err(SessionReplayError::InvalidVisitorId { .. })),
            "expected InvalidVisitorId for a 129-char visitorId, got: {result:?}"
        );
        assert!(stored_visitors(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    /// The client-supplied `visitorId` fallback (ADR-040 §3) exists only for
    /// the keyed cross-origin path. A Host-resolved request — the case every
    /// Temps-hosted app takes — must still 400 when it carries no
    /// `_temps_visitor_id` cookie, even though the payload includes a
    /// plausible-looking `visitorId`: trusting that value here would let any
    /// unauthenticated caller forge a visitor's identity on an app Temps
    /// *does* deploy just by omitting the cookie, which is exactly what the
    /// cookie's tamper-evidence is supposed to prevent.
    #[tokio::test]
    async fn no_key_session_replay_init_without_a_cookie_requires_one() {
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
                    .uri("/_temps/session-replay/init")
                    .header("host", "app.example.test")
                    .header("content-type", "application/json")
                    .body(Body::from(init_payload("session-j").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(stored_sessions(db.as_ref()).await.len(), 0);

        test_db.cleanup().await;
    }

    /// Regression: the no-key rejection shapes are unchanged — an unknown host
    /// and a sandbox/orphan route both stay 404 Problems on both routes.
    #[tokio::test]
    async fn no_key_session_replay_rejection_shapes_are_unchanged() {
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

        for (uri, body) in [
            (
                "/_temps/session-replay/init",
                init_payload("session-j").to_string(),
            ),
            (
                "/_temps/session-replay/events",
                serde_json::json!({
                    "sessionId": "session-j",
                    "events": encoded_events(),
                })
                .to_string(),
            ),
        ] {
            for (host, expected_title) in [
                ("unknown.example.test", "Host not found in route table"),
                ("orphan.example.test", "No project associated with host"),
            ] {
                let response = setup_public_app(state.clone())
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header("host", host)
                            // Irrelevant to `/events`; lets `/init` reach the
                            // host-resolution logic this test actually
                            // targets instead of tripping the (correct,
                            // unrelated) no-cookie 400 first.
                            .header(TEST_VISITOR_ID_COOKIE_HEADER, "client-generated-visitor")
                            .header("content-type", "application/json")
                            .body(Body::from(body.clone()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();

                assert_eq!(
                    response.status(),
                    StatusCode::NOT_FOUND,
                    "{uri} with host {host}"
                );
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let problem: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    problem["title"].as_str(),
                    Some(expected_title),
                    "{uri} with host {host}"
                );
            }
        }

        assert!(stored_sessions(db.as_ref()).await.is_empty());

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn public_session_replay_routes_answer_cors_preflight_without_credentials() {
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
                    .uri("/_temps/session-replay/init")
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
                "/_temps/session-replay/events",
                axum::routing::post(|| async { axum::http::StatusCode::TOO_MANY_REQUESTS }),
            )
            .layer(wildcard_ingest_cors());

        let response = tower::ServiceExt::oneshot(
            app,
            axum::http::Request::builder()
                .method("POST")
                .uri("/_temps/session-replay/events")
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

    /// gotempsh/temps#1416: the SDK flushes the final replay batch on unload
    /// with a `text/plain` beacon, so it leaves the page cross-origin without
    /// a preflight. The keyed events route must accept it, under the same
    /// 4 MiB body limit as a JSON body.
    #[tokio::test]
    async fn keyed_session_replay_events_accept_a_text_plain_beacon() {
        let mut test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = insert_db_project(db.as_ref()).await;
        insert_db_visitor(db.as_ref(), project.id, "client-generated-visitor").await;
        let state = build_state(db.clone());
        let site = "https://shop.example.com";

        let key = state
            .ingest_key_service
            .create(project.id, None, None, None, None, None)
            .await
            .expect("minting an ingest key must succeed");

        let response = setup_public_app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_temps/session-replay/init")
                    .header("host", "analytics.temps.test")
                    .header("origin", site)
                    .header("content-type", "application/json")
                    .header("x-temps-analytics-key", &key.public_key)
                    .body(Body::from(init_payload("session-tp").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let beacon = |body: String| {
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/_temps/session-replay/events?temps_key={}",
                    key.public_key
                ))
                .header("host", "analytics.temps.test")
                .header("origin", site)
                .header("sec-fetch-site", "cross-site")
                .header("content-type", "text/plain")
                .body(Body::from(body))
                .unwrap()
        };

        let response = setup_public_app(state.clone())
            .oneshot(beacon(
                serde_json::json!({
                    "sessionId": "session-tp",
                    "events": encoded_events(),
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // No allowlist on this key: the origin is mirrored, with credentials.
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-origin")
                .and_then(|value| value.to_str().ok()),
            Some(site)
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["event_count"], 1);

        // Over the route's 4 MiB limit: rejected before parsing, as JSON is.
        let oversized = serde_json::json!({
            "sessionId": "session-tp",
            "events": "a".repeat(SESSION_REPLAY_INGEST_BODY_LIMIT + 1),
        })
        .to_string();
        let response = setup_public_app(state)
            .oneshot(beacon(oversized))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        test_db.cleanup().await;
    }
    /// #2435: `per_page=0` is served and echoed as 1, `101` as 100.
    #[tokio::test]
    async fn the_project_replay_list_clamps_per_page() {
        use axum::response::IntoResponse;
        use sea_orm::{DatabaseBackend, MockDatabase, Value};
        use std::collections::BTreeMap;
        for (requested, served) in [(0u64, 1u64), (101, 100)] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![BTreeMap::from([(
                        "num_items".to_string(),
                        Value::BigInt(Some(0)),
                    )])]])
                    .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
                    .into_connection(),
            );
            let user = temps_entities::users::Model {
                id: 1,
                name: "Test".into(),
                email: "test@example.com".into(),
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
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            };
            let response = get_project_session_replays(
                RequireAuth(temps_authz::AuthContext::new_session(
                    user,
                    temps_authz::Role::Admin,
                )),
                State(build_state(db)),
                Query(GetProjectSessionReplaysQuery {
                    project_id: 1,
                    environment_id: None,
                    page: None,
                    per_page: Some(requested),
                }),
            )
            .await
            .expect("served")
            .into_response();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["per_page"], served, "requested {requested}");
        }
    }
}
