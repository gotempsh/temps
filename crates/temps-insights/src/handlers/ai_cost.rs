// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /projects/{project_id}/insights/ai-cost/customers`.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use chrono::Utc;
use temps_authz::{
    deny_deployment_token, project_permission_guard, project_scope_guard, RequireAuth,
};
use temps_core::problemdetails::Problem;
use utoipa::OpenApi;

use super::InsightsAppState;
use crate::ai_cost::{AiCostByCustomerResponse, AiCostQuery, CustomerAiCost, PlanAiCost};

#[derive(OpenApi)]
#[openapi(
    paths(list_ai_cost_by_customer),
    components(schemas(AiCostByCustomerResponse, CustomerAiCost, PlanAiCost))
)]
pub struct AiCostApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new().route(
        "/projects/{project_id}/insights/ai-cost/customers",
        get(list_ai_cost_by_customer),
    )
}

/// What does each customer cost in AI, against what they pay?
///
/// AI gateway cost in a window (default 30 days, at most 90) per person,
/// most expensive first, with their `plan` trait, their recurring revenue
/// and, when they pay in dollars, cost as a share of it; plus cost per plan.
/// A request counts for a person only when it carries the tag
/// `user:<user id>` (header `x-tags`) and the project knows that person;
/// the rest is reported as unattributed, never spread. Example:
/// `GET /projects/12/insights/ai-cost/customers?plan=pro`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/ai-cost/customers",
    operation_id = "list_ai_cost_by_customer",
    params(("project_id" = i32, Path, description = "Project ID"), AiCostQuery),
    responses(
        (status = 200, description = "AI cost per customer and per plan", body = AiCostByCustomerResponse),
        (status = 400, description = "Invalid window"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read; deployment tokens are refused)"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_ai_cost_by_customer(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<AiCostQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    // Named customers with their plan and recurring revenue are a person's
    // data, which a machine token never reads.
    deny_deployment_token!(auth);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    Ok(Json(
        state
            .ai_cost
            .by_customer(project_id, &query, Utc::now())
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;

    #[tokio::test]
    async fn ai_cost_requires_authentication() {
        let (status, _) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/ai-cost/customers",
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
            "/projects/2/insights/ai-cost/customers",
            Some(deployment_token(1)),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["title"], "Cross-Project Access Denied");
    }

    #[tokio::test]
    async fn a_deployment_token_cannot_read_customers_ai_cost() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/ai-cost/customers",
            Some(deployment_token(1)),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_ne!(body["title"], "Cross-Project Access Denied");
    }

    #[tokio::test]
    async fn a_window_over_ninety_days_is_refused_before_any_query() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/ai-cost/customers?start=2026-01-01T00:00:00Z&end=2026-06-01T00:00:00Z",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("90 days"));
    }
}
