// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `…/environments/{environment_id}/reachability` (ADR 064 D3, D4) and the
//! Cloudflare token check (D8).

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::Serialize;
use temps_auth::permissions::Permission;
use temps_auth::{
    permission_guard, project_permission_guard, project_scope_guard, require_sensitive_action,
    AuthContext, RequireAuth,
};
use temps_core::problemdetails::{self, Problem};
use temps_core::{
    AuditContext, AuditLogger, AuditOperation, ProjectAccessChecker, RequestMetadata,
    SensitiveAction, SensitiveActionAuthorizer,
};
use tracing::error;
use utoipa::OpenApi;

use temps_core::gate::GateKind;

use super::edge_rules::{EdgeRulePurpose, HttpPolicy};
use super::model::{
    ActionKind, AddressAudience, AddressReachability, AddressSource, ApplyRequest, Audience,
    AudienceChoice, DecideRequest, Decision, DnsRecordState, EnvironmentReachability, FindingKind,
    FindingLevel, Intent, InternalReach, InternalState, JournalEntry, JournalState, PlanBlocked,
    PlanOption, PlanOptionKind, PlanRequest, PlanStep, PlannedRecord, PreviousChoice, PrivateDns,
    ReachAction, ReachFinding, ReachState, ReachabilityChoices, ReachabilityPlan, ResumeRequest,
    RunResource, RunState, RunStep, RunStepStatus, RunView, ServiceDefinition, StepKind,
    UndoResult, WayInChoice,
};
use super::plan::permissions_for;
use super::service::{Decided, ReachabilityService};
use super::token_check::{
    PermissionCheck, PermissionState, TokenCheckRequest, TokenCheckResult, TokenPermission,
    ZoneScope,
};

pub struct ReachabilityAppState {
    pub service: Arc<ReachabilityService>,
    pub audit_service: Arc<dyn AuditLogger>,
    pub project_access_checker: Option<Arc<dyn ProjectAccessChecker>>,
    pub sensitive_action_authorizer: Arc<dyn SensitiveActionAuthorizer>,
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_environment_reachability,
        get_reachability_choices,
        plan_environment_reachability,
        apply_environment_reachability,
        list_reachability_runs,
        get_reachability_run,
        resume_reachability_run,
        undo_reachability_run,
        decide_reachability_conflict,
        check_cloudflare_token,
    ),
    components(schemas(
        EnvironmentReachability,
        AddressReachability,
        AddressSource,
        Audience,
        ReachState,
        ReachAction,
        ActionKind,
        ReachFinding,
        PrivateDns,
        InternalReach,
        InternalState,
        temps_core::environment_address::ReachExtent,
        FindingKind,
        FindingLevel,
        EdgeRulePurpose,
        HttpPolicy,
        PlanRequest,
        ReachabilityPlan,
        ReachabilityChoices,
        AudienceChoice,
        WayInChoice,
        PlanOption,
        PlanOptionKind,
        PlanStep,
        StepKind,
        PlanBlocked,
        ApplyRequest,
        ResumeRequest,
        RunView,
        Intent,
        JournalEntry,
        JournalState,
        PreviousChoice,
        RunState,
        RunStep,
        RunStepStatus,
        RunResource,
        UndoResult,
        DecideRequest,
        Decision,
        DnsRecordState,
        PlannedRecord,
        AddressAudience,
        TokenCheckRequest,
        TokenCheckResult,
        PermissionCheck,
        PermissionState,
        TokenPermission,
        ZoneScope,
    )),
    tags((name = "Reachability", description = "Making a project reachable (ADR 064)"))
)]
pub struct ReachabilityApiDoc;

pub fn configure_routes() -> Router<Arc<ReachabilityAppState>> {
    let base = "/projects/{project_id}/environments/{environment_id}/reachability";
    Router::new()
        .route(base, get(get_environment_reachability))
        .route(&format!("{base}/choices"), get(get_reachability_choices))
        .route(&format!("{base}/plan"), post(plan_environment_reachability))
        .route(
            &format!("{base}/apply"),
            post(apply_environment_reachability),
        )
        .route(&format!("{base}/runs"), get(list_reachability_runs))
        .route(
            &format!("{base}/runs/{{run_id}}"),
            get(get_reachability_run),
        )
        .route(
            &format!("{base}/runs/{{run_id}}/resume"),
            post(resume_reachability_run),
        )
        .route(
            &format!("{base}/runs/{{run_id}}/undo"),
            post(undo_reachability_run),
        )
        .route(
            &format!("{base}/runs/{{run_id}}/decide"),
            post(decide_reachability_conflict),
        )
        .route(
            "/ingress/cloudflare/token-check",
            post(check_cloudflare_token),
        )
}

/// One audit record per run started or undone. Answers are never recorded:
/// one of them can be an API token.
#[derive(Debug, Serialize)]
struct ReachabilityAudit {
    #[serde(skip)]
    action: &'static str,
    context: AuditContext,
    project_id: i32,
    environment_id: i32,
    run_id: i32,
    option: String,
    address: Option<String>,
    details: serde_json::Value,
}

