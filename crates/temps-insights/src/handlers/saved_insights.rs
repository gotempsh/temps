// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Saved insights: `/projects/{project_id}/saved-insights` (ADR-126 D10).

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Extension, Json, Router,
};
use chrono::Utc;
use temps_authz::{
    deny_deployment_token, project_permission_guard, project_scope_guard, RequireAuth,
};
use temps_core::problemdetails::Problem;
use temps_core::RequestMetadata;
use tracing::error;
use utoipa::OpenApi;

use super::audit::SavedInsightAudit;
use super::{audit_context, InsightsAppState};
use crate::saved_insights::*;

#[derive(OpenApi)]
#[openapi(
    paths(
        list_saved_insights,
        create_saved_insight,
        get_saved_insight,
        update_saved_insight,
        delete_saved_insight
    ),
    components(schemas(
        SavedInsightDefinition,
        SavedInsightResponse,
        SavedInsightListResponse,
        CreateSavedInsightRequest,
        UpdateSavedInsightRequest,
        temps_analytics_events::types::requests::PropertyColumn,
        temps_analytics_events::types::requests::AggregationLevel
    ))
)]
pub struct SavedInsightsApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/saved-insights",
            get(list_saved_insights).post(create_saved_insight),
        )
        .route(
            "/projects/{project_id}/saved-insights/{saved_insight_id}",
            get(get_saved_insight)
                .patch(update_saved_insight)
                .delete(delete_saved_insight),
        )
}

async fn audit(
    state: &InsightsAppState,
    operation: &'static str,
    context: super::audit::AuditContext,
    insight: &SavedInsightResponse,
) {
    let entry = SavedInsightAudit {
        operation,
        context,
        project_id: insight.project_id,
        saved_insight_id: insight.id,
        name: insight.name.clone(),
        kind: insight.definition.kind(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&entry).await {
        error!(
            project_id = insight.project_id,
            saved_insight_id = insight.id,
            operation,
            error = %e,
            "Failed to write the saved insight audit log"
        );
    }
}

/// The analytics questions this project keeps, newest first.
///
/// Each carries `run_operation_id` and `run_path`: the endpoint, with its
/// window resolved to now, that answers it from current data. Example:
/// `GET /projects/12/saved-insights?kind=retention`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/saved-insights",
    operation_id = "list_saved_insights",
    params(("project_id" = i32, Path, description = "Project ID"), SavedInsightListQuery),
    responses(
        (status = 200, description = "A page of saved insights", body = SavedInsightListResponse),
        (status = 400, description = "Unknown kind"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_saved_insights(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<SavedInsightListQuery>,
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
            .saved_insights
            .list(project_id, &query, Utc::now())
            .await?,
    ))
}

/// Save an analytics question to run again.
///
/// `definition.kind` is `retention`, `impact`, `what_changed`,
/// `funnel_drop_off` or `breakdown`, with that endpoint's parameters;
/// windows are relative (`window_days`, `window_hours`), so it always
/// answers from current data. Parameters are checked against the
/// endpoint's limits; referenced funnels, goals and changes when it runs.
/// Names are unique in the project. Example body: `{"name": "Errors this
/// week", "definition": {"kind": "what_changed", "metric": "error_rate",
/// "window_hours": 168}}`.
#[utoipa::path(
    tag = "Insights",
    post,
    path = "/projects/{project_id}/saved-insights",
    operation_id = "create_saved_insight",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = CreateSavedInsightRequest,
    responses(
        (status = 201, description = "The saved insight", body = SavedInsightResponse),
        (status = 400, description = "Invalid name or definition, such as a funnel step with no next step; the detail names the field"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:write; deployment tokens are refused)"),
        (status = 404, description = "Project not found, or the funnel, deployment, flag change or alarm the definition names is not in the project"),
        (status = 409, description = "The name is taken, or the project keeps the most saved insights allowed"),
        (status = 422, description = "The body does not parse, or has an unknown field"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_saved_insight(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(project_id): Path<i32>,
    Json(request): Json<CreateSavedInsightRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsWrite,
        project_id,
        &state.project_access_checker
    );
    let insight = state
        .saved_insights
        .create(project_id, request, Some(auth.user_id()), Utc::now())
        .await?;
    audit(
        &state,
        "SAVED_INSIGHT_CREATED",
        audit_context(&auth, &metadata),
        &insight,
    )
    .await;
    Ok((StatusCode::CREATED, Json(insight)))
}

/// One saved insight, with the path that answers it now.
///
/// Example: `GET /projects/12/saved-insights/4`, then `GET` its `run_path`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/saved-insights/{saved_insight_id}",
    operation_id = "get_saved_insight",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("saved_insight_id" = i32, Path, description = "Saved insight ID")
    ),
    responses(
        (status = 200, description = "The saved insight", body = SavedInsightResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "No saved insight with this id in the project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_saved_insight(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path((project_id, saved_insight_id)): Path<(i32, i32)>,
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
            .saved_insights
            .get(project_id, saved_insight_id, Utc::now())
            .await?,
    ))
}

