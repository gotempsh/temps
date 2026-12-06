// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Experiments (ADR-126 D7): define, start, stop, read results, and the
//! project's safety settings.
//!
//! Reads need `analytics:read`. Writes change a flag (its exposure rate, and
//! its rules when a stop serves the control), so they need `flags:write`,
//! and deleting needs `flags:delete`. Every write is audit-logged.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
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

use super::audit::{ExperimentAudit, ExperimentSafetySettingsUpdatedAudit};
use super::{audit_context, InsightsAppState};
use crate::experiments::*;
use crate::funnels::UnavailableSection;

#[derive(OpenApi)]
#[openapi(
    paths(
        list_experiments,
        create_experiment,
        get_experiment,
        update_experiment,
        delete_experiment,
        start_experiment,
        stop_experiment,
        get_experiment_results,
        get_experiment_safety_settings,
        update_experiment_safety_settings,
    ),
    components(schemas(
        ExperimentStatus,
        CreateExperimentRequest,
        UpdateExperimentRequest,
        StopExperimentRequest,
        ReplacedEnvironment,
        ExperimentResponse,
        ExperimentListResponse,
        VariantResult,
        MetricResult,
        SafetyCheck,
        ExperimentResultsResponse,
        ExperimentSafetySettings,
        UpdateExperimentSafetySettingsRequest,
        UnavailableSection,
    ))
)]
pub struct ExperimentsApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/experiments",
            get(list_experiments).post(create_experiment),
        )
        .route(
            "/projects/{project_id}/experiments/{experiment_id}",
            get(get_experiment)
                .patch(update_experiment)
                .delete(delete_experiment),
        )
        .route(
            "/projects/{project_id}/experiments/{experiment_id}/start",
            post(start_experiment),
        )
        .route(
            "/projects/{project_id}/experiments/{experiment_id}/stop",
            post(stop_experiment),
        )
        .route(
            "/projects/{project_id}/experiments/{experiment_id}/results",
            get(get_experiment_results),
        )
        .route(
            "/projects/{project_id}/experiment-safety-settings",
            get(get_experiment_safety_settings).put(update_experiment_safety_settings),
        )
}

async fn audit(
    state: &InsightsAppState,
    operation: &'static str,
    context: super::audit::AuditContext,
    experiment: &ExperimentResponse,
    detail: Option<String>,
) {
    let entry = ExperimentAudit {
        operation,
        context,
        project_id: experiment.project_id,
        experiment_id: experiment.id,
        flag_key: experiment.flag_key.clone(),
        name: experiment.name.clone(),
        status: experiment.status.as_str().to_string(),
        detail,
    };
    if let Err(e) = state.audit_service.create_audit_log(&entry).await {
        error!(
            project_id = experiment.project_id,
            experiment_id = experiment.id,
            operation,
            error = %e,
            "Failed to write the experiment audit log"
        );
    }
}