impl AuditOperation for ReachabilityAudit {
    fn operation_type(&self) -> String {
        self.action.to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

async fn audit(
    state: &ReachabilityAppState,
    action: &'static str,
    auth: &AuthContext,
    metadata: &RequestMetadata,
    run: &RunView,
    details: serde_json::Value,
) {
    let record = ReachabilityAudit {
        action,
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id: run.project_id.unwrap_or_default(),
        environment_id: run.environment_id.unwrap_or_default(),
        run_id: run.id,
        option: run.option.clone(),
        address: run.address.clone(),
        details,
    };
    if let Err(error) = state.audit_service.create_audit_log(&record).await {
        error!(%error, action, "reachability change made but audit record failed");
    }
}

/// Refuse unless `auth` holds every permission in `needed`.
fn require_all(auth: &AuthContext, needed: &[Permission], what: &str) -> Result<(), Problem> {
    let missing: Vec<String> = needed
        .iter()
        .filter(|p| !auth.has_permission(p))
        .map(|p| p.to_string())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(problemdetails::new(StatusCode::FORBIDDEN)
        .with_title("Insufficient Permissions")
        .with_detail(format!(
            "{what} needs the {} permission{}. Ask an administrator, or pick another way in.",
            missing.join(", "),
            if missing.len() == 1 { "" } else { "s" }
        )))
}

/// Whether visitors can reach each address of an environment.
///
/// Per address: who it is for, how traffic gets in, whether it works, why
/// not and what to do. Reachability is judged per address, not per node:
/// one ingress serves every app (ADR-020). When nothing is reachable the
/// response carries the plan *Make it reachable* would offer.
#[utoipa::path(
    tag = "Reachability",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/reachability",
    operation_id = "get_environment_reachability",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, body = EnvironmentReachability),
        (status = 404, description = "Project or environment not found")
    ),
    security(("bearer_auth" = []))
)]
async fn get_environment_reachability(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ReachabilityAppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    Ok(Json(
        state
            .service
            .environment(project_id, environment_id)
            .await?,
    ))
}

/// Which audiences, and which ways in, can work for an environment.
///
/// Per audience (and per gate for `signed_in`): whether any way in fits,
/// why not and what would fix it, the ways in a plan would offer with no
/// address asked for, and the address Temps would suggest (ADR 069 D3).
/// Runs the same planner as `…/reachability/plan` and stores nothing:
/// the answer is advisory, and `apply` still holds a run to the plan made
/// for the address the user chooses.
#[utoipa::path(
    tag = "Reachability",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/reachability/choices",
    operation_id = "get_reachability_choices",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, body = ReachabilityChoices),
        (status = 404, description = "Project or environment not found")
    ),
    security(("bearer_auth" = []))
)]
async fn get_reachability_choices(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ReachabilityAppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    Ok(Json(
        state.service.choices(project_id, environment_id).await?,
    ))
}

/// What *Make it reachable* would do for an address.
///
/// Returns the ways in that fit, in the order Temps prefers them, each with
/// its steps, the fields still to answer and, when an option changes
/// another choice, what to confirm. Changes nothing in the cluster; the plan
/// is kept for 15 minutes under `plan_id` with a fingerprint of what it
/// depends on, for `apply`.
#[utoipa::path(
    tag = "Reachability",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/reachability/plan",
    operation_id = "plan_environment_reachability",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    request_body = PlanRequest,
    responses(
        (status = 200, body = ReachabilityPlan),
        (status = 404, description = "Project or environment not found")
    ),
    security(("bearer_auth" = []))
)]
async fn plan_environment_reachability(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ReachabilityAppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Json(request): Json<PlanRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    Ok(Json(
        state
            .service
            .plan(project_id, environment_id, request, Some(auth.user_id()))
            .await?,
    ))
}

/// Carry out one option of a stored plan.
///
/// Recomputes the plan's fingerprint first: when anything it depends on
/// changed (or the plan expired or was used), nothing is created and the
/// 409 carries the new plan under `plan`. Otherwise starts a run and returns
/// it at once; poll `…/reachability/runs/{run_id}` for progress. Every
/// resource is journaled before it is created, and a failed step removes
/// what the run made again, newest first.
#[utoipa::path(
    tag = "Reachability",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/reachability/apply",
    operation_id = "apply_environment_reachability",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    request_body = ApplyRequest,
    responses(
        (status = 202, body = RunView),
        (status = 400, description = "An answer is missing or invalid"),
        (status = 403, description = "A permission the option needs is missing"),
        (status = 404, description = "Project or environment not found"),
        (status = 409, description = "The plan changed (the body's `plan` is the new one), or a run is in progress"),
        (status = 428, description = "Changing who an address is for, or publishing every environment under a tunnel, needs a recent MFA verification")
    ),
    security(("bearer_auth" = []))
)]
async fn apply_environment_reachability(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ReachabilityAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Json(request): Json<ApplyRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        ProjectsWrite,
        project_id,
        state.project_access_checker
    );
    require_all(&auth, &permissions_for(request.option), "This way in")?;
    // Changing who an existing address is for is a sensitive action, both
    // ways (ADR 064 Security), and so is its gate or sign-in list (ADR 065
    // D7).
    // Publishing every environment under a tunnel widens all of them to
    // public at once (ADR 068 D3).
    if request.option == PlanOptionKind::TunnelEnvironmentHosts {
        require_sensitive_action(
            state.sensitive_action_authorizer.as_ref(),
            &auth,
            SensitiveAction::PublishEnvironmentHosts { connector_id: None },
        )
        .await?;
    }
    let change = state
        .service
        .audience_change(
            project_id,
            environment_id,
            &request.plan_id,
            request.option,
            &request.answers,
        )
        .await?;
    // ADR 065 D9: a Cloudflare Access plan creates or uses an Access app
    // with a saved token.
    if change
        .as_ref()
        .is_some_and(|(_, _, after)| after.gate == Some(GateKind::CloudflareAccess))
    {
        require_all(
            &auth,
            &[Permission::DnsProvidersWrite],
            "Putting Cloudflare Access in front of it",
        )?;
    }
    if let Some(action) = audience_action(change.clone()) {
        require_sensitive_action(state.sensitive_action_authorizer.as_ref(), &auth, action).await?;
    }
    let option = request.option;
    let email = auth.user.as_ref().map(|u| u.email.clone());
    let run = state
        .service
        .apply(
            project_id,
            environment_id,
            request,
            change.as_ref(),
            Some(auth.user_id()),
            email,
        )
        .await?;
    audit(
        &state,
        "REACHABILITY_RUN_STARTED",
        &auth,
        &metadata,
        &run,
        serde_json::json!({ "option": option.as_str() }),
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(run)))
}

