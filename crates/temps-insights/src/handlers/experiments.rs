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
    deny_deployment_token, project_permission_guard, project_scope_guard, AuthContext, RequireAuth,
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
        duplicate_experiment,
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
        DuplicateExperimentResponse,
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
            "/projects/{project_id}/experiments/{experiment_id}/duplicate",
            post(duplicate_experiment),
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
    let mut page = state.experiments.list(project_id, &query).await?;
    if !can_read_flags(&auth, project_id, &state).await {
        page.items = page
            .items
            .into_iter()
            .map(ExperimentResponse::without_flag_rules)
            .collect();
    }
    Ok(Json(page))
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
        (status = 422, description = "The project tracks visitors in cookieless mode, where a returning visitor cannot be kept on the variant they saw"),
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
    Ok((
        StatusCode::CREATED,
        Json(visible_to(&auth, project_id, &state, experiment).await),
    ))
}

/// One experiment, its definition and state.
///
/// `replaced_rules` (the flag rules a stop replaced) is `null` unless the
/// caller can also read the project's flags (`flags:read`). Example:
/// `GET /projects/12/experiments/5`.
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
    let experiment = state.experiments.get(project_id, experiment_id).await?;
    Ok(Json(
        visible_to(&auth, project_id, &state, experiment).await,
    ))
}

/// The experiment as the caller may see it: the flag rules a stop
/// replaced are left out unless the caller may read the project's flags.
/// Every response that carries an experiment, writes included, goes
/// through this, since writing a flag does not imply reading its rules.
async fn visible_to(
    auth: &AuthContext,
    project_id: i32,
    state: &InsightsAppState,
    experiment: ExperimentResponse,
) -> ExperimentResponse {
    if can_read_flags(auth, project_id, state).await {
        experiment
    } else {
        experiment.without_flag_rules()
    }
}

/// Whether the caller may read the project's flags, checked exactly as a
/// flags endpoint checks `flags:read`. A refusal, or a failed check, means
/// no: experiment reads only need `analytics:read`, so the flag rules a
/// stop replaced are left out rather than the read refused.
async fn can_read_flags(auth: &AuthContext, project_id: i32, state: &InsightsAppState) -> bool {
    async fn check(
        auth: &AuthContext,
        project_id: i32,
        state: &InsightsAppState,
    ) -> Result<(), Problem> {
        project_permission_guard!(auth, FlagsRead, project_id, &state.project_access_checker);
        Ok(())
    }
    check(auth, project_id, state).await.is_ok()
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
    Ok(Json(
        visible_to(&auth, project_id, &state, experiment).await,
    ))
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
    Ok(Json(
        visible_to(&auth, project_id, &state, experiment).await,
    ))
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
        (status = 422, description = "The project tracks visitors in cookieless mode, where a returning visitor cannot be kept on the variant they saw"),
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
    Ok(Json(
        visible_to(&auth, project_id, &state, experiment).await,
    ))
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
            StopIntent {
                outcome: ExperimentStatus::Stopped,
                reason: Some(request.reason.clone()),
                serve_control: request.serve_control,
                by: Some(EndedBy::User(auth.user_id())),
            },
            Utc::now(),
        )
        .await?;
    let detail = Some(format!(
        "{}; served the control in {} environment(s)",
        request.reason,
        experiment.replaced_rules.as_ref().map_or(0, Vec::len)
    ));
    audit(
        &state,
        "EXPERIMENT_STOPPED",
        audit_context(&auth, &metadata),
        &experiment,
        detail,
    )
    .await;
    Ok(Json(
        visible_to(&auth, project_id, &state, experiment).await,
    ))
}

