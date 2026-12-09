// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /projects/{project_id}/insights/retention` (ADR-126 D10).

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use chrono::Utc;
use temps_authz::{project_permission_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use utoipa::OpenApi;

use super::InsightsAppState;
use crate::retention::{
    RetentionCohort, RetentionPeriod, RetentionQuery, RetentionResponse, RetentionSplitKind,
};

#[derive(OpenApi)]
#[openapi(
    paths(get_retention),
    components(schemas(
        RetentionResponse,
        RetentionCohort,
        RetentionPeriod,
        RetentionSplitKind
    ))
)]
pub struct RetentionApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new().route(
        "/projects/{project_id}/insights/retention",
        get(get_retention),
    )
}

/// Do visitors come back, week after week?
///
/// Weekly cohorts (1 to 12, default 8) of visitors by the week of their first
/// start event (default a page view, or any event name such as `signup`),
/// and for each the share that did the return event in each later week (1
/// to 12, default 8; period 0 is the cohort's own week). Split each cohort
/// by the flag variant a visitor saw (`split=flag_variant&flag_key=..`) or by
/// whether they hit an error in their first session
/// (`split=error_in_first_session`, PostgreSQL events only). A split reads
/// at most 50,000 cohort visitors: past that, a fixed sample of them, with
/// `sampled: true` and `visitors_total` counting all of them. A project in
/// cookieless mode gets 422 with type
/// `https://temps.sh/probs/retention-unavailable-cookieless`: a visitor
/// there lasts one day. Example:
/// `GET /projects/12/insights/retention?start_event=signup&cohorts=6&periods=6`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/retention",
    operation_id = "get_retention",
    params(("project_id" = i32, Path, description = "Project ID"), RetentionQuery),
    responses(
        (status = 200, description = "Weekly cohorts and their return rates", body = RetentionResponse),
        (status = 400, description = "Cohorts or periods outside 1 to 12, a first week in the future, or a flag split without flag_key"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Project not found"),
        (status = 422, description = "The project is cookieless, or the error split is asked of ClickHouse events"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_retention(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<RetentionQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    Ok(Json(
        state
            .retention
            .retention(project_id, &query, Utc::now())
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;

    #[tokio::test]
    async fn retention_requires_authentication() {
        let (status, _) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/retention",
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
            "/projects/2/insights/retention",
            Some(deployment_token(1)),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["title"], "Cross-Project Access Denied");
    }

    #[tokio::test]
    async fn more_than_twelve_cohorts_are_refused_before_any_query() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/retention?cohorts=20",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("cohorts"));
    }
}