/// The newest runs of an environment.
#[utoipa::path(
    tag = "Reachability",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/reachability/runs",
    operation_id = "list_reachability_runs",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses((status = 200, body = Vec<RunView>)),
    security(("bearer_auth" = []))
)]
async fn list_reachability_runs(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ReachabilityAppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    Ok(Json(state.service.runs(project_id, environment_id).await?))
}

/// One run, with the progress of each step and what it created.
#[utoipa::path(
    tag = "Reachability",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/reachability/runs/{run_id}",
    operation_id = "get_reachability_run",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("run_id" = i32, Path, description = "Run ID")
    ),
    responses(
        (status = 200, body = RunView),
        (status = 404, description = "Run not found")
    ),
    security(("bearer_auth" = []))
)]
async fn get_reachability_run(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ReachabilityAppState>>,
    Path((project_id, environment_id, run_id)): Path<(i32, i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    Ok(Json(
        state
            .service
            .run(project_id, environment_id, run_id)
            .await?,
    ))
}

/// Carry on a waiting or interrupted run from its first step not done.
///
/// What earlier attempts made is looked up and reused, never made twice.
/// Answer `cloudflare_api_token` again when the run had not saved the
/// account yet: the token is never stored before that.
#[utoipa::path(
    tag = "Reachability",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/reachability/runs/{run_id}/resume",
    operation_id = "resume_reachability_run",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("run_id" = i32, Path, description = "Run ID")
    ),
    request_body = ResumeRequest,
    responses(
        (status = 202, body = RunView),
        (status = 400, description = "The token is needed again, or is not usable"),
        (status = 403, description = "A permission the run needs is missing"),
        (status = 404, description = "Run not found"),
        (status = 409, description = "The run is going, recovering, or finished")
    ),
    security(("bearer_auth" = []))
)]
async fn resume_reachability_run(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ReachabilityAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id, run_id)): Path<(i32, i32, i32)>,
    Json(request): Json<ResumeRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        ProjectsWrite,
        project_id,
        state.project_access_checker
    );
    let current = state
        .service
        .run(project_id, environment_id, run_id)
        .await?;
    if let Some(kind) = PlanOptionKind::parse(&current.option) {
        let needed = resume_permissions(kind, &current.steps);
        require_all(&auth, &needed, "Resuming this run")?;
    }
    let run = state
        .service
        .resume(project_id, environment_id, run_id, request)
        .await?;
    audit(
        &state,
        "REACHABILITY_RUN_RESUMED",
        &auth,
        &metadata,
        &run,
        serde_json::json!({ "option": run.option }),
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(run)))
}

/// What carrying a run of `kind` on needs, on top of `projects:write`: what
/// applying it did, `dns_providers:write` included when it puts an Access app
/// in front of the address (ADR 065 D9).
fn resume_permissions(kind: PlanOptionKind, steps: &[RunStep]) -> Vec<Permission> {
    let mut needed = permissions_for(kind);
    if steps.iter().any(|step| step.kind == StepKind::AccessApp)
        && !needed.contains(&Permission::DnsProvidersWrite)
    {
        needed.push(Permission::DnsProvidersWrite);
    }
    needed
}

/// Remove what a run created, newest first; its DNS account and zones stay.
///
/// What the run found already there stays, and a hostname choice it changed
/// is put back as it was. The DNS provider account and zones it added stay
/// too, for you to remove under DNS providers. Refused while Temps is still
/// recovering an interrupted run. Removing a certificate needs a recent
/// password or passkey confirmation.
#[utoipa::path(
    tag = "Reachability",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/reachability/runs/{run_id}/undo",
    operation_id = "undo_reachability_run",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("run_id" = i32, Path, description = "Run ID")
    ),
    responses(
        (status = 200, body = RunView),
        (status = 403, description = "A permission or step-up confirmation is missing"),
        (status = 404, description = "Run not found"),
        (status = 409, description = "The run is still going, or nothing is left to undo")
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn undo_reachability_run(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ReachabilityAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id, run_id)): Path<(i32, i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        ProjectsWrite,
        project_id,
        state.project_access_checker
    );
    // Authorized and undone on one read: a run changed in between is refused.
    let row = state
        .service
        .find_run(project_id, environment_id, run_id)
        .await?;
    let pending = ReachabilityService::undo_pending(&row);
    require_undo_access(state.sensitive_action_authorizer.as_ref(), &auth, &pending).await?;
    let attempt = state.service.undo_from(environment_id, row).await?;
    audit(
        &state,
        "REACHABILITY_RUN_UNDONE",
        &auth,
        &metadata,
        &attempt.run,
        undo_audit_details(&attempt.results, &attempt.run),
    )
    .await;
    Ok(Json(attempt.run))
}

