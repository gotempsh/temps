// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Impact of a change on visitors, conversion, bounce, errors, latency and
//! revenue (ADR-126 D4).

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
use crate::impact::{
    ChangeEvent, ChangeInterval, ChangeKind, DeploymentImpactListQuery,
    DeploymentImpactListResponse, DeploymentImpactQuery, DeploymentImpactSummary, ImpactComparison,
    ImpactMetric, ImpactQuery, ImpactResponse, ImpactService, ImpactVerdict, ImpactWindow,
    UnavailableMetric,
};

#[derive(OpenApi)]
#[openapi(
    paths(get_change_impact, get_deployment_impact, list_deployment_impacts),
    components(schemas(
        ImpactResponse,
        ImpactComparison,
        ImpactWindow,
        ChangeInterval,
        ChangeEvent,
        ChangeKind,
        ImpactMetric,
        ImpactVerdict,
        UnavailableMetric,
        DeploymentImpactListResponse,
        DeploymentImpactSummary,
    ))
)]
pub struct ImpactApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/insights/impact",
            get(get_change_impact),
        )
        .route(
            "/projects/{project_id}/insights/deployments",
            get(list_deployment_impacts),
        )
        .route(
            "/projects/{project_id}/insights/deployments/{deployment_id}/impact",
            get(get_deployment_impact),
        )
}

