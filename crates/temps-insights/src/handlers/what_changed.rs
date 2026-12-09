// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /projects/{project_id}/insights/what-changed` (ADR-126 D9).

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    response::IntoResponse,
    routing::get,
    Extension, Json, Router,
};
use chrono::Utc;
use temps_authz::{project_permission_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use utoipa::OpenApi;

use super::InsightsAppState;
use crate::what_changed::{
    CandidateCause, CauseKind, MetricDirection, TimeSpan, WhatChangedQuery, WhatChangedResponse,
};

#[derive(OpenApi)]
#[openapi(
    paths(explain_what_changed),
    components(schemas(
        WhatChangedResponse,
        CandidateCause,
        CauseKind,
        MetricDirection,
        TimeSpan,
    ))
)]
pub struct WhatChangedApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new().route(
        "/projects/{project_id}/insights/what-changed",
        get(explain_what_changed),
    )
}

/// Why did a metric move? Call this first for "why did signups drop
/// yesterday?".
///
/// Compares the metric in a window (default the last 24 hours, 1 hour to 7
/// days) with the window of the same length before it (visitors and revenue
/// with the same clock hours on earlier days), then lists candidate
/// causes ranked by a deterministic score (no model call; `scoring` says
/// how): deployments, flag changes and experiments in or just before the
/// window, each with its own before/after impact on the metric; uptime
/// incidents overlapping it; error groups that are new or fire more; routes
/// whose mean latency or error rate shifted; and channels whose visitors
/// shifted. Each cause carries its evidence and the API path to read more.
/// Request paths are written by whoever sends a request, so an assistant
/// gets a route as its method and a stable hash, with the routes listing a
/// person can read.
/// Sources that could not be read are listed under `unavailable`. Example:
/// `GET /projects/12/insights/what-changed?metric=conversion&start=2026-12-05T00:00:00Z&end=2026-12-06T00:00:00Z`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/what-changed",
    operation_id = "explain_what_changed",
    params(("project_id" = i32, Path, description = "Project ID"), WhatChangedQuery),
    responses(
        (status = 200, description = "The metric's move and its candidate causes, highest score first", body = WhatChangedResponse),
        (status = 400, description = "Unknown metric, a window under 1 hour or over 7 days, or a limit outside 1 to 50"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn explain_what_changed(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    ai_call: Option<Extension<temps_core::ai_tool_call::AiToolCall>>,
    Path(project_id): Path<i32>,
    Query(query): Query<WhatChangedQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    let mut response = state
        .what_changed
        .what_changed(project_id, &query, ai_call.is_none(), Utc::now())
        .await?;
    if super::persons::may_read_errors(&auth, project_id, &state)
        .await
        .is_err()
    {
        response
            .causes
            .retain(|cause| cause.kind != crate::what_changed::types::CauseKind::ErrorGroup);
    }
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;

    #[tokio::test]
    async fn what_changed_requires_authentication() {
        let (status, _) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/what-changed?metric=visitors",
            None,
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_credential_for_another_project_is_refused() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/2/insights/what-changed?metric=visitors",
            Some(deployment_token(1)),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["title"], "Cross-Project Access Denied");
    }

    #[tokio::test]
    async fn a_limit_over_fifty_is_refused_before_any_query() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/what-changed?metric=visitors&limit=500",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("limit"));
    }

    #[tokio::test]
    async fn an_unknown_metric_is_refused() {
        let (status, _) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/what-changed?metric=happiness",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