/// Which experiments does this project have?
///
/// Newest first, optionally only one state. Example:
/// `GET /projects/12/experiments?status=running`.
#[utoipa::path(
    tag = "Experiments",
    get,
    path = "/projects/{project_id}/experiments",
    operation_id = "list_experiments",
    params(("project_id" = i32, Path, description = "Project ID"), ExperimentListQuery),
    responses(
        (status = 200, description = "A page of experiments", body = ExperimentListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_experiments(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<ExperimentListQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    Ok(Json(state.experiments.list(project_id, &query).await?))
}

/// Define an experiment on a flag's variants.
///
/// Created as a draft; nothing is recorded until it is started. The flag
/// must declare the variants. Exactly one primary metric: a goal or a
/// funnel. Example body: `{"name": "New checkout button", "flag_key":
/// "checkout-button", "control_variant": "control", "primary_goal_id": 3}`.
#[utoipa::path(
    tag = "Experiments",
    post,
    path = "/projects/{project_id}/experiments",
    operation_id = "create_experiment",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = CreateExperimentRequest,
    responses(
        (status = 201, description = "The draft", body = ExperimentResponse),
        (status = 400, description = "Invalid definition; the detail names the field"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires flags:write)"),
        (status = 404, description = "Flag, goal or funnel not found in the project"),
        (status = 409, description = "The flag is archived"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_experiment(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(project_id): Path<i32>,
    Json(request): Json<CreateExperimentRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, FlagsWrite, project_id, &state.project_access_checker);
    let experiment = state
        .experiments
        .create(project_id, request, Some(auth.user_id()), Utc::now())
        .await?;
    audit(
        &state,
        "EXPERIMENT_CREATED",
        audit_context(&auth, &metadata),
        &experiment,
        None,
    )
    .await;
    Ok((StatusCode::CREATED, Json(experiment)))
}

/// One experiment, its definition and state.
///
/// Example: `GET /projects/12/experiments/5`.
#[utoipa::path(
    tag = "Experiments",
    get,
    path = "/projects/{project_id}/experiments/{experiment_id}",
    operation_id = "get_experiment",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("experiment_id" = i32, Path, description = "Experiment ID")
    ),
    responses(
        (status = 200, description = "The experiment", body = ExperimentResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Experiment not found in the project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_experiment(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path((project_id, experiment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    Ok(Json(
        state.experiments.get(project_id, experiment_id).await?,
    ))
}

/// Change a draft experiment.
///
/// Absent fields stay; setting one primary metric clears the other. Only a
/// draft can change. Example body: `{"secondary_goal_ids": [4, 7]}`.
#[utoipa::path(
    tag = "Experiments",
    patch,
    path = "/projects/{project_id}/experiments/{experiment_id}",
    operation_id = "update_experiment",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("experiment_id" = i32, Path, description = "Experiment ID")
    ),
    request_body = UpdateExperimentRequest,
    responses(
        (status = 200, description = "The updated draft", body = ExperimentResponse),
        (status = 400, description = "Invalid definition; the detail names the field"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires flags:write)"),
        (status = 404, description = "Experiment, goal or funnel not found in the project"),
        (status = 409, description = "The experiment is not a draft"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_experiment(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, experiment_id)): Path<(i32, i32)>,
    Json(request): Json<UpdateExperimentRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, FlagsWrite, project_id, &state.project_access_checker);
    let experiment = state
        .experiments
        .update(project_id, experiment_id, request, Utc::now())
        .await?;
    audit(
        &state,
        "EXPERIMENT_UPDATED",
        audit_context(&auth, &metadata),
        &experiment,
        None,
    )
    .await;
    Ok(Json(experiment))
}

/// Delete an experiment that is not running, with its exposures.
///
/// The flag is not touched. Example: `DELETE /projects/12/experiments/5`.
#[utoipa::path(
    tag = "Experiments",
    delete,
    path = "/projects/{project_id}/experiments/{experiment_id}",
    operation_id = "delete_experiment",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("experiment_id" = i32, Path, description = "Experiment ID")
    ),
    responses(
        (status = 200, description = "The deleted experiment", body = ExperimentResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires flags:delete)"),
        (status = 404, description = "Experiment not found in the project"),
        (status = 409, description = "The experiment is running; stop it first"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_experiment(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, experiment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, FlagsDelete, project_id, &state.project_access_checker);
    let experiment = state.experiments.delete(project_id, experiment_id).await?;
    audit(
        &state,
        "EXPERIMENT_DELETED",
        audit_context(&auth, &metadata),
        &experiment,
        None,
    )
    .await;
    Ok(Json(experiment))
}

/// Start a draft experiment.
///
/// Raises the flag's exposure sample rate to the experiment's (the previous
/// rate is restored when it ends) and records the first variant each
/// visitor sees from now on, for `planned_days`. A flag runs one experiment
/// at a time. Example: `POST /projects/12/experiments/5/start`.
#[utoipa::path(
    tag = "Experiments",
    post,
    path = "/projects/{project_id}/experiments/{experiment_id}/start",
    operation_id = "start_experiment",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("experiment_id" = i32, Path, description = "Experiment ID")
    ),
    responses(
        (status = 200, description = "The running experiment", body = ExperimentResponse),
        (status = 400, description = "The definition no longer holds (a variant, goal or funnel was removed)"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires flags:write)"),
        (status = 404, description = "Experiment not found in the project"),
        (status = 409, description = "Not a draft, or the flag already runs an experiment"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn start_experiment(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, experiment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, FlagsWrite, project_id, &state.project_access_checker);
    let experiment = state
        .experiments
        .start(project_id, experiment_id, Utc::now())
        .await?;
    let detail = Some(format!(
        "flag exposure sample rate raised to at least {} (was {})",
        experiment.exposure_sample_rate,
        experiment
            .previous_exposure_sample_rate
            .map(|r| r.to_string())
            .unwrap_or_else(|| "unknown".into())
    ));
    audit(
        &state,
        "EXPERIMENT_STARTED",
        audit_context(&auth, &metadata),
        &experiment,
        detail,
    )
    .await;
    Ok(Json(experiment))
}

/// Stop a running experiment early.
///
/// Restores the flag's exposure sample rate. With `serve_control` the flag
/// also serves the control variant in every environment, and the rules it
/// replaced are kept on the experiment. Example body: `{"reason": "Checkout
/// errors on Safari", "serve_control": true}`.
#[utoipa::path(
    tag = "Experiments",
    post,
    path = "/projects/{project_id}/experiments/{experiment_id}/stop",
    operation_id = "stop_experiment",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("experiment_id" = i32, Path, description = "Experiment ID")
    ),
    request_body = StopExperimentRequest,
    responses(
        (status = 200, description = "The stopped experiment", body = ExperimentResponse),
        (status = 400, description = "Missing reason, or the control variant is no longer declared"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires flags:write)"),
        (status = 404, description = "Experiment not found in the project"),
        (status = 409, description = "Not running, or the flag changed while its rules were replaced"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn stop_experiment(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, experiment_id)): Path<(i32, i32)>,
    Json(request): Json<StopExperimentRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, FlagsWrite, project_id, &state.project_access_checker);
    let experiment = state
        .experiments
        .end(
            project_id,
            experiment_id,
            ExperimentStatus::Stopped,
            Some(request.reason.clone()),
            request.serve_control,
            Utc::now(),
        )
        .await?;
    let detail = Some(format!(
        "{}; served the control in {} environment(s)",
        request.reason,
        experiment.replaced_rules.len()
    ));
    audit(
        &state,
        "EXPERIMENT_STOPPED",
        audit_context(&auth, &metadata),
        &experiment,
        detail,
    )
    .await;
    Ok(Json(experiment))
}

/// Which variant is winning, and is any of them unsafe?
///
/// Per metric and variant: exposed visitors, conversions after exposure,
/// the rate with a 95% Wilson interval, lift over control and the
/// probability of being best (Beta(1, 1) prior). Safety checks compare each
/// variant's error rate and p95 latency with control against the project's
/// thresholds. `findings` says it in sentences. Example:
/// `GET /projects/12/experiments/5/results`.
#[utoipa::path(
    tag = "Experiments",
    get,
    path = "/projects/{project_id}/experiments/{experiment_id}/results",
    operation_id = "get_experiment_results",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("experiment_id" = i32, Path, description = "Experiment ID")
    ),
    responses(
        (status = 200, description = "Results and safety checks", body = ExperimentResultsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Experiment not found in the project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_experiment_results(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path((project_id, experiment_id)): Path<(i32, i32)>,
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
            .experiments
            .results(project_id, experiment_id, Utc::now())
            .await?,
    ))
}

/// How are this project's experiments kept safe?
///
/// Whether a breach stops an experiment automatically and the thresholds;
/// the defaults (`is_default`) until saved. Example:
/// `GET /projects/12/experiment-safety-settings`.
#[utoipa::path(
    tag = "Experiments",
    get,
    path = "/projects/{project_id}/experiment-safety-settings",
    operation_id = "get_experiment_safety_settings",
    params(("project_id" = i32, Path, description = "Project ID")),
    responses(
        (status = 200, description = "The settings", body = ExperimentSafetySettings),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_experiment_safety_settings(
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
    Ok(Json(state.experiments.safety_settings(project_id).await?))
}

/// Change how experiments are kept safe.
///
/// With `auto_stop` a breach stops the experiment and serves the control
/// everywhere; without it a breach is only notified. Absent fields stay.
/// Example body: `{"auto_stop": true, "max_error_rate_increase": 0.01}`.
#[utoipa::path(
    tag = "Experiments",
    put,
    path = "/projects/{project_id}/experiment-safety-settings",
    operation_id = "update_experiment_safety_settings",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = UpdateExperimentSafetySettingsRequest,
    responses(
        (status = 200, description = "The saved settings", body = ExperimentSafetySettings),
        (status = 400, description = "A threshold out of range; the detail names it"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires flags:write)"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_experiment_safety_settings(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(project_id): Path<i32>,
    Json(request): Json<UpdateExperimentSafetySettingsRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, FlagsWrite, project_id, &state.project_access_checker);
    let (before, after) = state
        .experiments
        .update_safety_settings(project_id, request, Some(auth.user_id()), Utc::now())
        .await?;
    let entry = ExperimentSafetySettingsUpdatedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        before,
        after: after.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&entry).await {
        error!(project_id, error = %e, "Failed to write the experiment safety settings audit log");
    }
    Ok(Json(after))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn reads_and_writes_require_authentication() {
        for (method, uri) in [
            ("GET", "/projects/1/experiments"),
            ("GET", "/projects/1/experiments/5/results"),
            ("POST", "/projects/1/experiments/5/start"),
            ("PUT", "/projects/1/experiment-safety-settings"),
        ] {
            let (status, _) = send(state(empty_db()), method, uri, None, None, false).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn a_credential_for_another_project_is_refused() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/2/experiments",
            Some(deployment_token(1)),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["title"], "Cross-Project Access Denied");
    }

    #[tokio::test]
    async fn a_reader_cannot_start_an_experiment() {
        let (status, body) = send(
            state(empty_db()),
            "POST",
            "/projects/1/experiments/5/start",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn an_unknown_experiment_is_a_problem_details_404() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()]);
        let (status, body) = send(
            state(db),
            "GET",
            "/projects/1/experiments/77",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["detail"], "Experiment 77 not found in project 1");
    }

    #[tokio::test]
    async fn settings_out_of_range_are_refused_before_any_query() {
        let (status, body) = send(
            state(empty_db()),
            "PUT",
            "/projects/1/experiment-safety-settings",
            Some(admin()),
            Some(r#"{"max_error_rate_increase": 2.0}"#),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"]
            .as_str()
            .unwrap()
            .contains("max_error_rate_increase"));
    }
}