/// What undoing `pending` needs: the permissions its removals need, a
/// recent confirmation to delete a certificate record, and one to put an
/// address back to another audience.
async fn require_undo_access(
    authorizer: &dyn SensitiveActionAuthorizer,
    auth: &AuthContext,
    pending: &[RunResource],
) -> Result<(), Problem> {
    require_all(auth, &undo_permissions(pending), "Undoing this run")?;
    if let Some(domain) = pending.iter().find_map(|r| match r {
        RunResource::Certificate { domain, .. } => Some(domain.clone()),
        _ => None,
    }) {
        require_sensitive_action(authorizer, auth, SensitiveAction::DeleteDomain { domain })
            .await?;
    }
    if let Some(action) = undo_audience_action(pending) {
        require_sensitive_action(authorizer, auth, action).await?;
    }
    Ok(())
}

/// What an undo attempt did, for its audit record: from this attempt's own
/// per-resource results, never from what was left to undo before it, so a
/// resource kept on purpose or one whose removal failed is never logged as
/// removed.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct UndoAuditDetails {
    /// Removed, or put back as it was.
    removed: Vec<String>,
    /// Left in place on purpose.
    kept: Vec<UndoAuditNote>,
    /// Not removed: undo again to retry.
    failed: Vec<UndoAuditNote>,
    state: &'static str,
    /// Why undo stopped or what it could not finish, as the run shows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct UndoAuditNote {
    resource: String,
    reason: String,
}

fn undo_audit_details(results: &[UndoResult], run: &RunView) -> serde_json::Value {
    let mut details = UndoAuditDetails {
        removed: Vec::new(),
        kept: Vec::new(),
        failed: Vec::new(),
        state: run.state.as_str(),
        error: run.error.clone(),
    };
    for result in results {
        let resource = result.resource.describe();
        match (&result.kept, result.ok) {
            (Some(reason), _) => details.kept.push(UndoAuditNote {
                resource,
                reason: reason.clone(),
            }),
            (None, true) => details.removed.push(resource),
            (None, false) => details.failed.push(UndoAuditNote {
                resource,
                reason: result.error.clone().unwrap_or_default(),
            }),
        }
    }
    serde_json::to_value(&details).unwrap_or_default()
}

/// Answer a conflict: a DNS record someone else changed while the run was
/// setting it, or after it did (ADR 064 D4).
///
/// Going forward, `keep` leaves their value and skips the step, and
/// `overwrite` lets Temps set it; the run is then `interrupted`, to resume.
/// While undoing, `keep` leaves their value and `overwrite` restores what
/// was there before the run; undo then carries on, with undo's checks.
#[utoipa::path(
    tag = "Reachability",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/reachability/runs/{run_id}/decide",
    operation_id = "decide_reachability_conflict",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("run_id" = i32, Path, description = "Run ID")
    ),
    request_body = DecideRequest,
    responses(
        (status = 200, body = RunView),
        (status = 400, description = "That entry is not waiting for a decision"),
        (status = 403, description = "A permission or step-up confirmation is missing"),
        (status = 404, description = "Run not found"),
        (status = 409, description = "The run is not waiting for a decision")
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn decide_reachability_conflict(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ReachabilityAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id, run_id)): Path<(i32, i32, i32)>,
    Json(request): Json<DecideRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        ProjectsWrite,
        project_id,
        state.project_access_checker
    );
    // Authorized and decided on one read, as an undo is.
    let row = state
        .service
        .find_run(project_id, environment_id, run_id)
        .await?;
    // Writing the record either way needs what the run's DNS step needed;
    // carrying on with undo needs what undo needs.
    require_all(
        &auth,
        &[Permission::DnsProvidersWrite],
        "Deciding this conflict",
    )?;
    if RunState::parse(&row.state) == RunState::UndoPaused {
        // What undo carries on with once this is decided: a restore turns
        // the entry back into something to undo, and is authorized as such.
        let pending = state.service.undo_pending_after(&row, &request)?;
        require_undo_access(state.sensitive_action_authorizer.as_ref(), &auth, &pending).await?;
    }
    // ADR 065 D4: deleting a Tailscale Service is confirmed with step-up,
    // and journaled with the definition the user was shown.
    let shown = ReachabilityService::service_to_delete(&row, &request);
    if let Some((tailnet, name, _)) = &shown {
        require_sensitive_action(
            state.sensitive_action_authorizer.as_ref(),
            &auth,
            SensitiveAction::DeleteTailscaleService {
                tailnet: tailnet.clone(),
                name: name.clone(),
            },
        )
        .await?;
    }
    let key = request.key.clone();
    let decision = request.decision;
    let decided = state
        .service
        .decide_from(project_id, environment_id, row, request)
        .await?;
    for (action, details) in decide_audit_records(&decided, &key, decision, shown) {
        audit(&state, action, &auth, &metadata, &decided.run, details).await;
    }
    Ok(Json(decided.run))
}

