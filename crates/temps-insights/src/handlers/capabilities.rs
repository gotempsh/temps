// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /projects/{project_id}/insights/capabilities`.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use temps_authz::{project_permission_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use utoipa::OpenApi;

use super::InsightsAppState;
use crate::capabilities::{FeatureCapability, InsightsCapabilities, InsightsFeature};

#[derive(OpenApi)]
#[openapi(
    paths(get_insights_capabilities),
    components(schemas(InsightsCapabilities, FeatureCapability, InsightsFeature))
)]
pub struct CapabilitiesApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new().route(
        "/projects/{project_id}/insights/capabilities",
        get(get_insights_capabilities),
    )
}

/// What the insights API can answer for a project.
///
/// Call this first. For each insight it says whether it works now
/// (`configured`), whether this installation's storage can compute it at all
/// (`supported_on_backend`), and when not, why (`reason`) and where to set it
/// up (`setup_path`, a web console route such as `/projects/shop/revenue`). Also reports where events and request logs are stored
/// and whether the project tracks visitors cookieless. Example:
/// `GET /projects/12/insights/capabilities`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/capabilities",
    operation_id = "get_insights_capabilities",
    params(("project_id" = i32, Path, description = "Project ID")),
    responses(
        (status = 200, description = "What can be answered for the project", body = InsightsCapabilities),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_insights_capabilities(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    Ok(Json(state.capabilities.for_project(project_id).await?))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn capabilities_require_authentication() {
        let (status, _) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/capabilities",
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
            "/projects/2/insights/capabilities",
            Some(deployment_token(1)),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["title"], "Cross-Project Access Denied");
    }

    #[tokio::test]
    async fn a_reader_sees_what_is_missing() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![
            BTreeMap::from([
                ("slug".to_string(), sea_orm::Value::from("shop")),
                (
                    "identity_mode".to_string(),
                    sea_orm::Value::from("persistent"),
                ),
                ("has_goals".to_string(), false.into()),
                ("has_funnels".to_string(), false.into()),
                ("has_revenue_integration".to_string(), true.into()),
                ("has_ai_usage".to_string(), false.into()),
            ]),
        ]]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/1/insights/capabilities",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["events_backend"], "postgres");
        let conversions = body["features"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["feature"] == "person_conversions")
            .unwrap();
        assert_eq!(conversions["configured"], false);
        assert_eq!(
            conversions["setup_path"],
            "/projects/shop/analytics/conversions"
        );
    }

    #[tokio::test]
    async fn an_unknown_project_is_a_problem_details_404() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/9/insights/capabilities",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["detail"], "Project 9 not found");
    }
}
