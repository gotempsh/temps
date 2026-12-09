// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /projects/{project_id}/insights/funnels/{funnel_id}/drop-off`.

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
use crate::funnels::{
    DropOffErrorGroup, DropOffLatency, DropOffQuery, DropOffReplay, DropOffReplays,
    DropOffResponse, ShareDifference, UnavailableSection,
};

#[derive(OpenApi)]
#[openapi(
    paths(explain_funnel_drop_off),
    components(schemas(
        DropOffResponse,
        DropOffErrorGroup,
        DropOffLatency,
        DropOffReplays,
        DropOffReplay,
        ShareDifference,
        UnavailableSection,
    ))
)]
pub struct FunnelsApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new().route(
        "/projects/{project_id}/insights/funnels/{funnel_id}/drop-off",
        get(explain_funnel_drop_off),
    )
}

/// Why do sessions leave a funnel at this step?
///
/// Splits the sessions that reached `step` into those that went on to the
/// next step and those that did not (the most recent 2,000 of each, in a
/// window of at most 90 days), and compares them: the error groups they
/// hit, the latency of their requests, their browsers and devices, and the
/// replays recorded meanwhile, with the record and visitor ids a replay
/// page takes. `findings` lists the largest differences in plain sentences. Example:
/// `GET /projects/12/insights/funnels/3/drop-off?step=2`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/funnels/{funnel_id}/drop-off",
    operation_id = "explain_funnel_drop_off",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("funnel_id" = i32, Path, description = "Funnel ID"),
        DropOffQuery
    ),
    responses(
        (status = 200, description = "The two sides of the step compared", body = DropOffResponse),
        (status = 400, description = "Invalid step or window"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Funnel not found in the project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn explain_funnel_drop_off(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path((project_id, funnel_id)): Path<(i32, i32)>,
    Query(query): Query<DropOffQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    let mut response = state
        .drop_off
        .explain(project_id, funnel_id, &query, Utc::now())
        .await?;
    if super::persons::may_read_errors(&auth, project_id, &state)
        .await
        .is_err()
    {
        response.errors.clear();
        response
            .unavailable
            .push(crate::funnels::UnavailableSection {
                section: "errors".to_string(),
                reason: crate::what_changed::service::ERRORS_NEED_PERMISSION.to_string(),
            });
        response.findings = crate::funnels::service::findings(&response);
    }
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn drop_off_requires_authentication() {
        let (status, _) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/funnels/3/drop-off?step=1",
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
            "/projects/2/insights/funnels/3/drop-off?step=1",
            Some(deployment_token(1)),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["title"], "Cross-Project Access Denied");
    }

    #[tokio::test]
    async fn a_window_over_ninety_days_is_refused_before_any_query() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/funnels/3/drop-off?step=1&start=2026-01-01T00:00:00Z&end=2026-06-01T00:00:00Z",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("90 days"));
    }

    #[tokio::test]
    async fn a_funnel_of_another_project_is_a_problem_details_404() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/1/insights/funnels/3/drop-off?step=1",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["detail"], "Funnel 3 not found in project 1");
    }
}