/// Run a stopped or completed experiment again, as a new draft.
///
/// A stop is final: running again is a new experiment with its own
/// exposure window. The definition (flag, control, variants, metrics,
/// sample rate, planned days, hypothesis) is copied into a draft named
/// "<name> (2)". What no longer holds (a deleted goal, a variant the flag
/// dropped) is left out and listed in `needs_fixing`; edit the draft, then
/// start it. Example: `POST /projects/12/experiments/5/duplicate`.
#[utoipa::path(
    tag = "Experiments",
    post,
    path = "/projects/{project_id}/experiments/{experiment_id}/duplicate",
    operation_id = "duplicate_experiment",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("experiment_id" = i32, Path, description = "Experiment ID")
    ),
    responses(
        (status = 201, description = "The new draft, and what to fix before it can start", body = DuplicateExperimentResponse),
        (status = 400, description = "The flag declares fewer than two variants now"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires flags:write)"),
        (status = 404, description = "Experiment not found in the project"),
        (status = 409, description = "The experiment is a draft, running or stopping; or its flag is archived"),
        (status = 422, description = "The project tracks visitors in cookieless mode"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn duplicate_experiment(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, experiment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, FlagsWrite, project_id, &state.project_access_checker);
    let copy = state
        .experiments
        .duplicate(project_id, experiment_id, Some(auth.user_id()), Utc::now())
        .await?;
    let detail = Some(if copy.needs_fixing.is_empty() {
        format!("copied from experiment {experiment_id}")
    } else {
        format!(
            "copied from experiment {experiment_id}; to fix: {}",
            copy.needs_fixing.join("; ")
        )
    });
    audit(
        &state,
        "EXPERIMENT_DUPLICATED",
        audit_context(&auth, &metadata),
        &copy.experiment,
        detail,
    )
    .await;
    let experiment = visible_to(&auth, project_id, &state, copy.experiment).await;
    Ok((
        StatusCode::CREATED,
        Json(DuplicateExperimentResponse {
            experiment,
            needs_fixing: copy.needs_fixing,
        }),
    ))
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

    /// A stopped experiment that replaced one environment's rules, with its
    /// flag, as `get` loads it.
    fn stopped_experiment() -> MockDatabase {
        let now = chrono::Utc::now();
        let experiment = temps_entities::experiments::Model {
            id: 5,
            project_id: 1,
            flag_id: 3,
            name: "Checkout button".into(),
            hypothesis: None,
            status: "stopped".into(),
            control_variant: "control".into(),
            variants: vec!["control".into(), "green".into()],
            primary_goal_id: Some(2),
            primary_funnel_id: None,
            secondary_goal_ids: vec![],
            exposure_sample_rate: 1.0,
            previous_exposure_sample_rate: None,
            planned_days: 14,
            started_at: Some(now),
            ends_at: None,
            stopped_at: Some(now),
            stop_reason: Some("done".into()),
            replaced_rules: Some(serde_json::json!([
                {"environment_id": 7, "rules": [], "value_json": "\"green\""}
            ])),
            stop_claimed_at: None,
            stop_outcome: None,
            stop_serve_control: false,
            breach_notified_at: None,
            safety_checked_at: None,
            stop_source: None,
            stopped_by: None,
            created_by: None,
            created_at: now,
            updated_at: now,
        };
        let flag = temps_entities::feature_flags::Model {
            id: 3,
            project_id: 1,
            key: "checkout-button".into(),
            value_type: "string".into(),
            default_value: serde_json::json!("control"),
            description: None,
            salt: "s".into(),
            client_visible: true,
            archived_at: None,
            last_evaluated_at: None,
            variants: serde_json::json!([]),
            exposure_sample_rate: 1.0,
            created_at: now,
            updated_at: now,
        };
        empty_db().append_query_results([vec![(experiment, flag)]])
    }

    #[tokio::test]
    async fn the_replaced_flag_rules_need_flag_read_permission() {
        // An API key that reads analytics but not flags.
        let analytics_only = temps_authz::AuthContext::new_api_key(
            test_user(),
            None,
            Some(vec![temps_authz::Permission::AnalyticsRead]),
            "dashboards".into(),
            4,
        );
        let (status, body) = send(
            state(stopped_experiment()),
            "GET",
            "/projects/1/experiments/5",
            Some(analytics_only),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["flag_key"], "checkout-button");
        assert!(body["replaced_rules"].is_null(), "{body}");

        let (status, body) = send(
            state(stopped_experiment()),
            "GET",
            "/projects/1/experiments/5",
            Some(admin()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["replaced_rules"][0]["environment_id"], 7);
    }

    #[tokio::test]
    async fn a_write_response_hides_the_replaced_flag_rules_without_flag_read() {
        // An API key that may delete flags but not read them.
        let delete_only = temps_authz::AuthContext::new_api_key(
            test_user(),
            None,
            Some(vec![temps_authz::Permission::FlagsDelete]),
            "cleanup".into(),
            4,
        );
        let db = stopped_experiment().append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);
        let (status, body) = send(
            state(db),
            "DELETE",
            "/projects/1/experiments/5",
            Some(delete_only),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], 5);
        assert!(body["replaced_rules"].is_null(), "{body}");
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
    async fn listing_an_unknown_project_is_a_problem_details_404() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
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
            "/projects/404/experiments",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["detail"], "Project 404 not found");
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
