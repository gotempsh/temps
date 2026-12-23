// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /projects/{project_id}/insights/errors` and
//! `GET /projects/{project_id}/insights/page-speed`.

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
use crate::errors::{
    ErrorGroupImpact, ErrorImpactQuery, ErrorImpactResponse, Money, PageSpeedConversion,
    PageSpeedQuery, PageSpeedResponse, RevenueAmount,
};

#[derive(OpenApi)]
#[openapi(
    paths(rank_errors_by_impact, compare_page_speed_conversion),
    components(schemas(
        ErrorImpactResponse,
        ErrorGroupImpact,
        Money,
        RevenueAmount,
        PageSpeedResponse,
        PageSpeedConversion,
    ))
)]
pub struct ErrorsApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/insights/errors",
            get(rank_errors_by_impact),
        )
        .route(
            "/projects/{project_id}/insights/page-speed",
            get(compare_page_speed_conversion),
        )
}

/// Which errors hurt the most people and the most revenue?
///
/// Ranks the error groups seen in a window (default the last 7 days, at
/// most 90) by the paying customers they reached (active or past-due
/// subscriptions matched through the `customer_ref` trait), then the
/// identified persons, then the visitors. Each group carries the monthly
/// recurring revenue of those customers and the goal revenue of the
/// affected visitors, per currency. Events with no visitor (server-side
/// errors) are counted in `events_without_visitor`. Example:
/// `GET /projects/12/insights/errors?page_size=10`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/errors",
    operation_id = "rank_errors_by_impact",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ErrorImpactQuery
    ),
    responses(
        (status = 200, description = "Error groups, most damaging first", body = ErrorImpactResponse),
        (status = 400, description = "Invalid window"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn rank_errors_by_impact(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<ErrorImpactQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    // Error titles quote exception messages, readable only with
    // `error_tracking:read`.
    project_permission_guard!(
        auth,
        ErrorTrackingRead,
        project_id,
        &state.project_access_checker
    );
    Ok(Json(
        state
            .error_impact
            .rank_errors(project_id, &query, Utc::now())
            .await?,
    ))
}

/// Do slow pages convert less?
///
/// For the most visited pages with Web Vitals (default 20, at most 100),
/// splits visitors by their slowest Largest Contentful Paint on the page:
/// at most 2,500 ms is fast, above is slow. Compares how many of each side
/// converted on the goal after that load, with a 95% interval once both
/// sides have 30 visitors. `verdict` is `slower_converts_less`,
/// `slower_converts_more`, `no_significant_difference` or
/// `not_enough_data`. The goal defaults to the project's first. Example:
/// `GET /projects/12/insights/page-speed?goal_id=4`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/page-speed",
    operation_id = "compare_page_speed_conversion",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        PageSpeedQuery
    ),
    responses(
        (status = 200, description = "Conversion of fast and slow loads per page", body = PageSpeedResponse),
        (status = 400, description = "Invalid window"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Goal not found in the project"),
        (status = 422, description = "The project defines no conversion goals; the detail says where to create one"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn compare_page_speed_conversion(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<PageSpeedQuery>,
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
            .error_impact
            .page_speed(project_id, &query, Utc::now())
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn both_reads_require_authentication() {
        for uri in [
            "/projects/1/insights/errors",
            "/projects/1/insights/page-speed",
        ] {
            let (status, _) = send(state(empty_db()), "GET", uri, None, None, false).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_credential_for_another_project_is_refused() {
        for uri in [
            "/projects/2/insights/errors",
            "/projects/2/insights/page-speed",
        ] {
            let (status, body) = send(
                state(empty_db()),
                "GET",
                uri,
                Some(deployment_token(1)),
                None,
                false,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(body["title"], "Cross-Project Access Denied");
        }
    }

    #[tokio::test]
    async fn ranking_errors_needs_error_tracking_read_too() {
        // An API reader holds analytics:read but not error_tracking:read,
        // and error titles quote exception messages.
        let api_reader =
            temps_authz::AuthContext::new_session(test_user(), temps_authz::Role::ApiReader);
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/errors",
            Some(api_reader),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn a_window_over_ninety_days_is_refused_before_any_query() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/errors?start=2026-01-01T00:00:00Z&end=2026-06-01T00:00:00Z",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("90 days"));
    }

    #[tokio::test]
    async fn page_speed_without_goals_says_where_to_create_one() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()])
            .append_query_results([vec![BTreeMap::from([(
                "slug".to_string(),
                sea_orm::Value::from("shop"),
            )])]]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/1/insights/page-speed",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["title"], "Not Configured");
        let detail = body["detail"].as_str().unwrap();
        // A console route, by slug, not an API path.
        assert!(
            detail.contains("/projects/shop/analytics/conversions"),
            "{detail}"
        );
        assert_eq!(body["setup_path"], "/projects/shop/analytics/conversions");
    }

    #[tokio::test]
    async fn an_unknown_goal_is_a_problem_details_404() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/1/insights/page-speed?goal_id=77",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["detail"], "Goal 77 not found in project 1");
    }
}