/// Did a change move the project's metrics?
///
/// Compares a window before a change with a window after it, for a
/// deployment (`change_kind=deployment&change_id=<deployment id>`), a feature
/// flag change (`flag_change` with the audit log id), an alarm (`alarm`, the
/// after window is the time it fired until it resolved) or any instant
/// (`instant&at=<ISO 8601>`). Each metric comes back with both windows'
/// values and sample sizes, the change, a 95% interval and a verdict:
/// `improved`, `regressed`, `no_significant_change` or `not_enough_data`
/// with the reason. Visitors and revenue are compared with the same clock
/// hours on earlier days (listed under `baseline`), not with the hours just
/// before, so a deploy at night is not read as a drop. Metrics the project
/// cannot answer (no goal, no revenue integration) are listed under
/// `unavailable` with where to set them up.
/// Example: `GET /projects/12/insights/impact?change_kind=deployment&change_id=345&metrics=error_rate,p95_latency`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/impact",
    operation_id = "get_change_impact",
    params(("project_id" = i32, Path, description = "Project ID"), ImpactQuery),
    responses(
        (status = 200, description = "Before and after, per metric", body = ImpactResponse),
        (status = 400, description = "Invalid change, metric or window"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Project not found, or the deployment, flag change or alarm is not in it"),
        (status = 500, description = "Every metric failed to load")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_change_impact(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<ImpactQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    let window_hours = ImpactService::window_hours(project_id, query.window_hours)?;
    let metrics = ImpactService::parse_metrics(project_id, query.metrics.as_deref())?;
    let change = state
        .impact
        .change_event(project_id, query.change_kind, query.change_id, query.at)
        .await?;
    let response = state
        .impact
        .compare(
            project_id,
            change,
            &metrics,
            query.goal_id,
            window_hours,
            Utc::now(),
        )
        .await?;
    Ok(Json(response))
}

/// What one deployment did to the project's metrics.
///
/// The same answer as `get_change_impact` for a deployment, centred on the
/// moment it became ready. Example:
/// `GET /projects/12/insights/deployments/345/impact?metrics=error_rate,conversion&goal_id=4`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/deployments/{deployment_id}/impact",
    operation_id = "get_deployment_impact",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("deployment_id" = i32, Path, description = "Deployment ID"),
        DeploymentImpactQuery
    ),
    responses(
        (status = 200, description = "Before and after the deployment, per metric", body = ImpactResponse),
        (status = 400, description = "Invalid metric or window"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Deployment not found in the project"),
        (status = 500, description = "Every metric failed to load")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_deployment_impact(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path((project_id, deployment_id)): Path<(i32, i32)>,
    Query(query): Query<DeploymentImpactQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    let window_hours = ImpactService::window_hours(project_id, query.window_hours)?;
    let metrics = ImpactService::parse_metrics(project_id, query.metrics.as_deref())?;
    let change = state.impact.deployment(project_id, deployment_id).await?;
    let response = state
        .impact
        .compare(
            project_id,
            change,
            &metrics,
            query.goal_id,
            window_hours,
            Utc::now(),
        )
        .await?;
    Ok(Json(response))
}

/// Recent deployments, each with its impact on one metric.
///
/// Deployments that became ready, newest first, paginated (default 20,
/// at most 100), each compared on `metric` (default `error_rate`). Use it to
/// find the deployment that broke something, then call
/// `get_deployment_impact` for every metric. Example:
/// `GET /projects/12/insights/deployments?metric=conversion&goal_id=4&page_size=10`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/deployments",
    operation_id = "list_deployment_impacts",
    params(("project_id" = i32, Path, description = "Project ID"), DeploymentImpactListQuery),
    responses(
        (status = 200, description = "Deployments with their impact", body = DeploymentImpactListResponse),
        (status = 400, description = "Invalid metric or window"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_deployment_impacts(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<DeploymentImpactListQuery>,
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
            .impact
            .list_deployment_impacts(project_id, &query, Utc::now())
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;
    use chrono::{Duration, Utc};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn impact_requires_authentication() {
        for uri in [
            "/projects/1/insights/impact?change_kind=instant&at=2026-11-20T10:00:00Z",
            "/projects/1/insights/deployments/3/impact",
            "/projects/1/insights/deployments",
        ] {
            let (status, _) = send(state(empty_db()), "GET", uri, None, None, false).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_credential_for_another_project_is_refused() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/2/insights/deployments",
            Some(deployment_token(1)),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["title"], "Cross-Project Access Denied");
    }

    #[tokio::test]
    async fn an_instant_needs_at_and_a_window_is_bounded() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/impact?change_kind=instant",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"]
            .as_str()
            .unwrap()
            .contains("`at` is required"));

        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/impact?change_kind=instant&at=2026-11-20T10:00:00Z&window_hours=500",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["detail"].as_str().unwrap().contains("window_hours"));
    }

    #[tokio::test]
    async fn an_unknown_metric_names_the_valid_ones() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/impact?change_kind=instant&at=2026-11-20T10:00:00Z&metrics=happiness",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["detail"]
            .as_str()
            .unwrap()
            .contains("Unknown metric 'happiness'"));
    }

    #[tokio::test]
    async fn an_unknown_deployment_is_a_problem_details_404() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/1/insights/deployments/77/impact",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body["detail"].as_str().unwrap().contains("77"), "{body}");
    }

    /// The project lookup an instant comparison starts with.
    fn project_exists() -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![BTreeMap::from([
            ("found".to_string(), sea_orm::Value::Bool(Some(true))),
        ])]])
    }

    #[tokio::test]
    async fn a_doubled_error_rate_after_an_instant_is_a_regression() {
        // The stub serves 10,000 requests per window: 1% errors before the
        // instant, 2% after.
        let at = (Utc::now() - Duration::hours(48)).format("%Y-%m-%dT%H:%M:%SZ");
        let (status, body) = send(
            state(project_exists()),
            "GET",
            &format!("/projects/1/insights/impact?change_kind=instant&at={at}&metrics=error_rate"),
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let comparison = &body["comparisons"][0];
        assert_eq!(comparison["metric"], "error_rate");
        assert_eq!(comparison["verdict"], "regressed", "{comparison}");
        assert_eq!(comparison["before"]["sample_size"], 10_000);
        assert_eq!(body["window_hours"], 24);
    }

    #[tokio::test]
    async fn listing_deployments_of_an_unknown_project_is_a_problem_details_404() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![BTreeMap::from([(
                "total".to_string(),
                sea_orm::Value::from(0i64),
            )])]])
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()])
            .append_query_results([vec![BTreeMap::from([(
                "found".to_string(),
                sea_orm::Value::from(false),
            )])]]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/404/insights/deployments",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["detail"], "Project 404 not found");
    }
}