/// The audit records of a decision, in order: the confirmed Tailscale
/// Service delete, the decision, and, when it carried undo on, what that
/// undo removed, kept and could not remove, as an undo request logs it.
fn decide_audit_records(
    decided: &Decided,
    key: &str,
    decision: Decision,
    shown: Option<(String, String, ServiceDefinition)>,
) -> Vec<(&'static str, serde_json::Value)> {
    let run = &decided.run;
    let mut records = Vec::new();
    if let Some((tailnet, name, definition)) = shown {
        records.push((
            "TAILSCALE_SERVICE_DELETE_CONFIRMED",
            serde_json::json!({ "tailnet": tailnet, "service": name, "shown": definition }),
        ));
    }
    records.push((
        "REACHABILITY_CONFLICT_DECIDED",
        serde_json::json!({ "key": key, "decision": decision, "state": run.state.as_str() }),
    ));
    if let Some(results) = &decided.undo {
        records.push(("REACHABILITY_RUN_UNDONE", undo_audit_details(results, run)));
    }
    records
}

/// The step-up an apply needs when its option changes an existing
/// address's audience.
fn audience_action(
    change: Option<(String, AddressAudience, AddressAudience)>,
) -> Option<SensitiveAction> {
    let (hostname, before, after) = change?;
    if before.who() == after.who() {
        return None;
    }
    // ADR 065 D6: editing who a `tailnet_users` address admits.
    if before.audience == Audience::TailnetUsers && after.audience == Audience::TailnetUsers {
        return Some(SensitiveAction::ChangeTailnetPrincipals { hostname });
    }
    Some(SensitiveAction::ChangeAddressAudience {
        hostname,
        from: before.who_label(),
        to: after.who_label(),
    })
}

/// The step-up an undo needs when it puts an address back to another
/// audience. An address the run attached itself is removed instead, and
/// stays private until then, so that needs none.
fn undo_audience_action(pending: &[RunResource]) -> Option<SensitiveAction> {
    pending.iter().find_map(|resource| match resource {
        RunResource::AddressAudience {
            hostname,
            before,
            after,
        } if before.who() != after.who()
            && !(before.audience == Audience::TailnetUsers
                && after.audience == Audience::TailnetUsers)
            && !pending.iter().any(
                |r| matches!(r, RunResource::CustomDomain { domain, .. } if domain == hostname),
            ) =>
        {
            Some(SensitiveAction::ChangeAddressAudience {
                hostname: hostname.clone(),
                from: after.who_label(),
                to: before.who_label(),
            })
        }
        // ADR 065 D6: undo puts an earlier list back.
        RunResource::AddressAudience {
            hostname,
            before,
            after,
        } if before.audience == Audience::TailnetUsers
            && after.audience == Audience::TailnetUsers
            && before.who() != after.who() =>
        {
            Some(SensitiveAction::ChangeTailnetPrincipals {
                hostname: hostname.clone(),
            })
        }
        _ => None,
    })
}

/// What removing `pending` needs, on top of `projects:write`.
fn undo_permissions(pending: &[RunResource]) -> Vec<Permission> {
    let mut needed = Vec::new();
    for resource in pending {
        let permission = match resource {
            RunResource::DnsProvider { .. }
            | RunResource::ManagedDomain { .. }
            | RunResource::AutoManageEnabled { .. }
            | RunResource::DnsRecord { .. }
            | RunResource::DnsChange { .. } => Permission::DnsProvidersWrite,
            RunResource::Connector { .. }
            | RunResource::HostnameChoice { .. }
            | RunResource::EnvironmentHosts { .. } => Permission::SettingsWrite,
            // Part of publishing through a tunnel (ADR 070), which applying
            // `existing_tunnel` needs settings:write for; undo needs the same.
            RunResource::EdgeRule { .. } => Permission::SettingsWrite,
            // Putting the address back behind an Access app uses that app and
            // the saved token, which applying needs dns_providers:write for
            // (ADR 065 D9).
            RunResource::AddressAudience { before, .. } if before.gate_access.is_some() => {
                Permission::DnsProvidersWrite
            }
            RunResource::CustomDomain { .. }
            | RunResource::AddressAudience { .. }
            | RunResource::HttpPolicy { .. }
            | RunResource::TailscaleServe { .. }
            | RunResource::TailscaleService { .. } => Permission::ProjectsWrite,
            RunResource::TailscaleCredential { .. } => Permission::SettingsWrite,
            RunResource::Certificate { .. } => Permission::DomainsDelete,
            RunResource::AccessApp { .. } => Permission::DnsProvidersWrite,
        };
        if !needed.contains(&permission) {
            needed.push(permission);
        }
    }
    needed
}