/// Rename, describe or redefine a saved insight.
///
/// Fields left out keep their value; an empty `description` clears it.
/// Example body: `{"definition": {"kind": "retention", "cohorts": 12}}`.
#[utoipa::path(
    tag = "Insights",
    patch,
    path = "/projects/{project_id}/saved-insights/{saved_insight_id}",
    operation_id = "update_saved_insight",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("saved_insight_id" = i32, Path, description = "Saved insight ID")
    ),
    request_body = UpdateSavedInsightRequest,
    responses(
        (status = 200, description = "The saved insight", body = SavedInsightResponse),
        (status = 400, description = "Invalid name or definition, such as a funnel step with no next step; the detail names the field"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:write; deployment tokens are refused)"),
        (status = 404, description = "No saved insight with this id in the project, or the funnel, deployment, flag change or alarm the definition names is not in it"),
        (status = 409, description = "The new name is taken"),
        (status = 422, description = "The body does not parse, or has an unknown field"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_saved_insight(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, saved_insight_id)): Path<(i32, i32)>,
    Json(request): Json<UpdateSavedInsightRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsWrite,
        project_id,
        &state.project_access_checker
    );
    let insight = state
        .saved_insights
        .update(project_id, saved_insight_id, request, Utc::now())
        .await?;
    audit(
        &state,
        "SAVED_INSIGHT_UPDATED",
        audit_context(&auth, &metadata),
        &insight,
    )
    .await;
    Ok(Json(insight))
}

/// Delete a saved insight. Only the saved question goes; no data does.
///
/// Returns what was deleted. Example: `DELETE /projects/12/saved-insights/4`.
#[utoipa::path(
    tag = "Insights",
    delete,
    path = "/projects/{project_id}/saved-insights/{saved_insight_id}",
    operation_id = "delete_saved_insight",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("saved_insight_id" = i32, Path, description = "Saved insight ID")
    ),
    responses(
        (status = 200, description = "The deleted saved insight", body = SavedInsightResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:write; deployment tokens are refused)"),
        (status = 404, description = "No saved insight with this id in the project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_saved_insight(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, saved_insight_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsWrite,
        project_id,
        &state.project_access_checker
    );
    let insight = state
        .saved_insights
        .delete(project_id, saved_insight_id, Utc::now())
        .await?;
    audit(
        &state,
        "SAVED_INSIGHT_DELETED",
        audit_context(&auth, &metadata),
        &insight,
    )
    .await;
    Ok(Json(insight))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;

    const BODY: &str =
        r#"{"name":"Errors","definition":{"kind":"what_changed","metric":"error_rate"}}"#;

    #[tokio::test]
    async fn saved_insights_require_authentication() {
        let (status, _) = send(
            state(empty_db()),
            "GET",
            "/projects/1/saved-insights",
            None,
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_reader_cannot_save_an_insight() {
        let (status, body) = send(
            state(empty_db()),
            "POST",
            "/projects/1/saved-insights",
            Some(reader()),
            Some(BODY),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn a_deployment_token_cannot_save_an_insight() {
        let (status, body) = send(
            state(empty_db()),
            "POST",
            "/projects/1/saved-insights",
            Some(deployment_token(1)),
            Some(BODY),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn a_credential_for_another_project_is_refused() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/2/saved-insights/1",
            Some(deployment_token(1)),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["title"], "Cross-Project Access Denied");
    }

    #[tokio::test]
    async fn an_invalid_definition_is_refused_before_any_query() {
        let (status, body) = send(
            state(empty_db()),
            "POST",
            "/projects/1/saved-insights",
            Some(admin()),
            Some(r#"{"name":"Cohorts","definition":{"kind":"retention","cohorts":40}}"#),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("cohorts"));
    }

    #[tokio::test]
    async fn an_unknown_kind_is_refused() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/saved-insights?kind=sql",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    /// No saved insight and no project: a 404, like the capability
    /// endpoint, not an empty list.
    #[tokio::test]
    async fn listing_an_unknown_project_is_a_problem_details_404() {
        use std::collections::BTreeMap;
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![BTreeMap::from([(
                "num_items".to_string(),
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
            "/projects/404/saved-insights",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["detail"], "Project 404 not found");
    }

    #[tokio::test]
    async fn an_empty_list_of_a_live_project_is_200() {
        use std::collections::BTreeMap;
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![BTreeMap::from([(
                "num_items".to_string(),
                sea_orm::Value::from(0i64),
            )])]])
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()])
            .append_query_results([vec![BTreeMap::from([(
                "found".to_string(),
                sea_orm::Value::from(true),
            )])]]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/1/saved-insights",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 0);
    }
}