/// Check which permissions a pasted Cloudflare API token has.
///
/// Read-only calls, plus two writes whose bodies Cloudflare is certain to
/// reject (an A record with an invalid address, a tunnel with no name):
/// "not authorized" means the permission is missing, a validation error
/// that it is there, and nothing is created either way. Any other answer is
/// `unverified`, and a run refuses the token. A token that reaches zones
/// besides the one asked about is refused too, naming them. The token is
/// used for this check only and is not stored.
#[utoipa::path(
    tag = "Reachability",
    post,
    path = "/ingress/cloudflare/token-check",
    operation_id = "check_cloudflare_token",
    request_body = TokenCheckRequest,
    responses((status = 200, body = TokenCheckResult)),
    security(("bearer_auth" = []))
)]
async fn check_cloudflare_token(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ReachabilityAppState>>,
    Json(request): Json<TokenCheckRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DnsProvidersWrite);
    Ok(Json(state.service.token_check(request).await))
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_core::gate::{GateAllowList, GateKind};

    fn change(
        before: AddressAudience,
        after: AddressAudience,
    ) -> Option<(String, AddressAudience, AddressAudience)> {
        Some(("app.example.com".into(), before, after))
    }

    fn list(teams: Vec<i32>, users: Vec<i32>) -> Option<GateAllowList> {
        Some(GateAllowList { teams, users })
    }

    /// ADR 065 D7: changing the audience, the gate or the list of who may
    /// sign in is a sensitive action; keeping all three the same is not.
    #[test]
    fn changing_who_can_open_an_address_needs_a_step_up() {
        let signed_in = AddressAudience::signed_in(GateKind::Temps, None);
        let listed = AddressAudience::signed_in(GateKind::Temps, list(vec![2], vec![]));
        for (before, after) in [
            (AddressAudience::public(), signed_in.clone()),
            (signed_in.clone(), AddressAudience::public()),
            (signed_in.clone(), listed.clone()),
            (listed.clone(), signed_in.clone()),
            (
                listed.clone(),
                AddressAudience::signed_in(GateKind::Temps, list(vec![2], vec![9])),
            ),
            (
                signed_in.clone(),
                AddressAudience::signed_in(GateKind::CloudflareAccess, None),
            ),
        ] {
            let label = format!("{} -> {}", before.who_label(), after.who_label());
            assert!(
                matches!(
                    audience_action(change(before, after)),
                    Some(SensitiveAction::ChangeAddressAudience { .. })
                ),
                "no step-up for {label}"
            );
        }
    }

    #[test]
    fn the_same_people_in_another_order_is_not_a_change() {
        let before = AddressAudience::signed_in(GateKind::Temps, list(vec![3, 1], vec![7]));
        let after = AddressAudience::signed_in(GateKind::Temps, list(vec![1, 3, 3], vec![7]));
        assert!(audience_action(change(before, after)).is_none());
        assert!(
            audience_action(change(AddressAudience::public(), AddressAudience::public())).is_none()
        );
        assert!(audience_action(None).is_none());
    }

    #[test]
    fn undoing_a_gate_change_needs_a_step_up_unless_the_run_attached_the_address() {
        let gate = RunResource::AddressAudience {
            hostname: "app.example.com".into(),
            before: AddressAudience::public(),
            after: AddressAudience::signed_in(GateKind::Temps, list(vec![1], vec![])),
        };
        assert!(undo_audience_action(std::slice::from_ref(&gate)).is_some());
        let attached = RunResource::CustomDomain {
            id: 4,
            domain: "app.example.com".into(),
        };
        assert!(undo_audience_action(&[attached, gate]).is_none());
    }

    /// The undo audit lists what this attempt actually removed: a record
    /// kept on purpose is listed as kept with its reason, a failed removal
    /// as failed, and neither as removed.
    #[test]
    fn the_undo_audit_lists_only_what_was_removed() {
        let attached = RunResource::CustomDomain {
            id: 50,
            domain: "myapp.example.com".into(),
        };
        let certificate = RunResource::Certificate {
            domain: "myapp.example.com".into(),
            domain_id: None,
        };
        let record = RunResource::DnsRecord {
            hostname: "myapp.example.com".into(),
            label: "myapp".into(),
            record_type: "A".into(),
            content: Some("203.0.113.5".into()),
        };
        let results = vec![
            UndoResult::kept(
                certificate.clone(),
                "Kept the certificate record for myapp.example.com",
                "recorded before ids were kept",
            ),
            UndoResult::failed(record.clone(), "Removed the record", "the provider is down"),
            UndoResult::done(attached.clone(), "Detached myapp.example.com"),
        ];
        assert_eq!(
            undo_audit_details(&results, &run_in(RunState::Failed, None)),
            serde_json::json!({
                "removed": [attached.describe()],
                "kept": [{
                    "resource": certificate.describe(),
                    "reason": "recorded before ids were kept",
                }],
                "failed": [{
                    "resource": record.describe(),
                    "reason": "the provider is down",
                }],
                "state": "failed",
            })
        );
    }

    /// A run in `state`, showing `error`.
    fn run_in(state: RunState, error: Option<&str>) -> RunView {
        let now = chrono::Utc::now();
        super::super::service::run_view(&temps_entities::reachability_runs::Model {
            id: 7,
            project_id: Some(1),
            environment_id: Some(2),
            kind: "apply".into(),
            audience: "public".into(),
            address: Some("myapp.example.com".into()),
            option: "direct".into(),
            plan_id: None,
            state: state.as_str().to_string(),
            steps: serde_json::json!([]),
            journal: serde_json::json!([]),
            context: serde_json::json!({}),
            undo: None,
            error: error.map(str::to_string),
            live_url: None,
            created_by: None,
            created_at: now,
            updated_at: now,
            finished_at: Some(now),
        })
    }

    /// An undo that stopped is audited with why, and with the resource it
    /// stopped at among what it could not remove.
    #[test]
    fn the_undo_audit_says_why_undo_stopped() {
        let record = RunResource::DnsRecord {
            hostname: "myapp.example.com".into(),
            label: "myapp".into(),
            record_type: "A".into(),
            content: Some("203.0.113.5".into()),
        };
        let why = "Temps could not read the A record for myapp.example.com.";
        let results = vec![UndoResult::failed(
            record.clone(),
            "Could not undo the record",
            why,
        )];
        let error = format!("Undo stopped: {why}");
        assert_eq!(
            undo_audit_details(&results, &run_in(RunState::Succeeded, Some(&error))),
            serde_json::json!({
                "removed": [],
                "kept": [],
                "failed": [{ "resource": record.describe(), "reason": why }],
                "state": "succeeded",
                "error": error,
            })
        );
    }

    /// A decision that carries undo on is audited as the decision and as
    /// the undo it carried on, with what that removed, kept and could not
    /// remove; one that only answers the conflict is audited as a decision.
    #[test]
    fn a_decision_that_carries_undo_on_is_audited_as_an_undo() {
        let attached = RunResource::CustomDomain {
            id: 50,
            domain: "myapp.example.com".into(),
        };
        let decided = Decided {
            run: run_in(RunState::Undone, None),
            undo: Some(vec![UndoResult::done(
                attached.clone(),
                "Removed custom domain myapp.example.com",
            )]),
        };
        let records = decide_audit_records(&decided, "run7/dns/myapp", Decision::Keep, None);
        let actions: Vec<&str> = records.iter().map(|(action, _)| *action).collect();
        assert_eq!(
            actions,
            vec!["REACHABILITY_CONFLICT_DECIDED", "REACHABILITY_RUN_UNDONE"]
        );
        assert_eq!(
            records[1].1,
            serde_json::json!({
                "removed": [attached.describe()],
                "kept": [],
                "failed": [],
                "state": "undone",
            })
        );

        let answered = Decided {
            run: run_in(RunState::Interrupted, None),
            undo: None,
        };
        let records = decide_audit_records(&answered, "run7/dns/myapp", Decision::Keep, None);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, "REACHABILITY_CONFLICT_DECIDED");
    }

    fn operator() -> temps_entities::users::Model {
        let now = chrono::Utc::now();
        temps_entities::users::Model {
            id: 1,
            name: "Operator".to_string(),
            email: "operator@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: true,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Answers every request with one decision.
    struct Fixed(temps_core::SensitiveActionDecision);

    #[async_trait::async_trait]
    impl SensitiveActionAuthorizer for Fixed {
        async fn authorize(
            &self,
            _action: &SensitiveAction,
            _principal: &temps_core::SensitiveActionPrincipal,
        ) -> Result<
            temps_core::SensitiveActionDecision,
            temps_core::SensitiveActionAuthorizationError,
        > {
            Ok(self.0.clone())
        }
    }

    /// Restoring a private address to public while undoing (a decision that
    /// puts it back) needs the same step-up undoing it does: refused without
    /// a recent confirmation, allowed with one.
    #[tokio::test]
    async fn restoring_an_audience_while_undoing_needs_a_step_up() {
        let restore = vec![RunResource::AddressAudience {
            hostname: "myapp.example.com".into(),
            before: AddressAudience::public(),
            after: AddressAudience::signed_in(GateKind::Temps, None),
        }];
        let auth =
            AuthContext::new_persisted_session(operator(), temps_auth::permissions::Role::Admin, 9);
        let refused = require_undo_access(
            &Fixed(temps_core::SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false,
            }),
            &auth,
            &restore,
        )
        .await
        .expect_err("no recent confirmation");
        assert_eq!(refused.status_code, StatusCode::PRECONDITION_REQUIRED);
        require_undo_access(
            &Fixed(temps_core::SensitiveActionDecision::Allow),
            &auth,
            &restore,
        )
        .await
        .expect("confirmed");
    }

    fn behind_an_access_app() -> AddressAudience {
        AddressAudience {
            gate_access: Some(super::super::model::AccessBinding {
                provider_id: 7,
                app_id: "app-1".into(),
                aud: "aud-1".into(),
            }),
            ..AddressAudience::signed_in(GateKind::CloudflareAccess, None)
        }
    }

    /// Undoing a change that took an address out from behind an Access app
    /// uses that app again: refused, whoever confirmed, without the
    /// permission applying it needs. A Temps sign-in needs none of it.
    #[tokio::test]
    async fn restoring_an_access_sign_in_needs_the_permission_to_use_the_app() {
        let restore = |before: AddressAudience| {
            vec![
                RunResource::AddressAudience {
                    hostname: "myapp.example.com".into(),
                    before,
                    after: AddressAudience::public(),
                },
                http_policy(),
            ]
        };
        let allowed = Fixed(temps_core::SensitiveActionDecision::Allow);
        let as_role = |role| AuthContext::new_persisted_session(operator(), role, 9);
        let member = as_role(temps_auth::permissions::Role::User);
        let refused = require_undo_access(&allowed, &member, &restore(behind_an_access_app()))
            .await
            .expect_err("a project writer may not use the Access app");
        assert_eq!(refused.status_code, StatusCode::FORBIDDEN);
        require_undo_access(
            &allowed,
            &member,
            &restore(AddressAudience::signed_in(GateKind::Temps, None)),
        )
        .await
        .expect("a Temps sign-in");
        require_undo_access(
            &allowed,
            &as_role(temps_auth::permissions::Role::Admin),
            &restore(behind_an_access_app()),
        )
        .await
        .expect("an admin");
    }

    /// Resuming a run that puts an Access app in front of an address creates
    /// or uses the app, so it needs what applying it did.
    #[test]
    fn resuming_an_access_run_needs_the_permission_to_use_the_app() {
        let steps = |kinds: &[StepKind]| -> Vec<RunStep> {
            kinds
                .iter()
                .map(|kind| RunStep {
                    kind: *kind,
                    label: String::new(),
                    status: RunStepStatus::Pending,
                    detail: None,
                })
                .collect()
        };
        let kind = PlanOptionKind::ExistingTunnel;
        assert_eq!(
            resume_permissions(kind, &steps(&[StepKind::SetAudience])),
            [Permission::SettingsWrite]
        );
        assert_eq!(
            resume_permissions(kind, &steps(&[StepKind::AccessApp, StepKind::SetAudience])),
            [Permission::SettingsWrite, Permission::DnsProvidersWrite]
        );
    }

    fn edge_rule(purpose: EdgeRulePurpose) -> RunResource {
        RunResource::EdgeRule {
            hostname: "app.example.com".into(),
            purpose,
            provider_id: 3,
            zone: "example.com".into(),
            zone_id: "z1".into(),
            ruleset_id: "rs1".into(),
            rule_id: "r1".into(),
            expression: "(http.host eq \"app.example.com\")".into(),
        }
    }

    fn http_policy() -> RunResource {
        RunResource::HttpPolicy {
            hostname: "app.example.com".into(),
            before: None,
            after: HttpPolicy::HttpsOnly,
        }
    }

    /// ADR 070: removing an edge rule needs what adding it through the
    /// tunnel did, settings:write; putting the address's choice back is a
    /// project change, like its audience.
    #[test]
    fn undoing_edge_rules_and_the_http_choice_needs_what_applying_them_did() {
        for purpose in [
            EdgeRulePurpose::HttpsRedirect,
            EdgeRulePurpose::StandardPorts,
        ] {
            assert_eq!(
                undo_permissions(&[edge_rule(purpose)]),
                vec![Permission::SettingsWrite]
            );
        }
        assert_eq!(
            undo_permissions(&[http_policy()]),
            vec![Permission::ProjectsWrite]
        );
        // A mixed run asks for each permission once, in the order met.
        let record = RunResource::DnsRecord {
            hostname: "app.example.com".into(),
            label: "app".into(),
            record_type: "A".into(),
            content: None,
        };
        assert_eq!(
            undo_permissions(&[
                edge_rule(EdgeRulePurpose::HttpsRedirect),
                http_policy(),
                edge_rule(EdgeRulePurpose::StandardPorts),
                record,
                http_policy(),
            ]),
            vec![
                Permission::SettingsWrite,
                Permission::ProjectsWrite,
                Permission::DnsProvidersWrite,
            ]
        );
    }
    use temps_core::tailnet::TailnetPrincipal;

    fn users(values: &[&str]) -> AddressAudience {
        AddressAudience {
            audience: Audience::TailnetUsers,
            private_via: Some("tailscale_serve".into()),
            principals: values
                .iter()
                .map(|v| TailnetPrincipal::parse(v).unwrap())
                .collect(),
            ..AddressAudience::default()
        }
    }

    #[test]
    fn editing_who_a_tailnet_users_address_admits_needs_step_up() {
        let host = "homelab.example.ts.net".to_string();
        let before = users(&["alice@example.com"]);
        let wider = users(&["alice@example.com", "bob@example.com"]);
        assert_eq!(
            audience_action(Some((host.clone(), before.clone(), wider.clone()))),
            Some(SensitiveAction::ChangeTailnetPrincipals {
                hostname: host.clone()
            })
        );
        // The same list again changes nothing.
        assert_eq!(
            audience_action(Some((host.clone(), before.clone(), before.clone()))),
            None
        );
        // The same people in another order is no change either.
        assert_eq!(
            audience_action(Some((
                host.clone(),
                users(&["bob@example.com", "alice@example.com"]),
                wider.clone()
            ))),
            None
        );
        // Another audience is the audience change it always was.
        assert!(matches!(
            audience_action(Some((
                host,
                before,
                AddressAudience {
                    audience: Audience::Private,
                    ..AddressAudience::default()
                }
            ))),
            Some(SensitiveAction::ChangeAddressAudience { ref from, ref to, .. })
                if from == "tailnet_users" && to == "private"
        ));
    }

    #[test]
    fn undo_putting_an_earlier_list_back_needs_step_up() {
        let pending = vec![RunResource::AddressAudience {
            hostname: "homelab.example.ts.net".into(),
            before: users(&["alice@example.com", "bob@example.com"]),
            after: users(&["alice@example.com"]),
        }];
        assert_eq!(
            undo_audience_action(&pending),
            Some(SensitiveAction::ChangeTailnetPrincipals {
                hostname: "homelab.example.ts.net".into()
            })
        );
        let unchanged = vec![RunResource::AddressAudience {
            hostname: "homelab.example.ts.net".into(),
            before: users(&["alice@example.com"]),
            after: users(&["alice@example.com"]),
        }];
        assert_eq!(undo_audience_action(&unchanged), None);
    }
}
