// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP surface for the console's Shield tab (ADR 066, D11 and I10).
//!
//! Per environment, under `/projects/{project_id}/environments/{environment_id}/shield/`:
//! the summary, recent events, an address lookup and bypass tokens. Per
//! project, `/projects/{project_id}/shield/entries`, and for the platform,
//! `/settings/shield` and `/settings/shield/entries`. Handlers authorise,
//! call the service and audit; validation lives in the service.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::IntoResponse,
    Extension, Json,
};
use serde::Serialize;
use temps_authz::{permission_guard, project_permission_guard, project_scope_guard, RequireAuth};
use temps_config::{
    ConfigServiceError, ShieldAutoBanSettings, ShieldSettings, UpdateShieldAutoBanRequest,
    UpdateShieldSettingsRequest,
};
use temps_core::problemdetails::{self, Problem, ProblemDetails};
use temps_core::{AuditLogger, AuditOperation, RequestMetadata};
use tracing::{error, warn};

use crate::service::shield_console_service::{
    CreateShieldEntryRequest, CreateShieldTokenRequest, CreatedShieldTokenResponse, EntryOwner,
    ShieldChallengeCounts, ShieldConsoleError, ShieldConsoleService, ShieldEntryResponse,
    ShieldEntryScope, ShieldEntryVerdict, ShieldEventResponse, ShieldEventsQuery,
    ShieldEventsResponse, ShieldLookupQuery, ShieldLookupResponse, ShieldModeSource,
    ShieldSolveTimes, ShieldSourceCount, ShieldSummaryQuery, ShieldSummaryResponse,
    ShieldTokenResponse, ShieldTokenScope, ShieldVerdictCounts, ShieldWindow, ShieldWouldHave,
    UpdateShieldEntryRequest,
};
use crate::service::shield_proposals::{
    AllowShieldProposalResponse, DecideShieldProposalsRequest, DecideShieldProposalsResponse,
    ShieldAutoBanPreview, ShieldAutoBanPreviewQuery, ShieldProposalBan, ShieldProposalDecision,
    ShieldProposalKind, ShieldProposalPage, ShieldProposalResponse, ShieldProposalState,
    ShieldProposalStatus, ShieldProposalsQuery,
};

pub struct ShieldConsoleState {
    pub service: Arc<ShieldConsoleService>,
    pub config_service: Arc<temps_config::ConfigService>,
    pub audit_service: Arc<dyn AuditLogger>,
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

impl From<ShieldConsoleError> for Problem {
    fn from(error: ShieldConsoleError) -> Self {
        match error {
            ShieldConsoleError::ProjectNotFound { .. } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("Project Not Found")
                    .with_detail(error.to_string())
            }
            ShieldConsoleError::EnvironmentNotFound { .. } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("Environment Not Found")
                    .with_detail(error.to_string())
            }
            ShieldConsoleError::TokenNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Bypass Token Not Found")
                .with_detail(error.to_string()),
            ShieldConsoleError::EntryNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Shield Entry Not Found")
                .with_detail(error.to_string()),
            ShieldConsoleError::ProposalNotFound { .. } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("Shield Proposal Not Found")
                    .with_detail(error.to_string())
            }
            ShieldConsoleError::Validation { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Shield Request")
                .with_detail(error.to_string()),
            ShieldConsoleError::LimitReached { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Shield Limit Reached")
                .with_detail(error.to_string()),
            ShieldConsoleError::Snapshot { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Shield Snapshot Unreadable")
                    .with_detail(error.to_string())
            }
            ShieldConsoleError::Preview { .. } => {
                problemdetails::new(StatusCode::SERVICE_UNAVAILABLE)
                    .with_title("Preview Unavailable")
                    .with_detail(error.to_string())
            }
            ShieldConsoleError::Database(_) | ShieldConsoleError::Stats(_) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail(error.to_string())
            }
        }
    }
}

fn settings_problem(operation: &str, error: temps_config::ConfigServiceError) -> Problem {
    if let Some(refused) = error.refusal_problem() {
        return refused;
    }
    if let ConfigServiceError::InvalidConfiguration { details } = &error {
        return problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Shield Settings")
            .with_detail(details.clone());
    }
    error!("Failed to {operation} the Shield settings: {error}");
    problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
        .with_title("Settings Error")
        .with_detail(format!(
            "Failed to {operation} the Shield settings: {error}"
        ))
}

// ---- audit -------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct ShieldAuditContext {
    user_id: Option<i32>,
    ip_address: Option<String>,
    user_agent: String,
}

#[derive(Debug, Clone, Serialize)]
struct ShieldTokenAudit {
    context: ShieldAuditContext,
    project_id: i32,
    environment_id: i32,
    token_id: i64,
    name: String,
    scope: ShieldTokenScope,
}

#[derive(Debug, Clone, Serialize)]
struct ShieldEntryAudit {
    context: ShieldAuditContext,
    entry: ShieldEntryResponse,
}

#[derive(Debug, Clone, Serialize)]
struct ShieldProposalAudit {
    context: ShieldAuditContext,
    proposal: ShieldProposalResponse,
}

#[derive(Debug, Clone, Serialize)]
struct ShieldProposalsAudit {
    context: ShieldAuditContext,
    proposals: Vec<ShieldProposalResponse>,
}

#[derive(Debug, Clone, Serialize)]
struct ShieldProposalAllowedAudit {
    context: ShieldAuditContext,
    proposal: ShieldProposalResponse,
    entry: ShieldEntryResponse,
}

#[derive(Debug, Clone, Serialize)]
struct ShieldSettingsAudit {
    context: ShieldAuditContext,
    previous: Option<ShieldSettings>,
    settings: ShieldSettings,
}

/// One audit operation type per struct and name.
struct Named<T> {
    name: &'static str,
    body: T,
    context: ShieldAuditContext,
}

impl<T: Serialize + Send + Sync> AuditOperation for Named<T> {
    fn operation_type(&self) -> String {
        self.name.to_string()
    }

    fn user_id(&self) -> Option<i32> {
        self.context.user_id
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        serde_json::to_string(&self.body)
            .map_err(|source| temps_core::AuditError::serialize(self.name, source))
    }
}

fn audit_context(user_id: Option<i32>, metadata: &RequestMetadata) -> ShieldAuditContext {
    ShieldAuditContext {
        user_id,
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

async fn write_audit<T: Serialize + Send + Sync>(
    state: &ShieldConsoleState,
    name: &'static str,
    context: ShieldAuditContext,
    body: T,
) {
    let operation = Named {
        name,
        body,
        context,
    };
    // The write already succeeded; a failed audit entry is reported, not fatal.
    if let Err(e) = state.audit_service.create_audit_log(&operation).await {
        error!("Failed to create audit log for {}: {}", name, e);
    }
}

/// Runs a write and the audit entry that follows it on a task of its own,
/// and waits for it. Axum drops a handler's future when the client
/// disconnects; once the write is committed that must not cost its audit
/// entry. A client that stays gets the result, one that leaves cuts nothing
/// short.
async fn run_to_completion<T: Send + 'static>(
    operation: &'static str,
    work: impl std::future::Future<Output = Result<T, Problem>> + Send + 'static,
) -> Result<T, Problem> {
    let work = temps_core::saves::note_for_caller(work);
    // Logged inside the task: once the client is gone, nobody else sees why
    // it failed.
    let task = tokio::spawn(async move {
        let result = work.await;
        if let Err(problem) = &result {
            let detail = problem
                .body
                .get("detail")
                .and_then(|detail| detail.as_str())
                .unwrap_or_default();
            warn!(
                operation,
                status = problem.status_code.as_u16(),
                detail,
                "Shield operation failed"
            );
        }
        result
    });
    match task.await {
        Ok(result) => result,
        Err(join_error) => {
            error!(operation, %join_error, "Shield operation did not complete");
            Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Operation Did Not Complete")
                .with_detail(format!(
                    "Could not {operation}: {join_error}. Read it again before retrying."
                )))
        }
    }
}

// ---- environment -------------------------------------------------------

/// Shield summary for an environment
///
/// The mode the environment runs in and where it is set, requests by verdict
/// and by source, what `selective` would have blocked or challenged, and
/// challenge solve times, over the last hour, day or week.
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/shield/summary",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ShieldSummaryQuery
    ),
    responses(
        (status = 200, description = "Shield summary", body = ShieldSummaryResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Project or environment not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_shield_summary(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Query(query): Query<ShieldSummaryQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    project_scope_guard!(auth, project_id);
    Ok(Json(
        state
            .service
            .summary(project_id, environment_id, query.window.unwrap_or_default())
            .await?,
    ))
}

/// Recent Shield events for an environment
///
/// Newest first. Pass `next_before` back as `before` for older ones.
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/shield/events",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ShieldEventsQuery
    ),
    responses(
        (status = 200, description = "Recent events", body = ShieldEventsResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Project or environment not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_shield_events(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Query(query): Query<ShieldEventsQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    project_scope_guard!(auth, project_id);
    Ok(Json(
        state
            .service
            .events(project_id, environment_id, query)
            .await?,
    ))
}

/// Look up what Shield says about a client
///
/// Evaluates an address, a JA4 fingerprint or both against the newest stored
/// snapshot for this project, and says why ("spamhaus_drop (185.93.89.0/24)").
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/shield/lookup",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ShieldLookupQuery
    ),
    responses(
        (status = 200, description = "Verdict and reasons", body = ShieldLookupResponse),
        (status = 400, description = "Invalid address or fingerprint", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Project or environment not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn lookup_shield_client(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Query(query): Query<ShieldLookupQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    project_scope_guard!(auth, project_id);
    Ok(Json(
        state
            .service
            .lookup(project_id, environment_id, query)
            .await?,
    ))
}

/// List bypass tokens for an environment
///
/// The active tokens valid here: the environment's own and the project-wide
/// ones. Secrets are never returned. Not paginated: bounded by design, a
/// project holds at most 100 active tokens (minting more answers 409).
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/shield/tokens",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, description = "Every active bypass token valid here (at most 100, newest first)", body = Vec<ShieldTokenResponse>),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Project or environment not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_shield_tokens(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    project_scope_guard!(auth, project_id);
    Ok(Json(
        state
            .service
            .list_tokens(project_id, environment_id)
            .await?,
    ))
}

/// Create a bypass token
///
/// Monitors, CI and API clients that send it in `X-Temps-Shield-Token` are
/// never challenged or blocked. The token is returned this once; only its
/// hash is stored.
#[utoipa::path(
    tag = "Shield",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/shield/tokens",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    request_body = CreateShieldTokenRequest,
    responses(
        (status = 201, description = "Token created; `secret` is shown only now", body = CreatedShieldTokenResponse),
        (status = 400, description = "Invalid name", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Project or environment not found", body = ProblemDetails),
        (status = 409, description = "The project has the most tokens it may hold", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_shield_token(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Json(request): Json<CreateShieldTokenRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        ProjectsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    let user_id = auth.user_id_opt();
    // A caller that leaves before the answer never sees the secret, which is
    // shown only here. The token is still listed, so it can be revoked.
    let created = run_to_completion("create the Shield bypass token", async move {
        let created = state
            .service
            .create_token(project_id, environment_id, request, user_id)
            .await?;
        // The secret stays out of the audit entry.
        write_audit(
            &state,
            "SHIELD_BYPASS_TOKEN_CREATED",
            audit_context(user_id, &metadata),
            ShieldTokenAudit {
                context: audit_context(user_id, &metadata),
                project_id,
                environment_id,
                token_id: created.token.id,
                name: created.token.name.clone(),
                scope: created.token.scope,
            },
        )
        .await;
        Ok(created)
    })
    .await?;
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(created),
    ))
}

/// Revoke a bypass token
///
/// It stops working on every ingress once they reload their routes, which
/// this triggers.
#[utoipa::path(
    tag = "Shield",
    delete,
    path = "/projects/{project_id}/environments/{environment_id}/shield/tokens/{token_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("token_id" = i64, Path, description = "Bypass token ID")
    ),
    responses(
        (status = 200, description = "Token revoked", body = ShieldTokenResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Project, environment or token not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn revoke_shield_token(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id, token_id)): Path<(i32, i32, i64)>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        ProjectsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    let user_id = auth.user_id_opt();
    let token = run_to_completion("revoke the Shield bypass token", async move {
        let token = state
            .service
            .revoke_token(project_id, environment_id, token_id)
            .await?;
        write_audit(
            &state,
            "SHIELD_BYPASS_TOKEN_REVOKED",
            audit_context(user_id, &metadata),
            ShieldTokenAudit {
                context: audit_context(user_id, &metadata),
                project_id,
                environment_id,
                token_id,
                name: token.name.clone(),
                scope: token.scope,
            },
        )
        .await;
        Ok(token)
    })
    .await?;
    Ok(Json(token))
}

// ---- operator entries ----------------------------------------------------

async fn audit_entry(
    state: &ShieldConsoleState,
    name: &'static str,
    user_id: Option<i32>,
    metadata: &RequestMetadata,
    entry: &ShieldEntryResponse,
) {
    write_audit(
        state,
        name,
        audit_context(user_id, metadata),
        ShieldEntryAudit {
            context: audit_context(user_id, metadata),
            entry: entry.clone(),
        },
    )
    .await;
}

/// What a write does to an operator entry, and the audit entry it leaves.
enum EntryWrite {
    Create(CreateShieldEntryRequest),
    Update(i64, UpdateShieldEntryRequest),
    Delete(i64),
}

/// Writes an operator entry and audits it, to completion: a client that
/// disconnects after the write does not cost it its audit entry.
async fn write_entry(
    state: Arc<ShieldConsoleState>,
    owner: EntryOwner,
    write: EntryWrite,
    user_id: Option<i32>,
    metadata: RequestMetadata,
) -> Result<ShieldEntryResponse, Problem> {
    let operation = match write {
        EntryWrite::Create(_) => "add the Shield entry",
        EntryWrite::Update(..) => "change the Shield entry",
        EntryWrite::Delete(_) => "remove the Shield entry",
    };
    run_to_completion(operation, async move {
        let (name, entry) = match write {
            EntryWrite::Create(request) => (
                "SHIELD_ENTRY_CREATED",
                state.service.create_entry(owner, request, user_id).await?,
            ),
            EntryWrite::Update(entry_id, request) => (
                "SHIELD_ENTRY_UPDATED",
                state.service.update_entry(owner, entry_id, request).await?,
            ),
            EntryWrite::Delete(entry_id) => (
                "SHIELD_ENTRY_DELETED",
                state.service.delete_entry(owner, entry_id).await?,
            ),
        };
        audit_entry(&state, name, user_id, &metadata, &entry).await;
        Ok(entry)
    })
    .await
}

/// List a project's Shield entries
///
/// Address ranges and fingerprints this project allows, logs, challenges or
/// blocks, whatever the lists say. Not paginated: bounded by design, a project
/// holds at most 500 entries (creating more answers 409), all returned here.
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/projects/{project_id}/shield/entries",
    params(("project_id" = i32, Path, description = "Project ID")),
    responses(
        (status = 200, description = "Every entry of the project (at most 500, newest first)", body = Vec<ShieldEntryResponse>),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Project not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_project_shield_entries(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Path(project_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    project_scope_guard!(auth, project_id);
    Ok(Json(
        state
            .service
            .list_entries(EntryOwner::Project(project_id))
            .await?,
    ))
}

/// Add a Shield entry to a project
///
/// One address, CIDR range or JA4 fingerprint, with the verdict it gets. It
/// applies from the next snapshot, within minutes.
#[utoipa::path(
    tag = "Shield",
    post,
    path = "/projects/{project_id}/shield/entries",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = CreateShieldEntryRequest,
    responses(
        (status = 201, description = "Entry added", body = ShieldEntryResponse),
        (status = 400, description = "Invalid network, fingerprint, note or expiry", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Project not found", body = ProblemDetails),
        (status = 409, description = "The project has the most entries it may hold", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_project_shield_entry(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(project_id): Path<i32>,
    Json(request): Json<CreateShieldEntryRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        ProjectsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    let entry = write_entry(
        state,
        EntryOwner::Project(project_id),
        EntryWrite::Create(request),
        auth.user_id_opt(),
        metadata,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(entry)))
}

/// Get one of a project's Shield entries
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/projects/{project_id}/shield/entries/{entry_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("entry_id" = i64, Path, description = "Entry ID")
    ),
    responses(
        (status = 200, description = "The entry, as listed", body = ShieldEntryResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Entry not found in this project", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_project_shield_entry(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Path((project_id, entry_id)): Path<(i32, i64)>,
) -> Result<Json<ShieldEntryResponse>, Problem> {
    project_permission_guard!(auth, ProjectsRead, project_id, state.project_access_checker);
    project_scope_guard!(auth, project_id);
    Ok(Json(
        state
            .service
            .get_entry(EntryOwner::Project(project_id), entry_id)
            .await?,
    ))
}

/// Change a project's Shield entry
#[utoipa::path(
    tag = "Shield",
    put,
    path = "/projects/{project_id}/shield/entries/{entry_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("entry_id" = i64, Path, description = "Entry ID")
    ),
    request_body = UpdateShieldEntryRequest,
    responses(
        (status = 200, description = "Entry changed", body = ShieldEntryResponse),
        (status = 400, description = "Invalid note or expiry", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Entry not found in this project", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_project_shield_entry(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, entry_id)): Path<(i32, i64)>,
    Json(request): Json<UpdateShieldEntryRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        ProjectsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    let entry = write_entry(
        state,
        EntryOwner::Project(project_id),
        EntryWrite::Update(entry_id, request),
        auth.user_id_opt(),
        metadata,
    )
    .await?;
    Ok(Json(entry))
}

/// Remove a project's Shield entry
#[utoipa::path(
    tag = "Shield",
    delete,
    path = "/projects/{project_id}/shield/entries/{entry_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("entry_id" = i64, Path, description = "Entry ID")
    ),
    responses(
        (status = 204, description = "Entry removed"),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Entry not found in this project", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_project_shield_entry(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, entry_id)): Path<(i32, i64)>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        ProjectsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    write_entry(
        state,
        EntryOwner::Project(project_id),
        EntryWrite::Delete(entry_id),
        auth.user_id_opt(),
        metadata,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- platform ----------------------------------------------------------

/// Get the platform Shield settings
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/settings/shield",
    responses(
        (status = 200, description = "Platform Shield settings", body = ShieldSettings),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_shield_settings(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let settings = state
        .config_service
        .get_settings()
        .await
        .map_err(|e| settings_problem("read", e))?;
    Ok(Json(settings.shield))
}

/// Change the platform Shield settings
///
/// What the body leaves out keeps its value. Turning automatic bans off ends
/// the ones still running within about a minute. Instance admins only;
/// audit-logged as `SHIELD_SETTINGS_UPDATED`.
#[utoipa::path(
    tag = "Shield",
    put,
    path = "/settings/shield",
    request_body = UpdateShieldSettingsRequest,
    responses(
        (status = 200, description = "Settings saved", body = ShieldSettings),
        (status = 400, description = "A setting is out of range; nothing was saved", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 422, description = "The body names a setting that does not exist; nothing was saved"),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_shield_settings(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateShieldSettingsRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let user_id = auth.user_id_opt();
    let saved = run_to_completion("save the Shield settings", async move {
        // Best effort: the previous value only enriches the audit record.
        let previous = match state.config_service.get_settings().await {
            Ok(settings) => Some(settings.shield),
            Err(e) => {
                error!(error = %e, "Could not read the previous Shield settings for the audit record");
                None
            }
        };
        let saved = state
            .config_service
            .update_shield_settings(request)
            .await
            .map_err(|e| settings_problem("save", e))?;
        write_audit(
            &state,
            "SHIELD_SETTINGS_UPDATED",
            audit_context(user_id, &metadata),
            ShieldSettingsAudit {
                context: audit_context(user_id, &metadata),
                previous,
                settings: saved.clone(),
            },
        )
        .await;
        Ok(saved)
    })
    .await?;
    Ok(Json(saved))
}

/// Preview automatic bans
///
/// How many addresses automatic bans would have acted on in the last week
/// with this threshold, and in how many environments a ban applies. Changes
/// nothing.
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/settings/shield/auto-ban/preview",
    params(ShieldAutoBanPreviewQuery),
    responses(
        (status = 200, description = "What automatic bans would have done", body = ShieldAutoBanPreview),
        (status = 400, description = "Threshold out of range", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "The recorded events could not be read in time", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn preview_shield_auto_ban(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Query(query): Query<ShieldAutoBanPreviewQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let settings = state
        .config_service
        .get_settings()
        .await
        .map_err(|e| settings_problem("read", e))?;
    let probe_threshold = query
        .probe_threshold
        .unwrap_or(settings.shield.auto_ban.probe_threshold);
    Ok(Json(
        state
            .service
            .auto_ban_preview(probe_threshold, &settings.trusted_proxy_cidrs)
            .await?,
    ))
}

/// List platform Shield entries
///
/// Entries that apply to every project. Not paginated: bounded by design, the
/// platform holds at most 500 entries (creating more answers 409), all
/// returned here.
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/settings/shield/entries",
    responses(
        (status = 200, description = "Every platform entry (at most 500, newest first)", body = Vec<ShieldEntryResponse>),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_platform_shield_entries(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    Ok(Json(
        state.service.list_entries(EntryOwner::Platform).await?,
    ))
}

/// Add a platform Shield entry
#[utoipa::path(
    tag = "Shield",
    post,
    path = "/settings/shield/entries",
    request_body = CreateShieldEntryRequest,
    responses(
        (status = 201, description = "Entry added", body = ShieldEntryResponse),
        (status = 400, description = "Invalid network, fingerprint, note or expiry", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 409, description = "The platform has the most entries it may hold", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_platform_shield_entry(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateShieldEntryRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let entry = write_entry(
        state,
        EntryOwner::Platform,
        EntryWrite::Create(request),
        auth.user_id_opt(),
        metadata,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(entry)))
}

/// Get one platform Shield entry
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/settings/shield/entries/{entry_id}",
    params(("entry_id" = i64, Path, description = "Entry ID")),
    responses(
        (status = 200, description = "The entry, as listed", body = ShieldEntryResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Entry not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_platform_shield_entry(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Path(entry_id): Path<i64>,
) -> Result<Json<ShieldEntryResponse>, Problem> {
    permission_guard!(auth, SettingsRead);
    Ok(Json(
        state
            .service
            .get_entry(EntryOwner::Platform, entry_id)
            .await?,
    ))
}

/// Change a platform Shield entry
#[utoipa::path(
    tag = "Shield",
    put,
    path = "/settings/shield/entries/{entry_id}",
    params(("entry_id" = i64, Path, description = "Entry ID")),
    request_body = UpdateShieldEntryRequest,
    responses(
        (status = 200, description = "Entry changed", body = ShieldEntryResponse),
        (status = 400, description = "Invalid note or expiry", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Entry not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_platform_shield_entry(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(entry_id): Path<i64>,
    Json(request): Json<UpdateShieldEntryRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let entry = write_entry(
        state,
        EntryOwner::Platform,
        EntryWrite::Update(entry_id, request),
        auth.user_id_opt(),
        metadata,
    )
    .await?;
    Ok(Json(entry))
}

/// Remove a platform Shield entry
#[utoipa::path(
    tag = "Shield",
    delete,
    path = "/settings/shield/entries/{entry_id}",
    params(("entry_id" = i64, Path, description = "Entry ID")),
    responses(
        (status = 204, description = "Entry removed"),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Entry not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_platform_shield_entry(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(entry_id): Path<i64>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    write_entry(
        state,
        EntryOwner::Platform,
        EntryWrite::Delete(entry_id),
        auth.user_id_opt(),
        metadata,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// List fleet learning's proposals
///
/// Addresses and fingerprints learning proposes to challenge or block. One
/// applies once an instance admin approves it, or for as long as an automatic
/// ban on it runs; `state=active` lists those.
#[utoipa::path(
    tag = "Shield",
    get,
    path = "/settings/shield/proposals",
    params(ShieldProposalsQuery),
    responses(
        (status = 200, description = "A page of proposals that have not expired, newest evidence first", body = ShieldProposalPage),
        (status = 400, description = "Search too long", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_shield_proposals(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Query(query): Query<ShieldProposalsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    Ok(Json(state.service.list_proposals(query).await?))
}

/// Approve a proposal
///
/// The address or fingerprint is challenged or blocked on every ingress
/// until the proposal expires, however long an automatic ban would have
/// lasted. Also changes an earlier rejection.
#[utoipa::path(
    tag = "Shield",
    post,
    path = "/settings/shield/proposals/{proposal_id}/approve",
    params(("proposal_id" = i64, Path, description = "Proposal ID")),
    responses(
        (status = 200, description = "Proposal approved", body = ShieldProposalResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Proposal not found or expired", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn approve_shield_proposal(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(proposal_id): Path<i64>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    decide_proposal(
        state,
        auth.user_id_opt(),
        metadata,
        proposal_id,
        ShieldProposalStatus::Approved,
    )
    .await
}

/// Reject a proposal
///
/// Learning keeps the rejection until the proposal expires, so it is not
/// proposed or banned again meanwhile. Also withdraws an earlier approval,
/// lifts a running automatic ban and forgets how often the address was banned.
#[utoipa::path(
    tag = "Shield",
    post,
    path = "/settings/shield/proposals/{proposal_id}/reject",
    params(("proposal_id" = i64, Path, description = "Proposal ID")),
    responses(
        (status = 200, description = "Proposal rejected", body = ShieldProposalResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Proposal not found or expired", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn reject_shield_proposal(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(proposal_id): Path<i64>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    decide_proposal(
        state,
        auth.user_id_opt(),
        metadata,
        proposal_id,
        ShieldProposalStatus::Rejected,
    )
    .await
}

/// Decide several proposals
///
/// Approves or rejects up to 100 proposals at once, as the single endpoints
/// do. Proposals that expired meanwhile are named in `missing`.
#[utoipa::path(
    tag = "Shield",
    post,
    path = "/settings/shield/proposals/decide",
    request_body = DecideShieldProposalsRequest,
    responses(
        (status = 200, description = "Proposals decided", body = DecideShieldProposalsResponse),
        (status = 400, description = "No or too many proposals", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 422, description = "The status is not `approved` or `rejected`"),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn decide_shield_proposals(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<DecideShieldProposalsRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let user_id = auth.user_id_opt();
    let outcome = run_to_completion("decide the Shield proposals", async move {
        let outcome = state
            .service
            .decide_proposals(&request.proposal_ids, request.status.into(), user_id)
            .await?;
        if !outcome.decided.is_empty() {
            write_audit(
                &state,
                decision_audit_name(request.status.into()),
                audit_context(user_id, &metadata),
                ShieldProposalsAudit {
                    context: audit_context(user_id, &metadata),
                    proposals: outcome.decided.clone(),
                },
            )
            .await;
        }
        Ok(outcome)
    })
    .await?;
    Ok(Json(outcome))
}

/// Always allow a proposal's subject
///
/// Rejects the proposal, lifts any ban on it, and adds a platform-wide allow
/// entry, so Shield lets the address or fingerprint through and never bans it
/// automatically. Remove the entry to undo it.
#[utoipa::path(
    tag = "Shield",
    post,
    path = "/settings/shield/proposals/{proposal_id}/allow",
    params(("proposal_id" = i64, Path, description = "Proposal ID")),
    responses(
        (status = 200, description = "Subject allowed", body = AllowShieldProposalResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Proposal not found or expired", body = ProblemDetails),
        (status = 409, description = "The platform already has as many entries as it can hold", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn allow_shield_proposal(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ShieldConsoleState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(proposal_id): Path<i64>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let user_id = auth.user_id_opt();
    let allowed = run_to_completion("allow the Shield proposal's subject", async move {
        let allowed = state.service.allow_proposal(proposal_id, user_id).await?;
        write_audit(
            &state,
            "SHIELD_PROPOSAL_ALLOWED",
            audit_context(user_id, &metadata),
            ShieldProposalAllowedAudit {
                context: audit_context(user_id, &metadata),
                proposal: allowed.proposal.clone(),
                entry: allowed.entry.clone(),
            },
        )
        .await;
        Ok(allowed)
    })
    .await?;
    Ok(Json(allowed))
}

fn decision_audit_name(status: ShieldProposalStatus) -> &'static str {
    match status {
        ShieldProposalStatus::Approved => "SHIELD_PROPOSAL_APPROVED",
        ShieldProposalStatus::Rejected | ShieldProposalStatus::Pending => {
            "SHIELD_PROPOSAL_REJECTED"
        }
    }
}

async fn decide_proposal(
    state: Arc<ShieldConsoleState>,
    user_id: Option<i32>,
    metadata: RequestMetadata,
    proposal_id: i64,
    status: ShieldProposalStatus,
) -> Result<Json<ShieldProposalResponse>, Problem> {
    let proposal = run_to_completion("decide the Shield proposal", async move {
        let proposal = state
            .service
            .decide_proposal(proposal_id, status, user_id)
            .await?;
        write_audit(
            &state,
            decision_audit_name(status),
            audit_context(user_id, &metadata),
            ShieldProposalAudit {
                context: audit_context(user_id, &metadata),
                proposal: proposal.clone(),
            },
        )
        .await;
        Ok(proposal)
    })
    .await?;
    Ok(Json(proposal))
}

pub fn create_routes() -> axum::Router<Arc<ShieldConsoleState>> {
    use axum::routing::{delete, get, post};

    const ENV: &str = "/projects/{project_id}/environments/{environment_id}/shield";
    axum::Router::new()
        .route(&format!("{ENV}/summary"), get(get_shield_summary))
        .route(&format!("{ENV}/events"), get(list_shield_events))
        .route(&format!("{ENV}/lookup"), get(lookup_shield_client))
        .route(
            &format!("{ENV}/tokens"),
            get(list_shield_tokens).post(create_shield_token),
        )
        .route(
            &format!("{ENV}/tokens/{{token_id}}"),
            delete(revoke_shield_token),
        )
        .route(
            "/projects/{project_id}/shield/entries",
            get(list_project_shield_entries).post(create_project_shield_entry),
        )
        .route(
            "/projects/{project_id}/shield/entries/{entry_id}",
            get(get_project_shield_entry)
                .put(update_project_shield_entry)
                .delete(delete_project_shield_entry),
        )
        .route(
            "/settings/shield",
            get(get_shield_settings).put(update_shield_settings),
        )
        .route(
            "/settings/shield/auto-ban/preview",
            get(preview_shield_auto_ban),
        )
        .route(
            "/settings/shield/entries",
            get(list_platform_shield_entries).post(create_platform_shield_entry),
        )
        .route(
            "/settings/shield/entries/{entry_id}",
            get(get_platform_shield_entry)
                .put(update_platform_shield_entry)
                .delete(delete_platform_shield_entry),
        )
        .route("/settings/shield/proposals", get(list_shield_proposals))
        .route(
            "/settings/shield/proposals/{proposal_id}/approve",
            post(approve_shield_proposal),
        )
        .route(
            "/settings/shield/proposals/{proposal_id}/reject",
            post(reject_shield_proposal),
        )
        .route(
            "/settings/shield/proposals/{proposal_id}/allow",
            post(allow_shield_proposal),
        )
        .route(
            "/settings/shield/proposals/decide",
            post(decide_shield_proposals),
        )
}

pub fn openapi() -> utoipa::openapi::OpenApi {
    use utoipa::OpenApi;

    #[derive(OpenApi)]
    #[openapi(
        paths(
            get_shield_summary,
            list_shield_events,
            lookup_shield_client,
            list_shield_tokens,
            create_shield_token,
            revoke_shield_token,
            list_project_shield_entries,
            get_project_shield_entry,
            create_project_shield_entry,
            update_project_shield_entry,
            delete_project_shield_entry,
            get_shield_settings,
            update_shield_settings,
            list_platform_shield_entries,
            get_platform_shield_entry,
            create_platform_shield_entry,
            update_platform_shield_entry,
            delete_platform_shield_entry,
            list_shield_proposals,
            approve_shield_proposal,
            reject_shield_proposal,
            allow_shield_proposal,
            decide_shield_proposals,
            preview_shield_auto_ban,
        ),
        components(schemas(
            ShieldSummaryResponse,
            ShieldWindow,
            ShieldModeSource,
            ShieldVerdictCounts,
            ShieldSourceCount,
            ShieldWouldHave,
            ShieldChallengeCounts,
            ShieldSolveTimes,
            ShieldEventsResponse,
            ShieldEventResponse,
            ShieldLookupResponse,
            ShieldTokenResponse,
            ShieldTokenScope,
            CreateShieldTokenRequest,
            CreatedShieldTokenResponse,
            ShieldEntryResponse,
            ShieldEntryScope,
            ShieldEntryVerdict,
            CreateShieldEntryRequest,
            UpdateShieldEntryRequest,
            ShieldProposalPage,
            ShieldProposalResponse,
            ShieldProposalKind,
            ShieldProposalStatus,
            ShieldProposalState,
            ShieldProposalBan,
            ShieldProposalDecision,
            DecideShieldProposalsRequest,
            DecideShieldProposalsResponse,
            AllowShieldProposalResponse,
            ShieldAutoBanPreview,
            ShieldSettings,
            ShieldAutoBanSettings,
            UpdateShieldSettingsRequest,
            UpdateShieldAutoBanRequest,
            temps_shield::ShieldMode,
        )),
        tags(
            (name = "Shield", description = "Shield modes, events, lookups, bypass tokens and operator entries (ADR 066)")
        )
    )]
    struct ShieldApiDoc;

    ShieldApiDoc::openapi()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_authz::{AuthContext, Role};
    use tower::ServiceExt;

    #[test]
    fn a_refused_settings_change_is_a_conflict_with_its_reason() {
        let refusal = temps_core::settings_refusal::SettingsWriteRefusal::Refused {
            reason: "Not on this instance.".to_string(),
        };
        let problem = settings_problem("save", refusal.into());
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["detail"], "Not on this instance.");
    }

    #[derive(Default)]
    struct RecordingAudit {
        entries: std::sync::Mutex<Vec<(String, String)>>,
        /// When set, an entry waits here for a permit before it is recorded.
        gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    impl RecordingAudit {
        fn recorded(&self) -> Vec<(String, String)> {
            self.entries
                .lock()
                .map(|entries| entries.clone())
                .unwrap_or_default()
        }
    }

    #[async_trait::async_trait]
    impl AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let payload = operation.serialize()?;
            if let Some(gate) = &self.gate {
                if let Ok(permit) = gate.acquire().await {
                    permit.forget();
                }
            }
            if let Ok(mut entries) = self.entries.lock() {
                entries.push((operation.operation_type(), payload));
            }
            Ok(())
        }
    }

    struct DenyEveryProject;

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for DenyEveryProject {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(false)
        }
    }

    fn user() -> temps_entities::users::Model {
        let now = chrono::Utc::now();
        temps_entities::users::Model {
            id: 1,
            name: "Test User".to_string(),
            email: "user1@example.test".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "203.0.113.9".to_string(),
            user_agent: "route-test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://console.test".to_string(),
            scheme: "http".to_string(),
            host: "console.test".to_string(),
            is_secure: false,
        }
    }

    fn app(
        db: Arc<sea_orm::DatabaseConnection>,
        auth: Option<AuthContext>,
        checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
        audit: Arc<RecordingAudit>,
    ) -> axum::Router {
        let stats = Arc::new(crate::storage::shield_stats::PostgresShieldStats::new(
            db.clone(),
        ));
        app_reading(db, stats, auth, checker, audit)
    }

    /// The console with its recorded events read from `stats`.
    fn app_reading(
        db: Arc<sea_orm::DatabaseConnection>,
        stats: Arc<dyn crate::storage::shield_stats::ShieldStatsStorage>,
        auth: Option<AuthContext>,
        checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
        audit: Arc<RecordingAudit>,
    ) -> axum::Router {
        let config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgresql://test".to_string(),
            None,
            Some("127.0.0.1:8000".to_string()),
        )
        .expect("ServerConfig::new");
        let state = Arc::new(ShieldConsoleState {
            service: Arc::new(ShieldConsoleService::new(db.clone(), stats)),
            config_service: Arc::new(temps_config::ConfigService::new(Arc::new(config), db)),
            audit_service: audit,
            project_access_checker: checker,
        });
        create_routes()
            .layer(axum::middleware::from_fn(
                move |mut request: axum::extract::Request, next: axum::middleware::Next| {
                    let auth = auth.clone();
                    async move {
                        request.extensions_mut().insert(metadata());
                        if let Some(auth) = auth {
                            request.extensions_mut().insert(auth);
                        }
                        next.run(request).await
                    }
                },
            ))
            .with_state(state)
    }

    fn mock() -> Arc<sea_orm::DatabaseConnection> {
        Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection())
    }

    fn request(method: &str, uri: &str) -> Request<Body> {
        let method = Method::from_bytes(method.as_bytes()).expect("known method");
        let body = match method {
            Method::POST if uri.ends_with("/tokens") => serde_json::json!({ "name": "CI" }),
            Method::POST if uri.ends_with("/decide") => {
                serde_json::json!({ "proposal_ids": [3], "status": "rejected" })
            }
            Method::POST => serde_json::json!({ "network": "203.0.113.0/24", "verdict": "block" }),
            Method::PUT if uri == "/settings/shield" => {
                serde_json::json!({ "share_observations": false })
            }
            Method::PUT => serde_json::json!({ "verdict": "log" }),
            _ => serde_json::Value::Null,
        };
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .expect("request builds")
    }

    async fn send(
        app: axum::Router,
        request: Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let response = app.oneshot(request).await.expect("router answers");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, headers, body)
    }

    const ENV: &str = "/projects/5/environments/9/shield";
    const PROJECT_ROUTES: [(&str, &str); 11] = [
        ("GET", "/projects/5/environments/9/shield/summary?window=7d"),
        ("GET", "/projects/5/environments/9/shield/events?limit=5"),
        (
            "GET",
            "/projects/5/environments/9/shield/lookup?ip=203.0.113.9",
        ),
        ("GET", "/projects/5/environments/9/shield/tokens"),
        ("POST", "/projects/5/environments/9/shield/tokens"),
        ("DELETE", "/projects/5/environments/9/shield/tokens/3"),
        ("GET", "/projects/5/shield/entries"),
        ("POST", "/projects/5/shield/entries"),
        ("GET", "/projects/5/shield/entries/3"),
        ("PUT", "/projects/5/shield/entries/3"),
        ("DELETE", "/projects/5/shield/entries/3"),
    ];
    const PLATFORM_ROUTES: [(&str, &str); 13] = [
        ("GET", "/settings/shield"),
        ("PUT", "/settings/shield"),
        ("GET", "/settings/shield/entries"),
        ("POST", "/settings/shield/entries"),
        ("GET", "/settings/shield/entries/3"),
        ("PUT", "/settings/shield/entries/3"),
        ("DELETE", "/settings/shield/entries/3"),
        ("GET", "/settings/shield/proposals?status=pending"),
        ("POST", "/settings/shield/proposals/3/approve"),
        ("POST", "/settings/shield/proposals/3/reject"),
        ("POST", "/settings/shield/proposals/3/allow"),
        ("POST", "/settings/shield/proposals/decide"),
        ("GET", "/settings/shield/auto-ban/preview"),
    ];

    fn assert_problem(
        outcome: &(StatusCode, axum::http::HeaderMap, serde_json::Value),
        status: StatusCode,
        title: &str,
    ) {
        assert_eq!(outcome.0, status, "body: {}", outcome.2);
        assert_eq!(outcome.2["title"], title, "body: {}", outcome.2);
    }

    #[tokio::test]
    async fn every_route_requires_authentication() {
        for (method, uri) in PROJECT_ROUTES.iter().chain(PLATFORM_ROUTES.iter()) {
            // Nothing is queued: the database must not be reached.
            let audit = Arc::new(RecordingAudit::default());
            let outcome = send(app(mock(), None, None, audit.clone()), request(method, uri)).await;
            assert_problem(
                &outcome,
                StatusCode::UNAUTHORIZED,
                "Authentication Required",
            );
            assert!(audit.recorded().is_empty(), "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn project_writes_need_projects_write_and_platform_writes_settings_write() {
        for (method, uri) in PROJECT_ROUTES {
            if method == "GET" {
                continue;
            }
            let outcome = send(
                app(
                    mock(),
                    Some(AuthContext::new_session(user(), Role::Reader)),
                    None,
                    Arc::default(),
                ),
                request(method, uri),
            )
            .await;
            assert_problem(&outcome, StatusCode::FORBIDDEN, "Insufficient Permissions");
        }
        // A project member is not an instance admin.
        for (method, uri) in PLATFORM_ROUTES {
            if method == "GET" {
                continue;
            }
            let outcome = send(
                app(
                    mock(),
                    Some(AuthContext::new_session(user(), Role::User)),
                    None,
                    Arc::default(),
                ),
                request(method, uri),
            )
            .await;
            assert_problem(&outcome, StatusCode::FORBIDDEN, "Insufficient Permissions");
        }
    }

    /// Proposals carry visitors' addresses and deciding one blocks traffic
    /// everywhere, so neither a project member nor a reader reaches them,
    /// nor the preview that counts those addresses.
    #[tokio::test]
    async fn only_instance_admins_read_or_decide_proposals() {
        for role in [Role::User, Role::Reader] {
            for uri in [
                "/settings/shield/proposals",
                "/settings/shield/proposals?status=approved",
                "/settings/shield/auto-ban/preview",
                "/settings/shield/auto-ban/preview?probe_threshold=5",
            ] {
                let audit = Arc::new(RecordingAudit::default());
                // Nothing is queued: the database must not be reached.
                let outcome = send(
                    app(
                        mock(),
                        Some(AuthContext::new_session(user(), role.clone())),
                        None,
                        audit.clone(),
                    ),
                    request("GET", uri),
                )
                .await;
                assert_problem(&outcome, StatusCode::FORBIDDEN, "Insufficient Permissions");
                assert!(audit.recorded().is_empty(), "{uri}");
            }
        }
    }

    #[tokio::test]
    async fn a_user_outside_the_project_team_is_refused_everywhere() {
        let checker: Arc<dyn temps_core::ProjectAccessChecker> = Arc::new(DenyEveryProject);
        for (method, uri) in PROJECT_ROUTES {
            let audit = Arc::new(RecordingAudit::default());
            let outcome = send(
                app(
                    mock(),
                    Some(AuthContext::new_session(user(), Role::User)),
                    Some(checker.clone()),
                    audit.clone(),
                ),
                request(method, uri),
            )
            .await;
            assert_problem(&outcome, StatusCode::FORBIDDEN, "Project Access Denied");
            assert!(audit.recorded().is_empty(), "{method} {uri}");
        }
    }

    fn entry_row(
        id: i64,
        project_id: Option<i32>,
    ) -> temps_entities::shield_operator_entries::Model {
        temps_entities::shield_operator_entries::Model {
            id,
            scope: if project_id.is_some() {
                "project"
            } else {
                "platform"
            }
            .to_string(),
            project_id,
            network: Some("203.0.113.0/24".to_string()),
            ja4: None,
            verdict: "block".to_string(),
            note: Some("scanner".to_string()),
            created_by: Some(1),
            created_at: chrono::Utc::now(),
            expires_at: None,
        }
    }

    /// One entry reads back as the list shows it; an entry of another owner,
    /// or one that does not exist, is a 404 naming the entry.
    #[tokio::test]
    async fn one_entry_reads_back_or_is_a_404_naming_it() {
        for (uri, project_id) in [
            ("/projects/5/shield/entries/3", Some(5)),
            ("/settings/shield/entries/3", None),
        ] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![entry_row(3, project_id)]])
                    .append_query_results([
                        Vec::<temps_entities::shield_operator_entries::Model>::new(),
                    ])
                    .into_connection(),
            );
            let admin = || Some(AuthContext::new_session(user(), Role::Admin));
            let (status, _, body) = send(
                app(db.clone(), admin(), None, Arc::default()),
                request("GET", uri),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            assert_eq!(body["id"], 3, "{uri}: {body}");
            assert_eq!(body["verdict"], "block", "{uri}: {body}");

            let outcome = send(app(db, admin(), None, Arc::default()), request("GET", uri)).await;
            assert_problem(&outcome, StatusCode::NOT_FOUND, "Shield Entry Not Found");
            assert!(
                outcome.2["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains('3')),
                "{uri}: {}",
                outcome.2
            );
        }
    }

    #[test]
    fn errors_map_to_distinct_statuses() {
        let status = |error| Problem::from(error).status_code;
        assert_eq!(
            status(ShieldConsoleError::EnvironmentNotFound {
                project_id: 5,
                environment_id: 9
            }),
            StatusCode::NOT_FOUND
        );
        let missing = Problem::from(ShieldConsoleError::ProposalNotFound { proposal_id: 7 });
        assert_eq!(missing.status_code, StatusCode::NOT_FOUND);
        assert_eq!(
            missing.body.get("title").and_then(|title| title.as_str()),
            Some("Shield Proposal Not Found")
        );
        assert_eq!(
            status(ShieldConsoleError::Validation {
                message: "bad".into()
            }),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(ShieldConsoleError::LimitReached {
                scope: "Project 5".into(),
                what: "Shield entries",
                limit: 500
            }),
            StatusCode::CONFLICT
        );
        assert_eq!(
            status(ShieldConsoleError::Database(sea_orm::DbErr::Custom(
                "boom".into()
            ))),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// An admin approves and rejects over HTTP: each decision is stored with
    /// who made it and audited with the proposal; a missing one is a 404
    /// that leaves no audit record.
    #[tokio::test]
    async fn an_admin_decides_a_proposal_and_each_decision_is_audited() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker not available, skipping Shield proposal route test");
                return;
            }
            Err(error) => panic!("test database: {error}"),
        };
        let db = test_db.connection_arc();
        sea_orm::ConnectionTrait::execute_unprepared(
            db.as_ref(),
            "INSERT INTO users (id, name, email, created_at, updated_at) VALUES \
             (1, 'Test User', 'user1@example.test', now(), now()); \
             INSERT INTO shield_observed (id, kind, subject, verdict, reason, first_seen, \
             last_seen, hits, expires_at) VALUES \
             (3, 'ip', '203.0.113.7', 'block', 'exploit CVE-2021-41773', now(), now(), 1, \
              now() + interval '7 days')",
        )
        .await
        .expect("seed user and proposal");
        let audit = Arc::new(RecordingAudit::default());
        let admin = AuthContext::new_session(user(), Role::Admin);
        let call = |method: &'static str, uri: &'static str| {
            send(
                app(db.clone(), Some(admin.clone()), None, audit.clone()),
                request(method, uri),
            )
        };

        let pending = call("GET", "/settings/shield/proposals?status=pending").await;
        assert_eq!(pending.0, StatusCode::OK, "body: {}", pending.2);
        assert_eq!(pending.2["total"], 1);
        assert_eq!(pending.2["items"][0]["subject"], "203.0.113.7");
        assert_eq!(pending.2["items"][0]["status"], "pending");

        let approved = call("POST", "/settings/shield/proposals/3/approve").await;
        assert_eq!(approved.0, StatusCode::OK, "body: {}", approved.2);
        assert_eq!(approved.2["status"], "approved");
        assert_eq!(approved.2["decided_by"], 1);
        assert!(approved.2["decided_at"].is_string());

        let rejected = call("POST", "/settings/shield/proposals/3/reject").await;
        assert_eq!(rejected.0, StatusCode::OK, "body: {}", rejected.2);
        assert_eq!(rejected.2["status"], "rejected");
        let listed = call("GET", "/settings/shield/proposals?status=rejected").await;
        assert_eq!(
            listed.2["items"].as_array().map(Vec::len),
            Some(1),
            "body: {}",
            listed.2
        );

        let missing = call("POST", "/settings/shield/proposals/99/approve").await;
        assert_problem(&missing, StatusCode::NOT_FOUND, "Shield Proposal Not Found");

        let recorded = audit.recorded();
        let names: Vec<&str> = recorded.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            ["SHIELD_PROPOSAL_APPROVED", "SHIELD_PROPOSAL_REJECTED"]
        );
        assert!(
            recorded[0].1.contains(r#""subject":"203.0.113.7""#),
            "{}",
            recorded[0].1
        );
        assert!(
            recorded[0].1.contains(r#""status":"approved""#),
            "{}",
            recorded[0].1
        );
    }

    /// Bulk decisions and "always allow" lift the ban and are audited per
    /// proposal; settings change one value at a time and refuse bad ones.
    #[tokio::test]
    async fn an_admin_lifts_bans_in_bulk_and_tunes_the_rule() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker not available, skipping Shield ban route test");
                return;
            }
            Err(error) => panic!("test database: {error}"),
        };
        let db = test_db.connection_arc();
        sea_orm::ConnectionTrait::execute_unprepared(
            db.as_ref(),
            "INSERT INTO users (id, name, email, created_at, updated_at) VALUES \
             (1, 'Test User', 'user1@example.test', now(), now()); \
             INSERT INTO shield_observed (id, kind, subject, verdict, reason, first_seen, \
             last_seen, hits, expires_at, banned_at, banned_until, ban_verdict, offences) \
             SELECT n, 'ip', '203.0.113.' || n, 'block', 'probe secrets-probe', now(), now(), 9, \
             now() + interval '7 days', now(), now() + interval '1 hour', 'block', 1 \
             FROM generate_series(3, 4) AS n",
        )
        .await
        .expect("seed user and bans");
        let audit = Arc::new(RecordingAudit::default());
        let admin = AuthContext::new_session(user(), Role::Admin);
        let call = |method: &str, uri: &str, body: Option<serde_json::Value>| {
            let mut request = request(method, uri);
            if let Some(body) = body {
                *request.body_mut() = Body::from(body.to_string());
            }
            send(
                app(db.clone(), Some(admin.clone()), None, audit.clone()),
                request,
            )
        };

        let active = call("GET", "/settings/shield/proposals?state=active", None).await;
        assert_eq!(active.0, StatusCode::OK, "body: {}", active.2);
        assert_eq!(active.2["total"], 2);
        assert_eq!(active.2["items"][0]["ban"]["verdict"], "block");

        let decided = call(
            "POST",
            "/settings/shield/proposals/decide",
            Some(serde_json::json!({ "proposal_ids": [3, 99], "status": "rejected" })),
        )
        .await;
        assert_eq!(decided.0, StatusCode::OK, "body: {}", decided.2);
        assert_eq!(decided.2["decided"][0]["state"], "rejected");
        assert_eq!(decided.2["missing"], serde_json::json!([99]));
        let nothing = call(
            "POST",
            "/settings/shield/proposals/decide",
            Some(serde_json::json!({ "proposal_ids": [], "status": "rejected" })),
        )
        .await;
        assert_eq!(nothing.0, StatusCode::BAD_REQUEST, "body: {}", nothing.2);
        // Nothing is set back to pending.
        let undecided = call(
            "POST",
            "/settings/shield/proposals/decide",
            Some(serde_json::json!({ "proposal_ids": [3], "status": "pending" })),
        )
        .await;
        assert_eq!(undecided.0, StatusCode::UNPROCESSABLE_ENTITY);

        let allowed = call("POST", "/settings/shield/proposals/4/allow", None).await;
        assert_eq!(allowed.0, StatusCode::OK, "body: {}", allowed.2);
        assert_eq!(allowed.2["proposal"]["state"], "rejected");
        assert_eq!(allowed.2["entry"]["verdict"], "allow");
        let missing = call("POST", "/settings/shield/proposals/99/allow", None).await;
        assert_problem(&missing, StatusCode::NOT_FOUND, "Shield Proposal Not Found");
        let active = call("GET", "/settings/shield/proposals?state=active", None).await;
        assert_eq!(active.2["total"], 0, "body: {}", active.2);

        let tuned = call(
            "PUT",
            "/settings/shield",
            Some(serde_json::json!({ "auto_ban": { "enabled": true, "backoff_multiplier": 2 } })),
        )
        .await;
        assert_eq!(tuned.0, StatusCode::OK, "body: {}", tuned.2);
        assert_eq!(tuned.2["share_observations"], true);
        assert_eq!(tuned.2["auto_ban"]["backoff_multiplier"], 2);
        assert_eq!(tuned.2["auto_ban"]["first_ban_minutes"], 60);
        let refused = call(
            "PUT",
            "/settings/shield",
            Some(serde_json::json!({ "auto_ban": { "max_ban_minutes": 30 } })),
        )
        .await;
        assert_eq!(refused.0, StatusCode::BAD_REQUEST, "body: {}", refused.2);
        // `enable` is not a setting: saying it was saved would leave bans on.
        let misspelled = call(
            "PUT",
            "/settings/shield",
            Some(serde_json::json!({ "auto_ban": { "enable": false } })),
        )
        .await;
        assert_eq!(misspelled.0, StatusCode::UNPROCESSABLE_ENTITY);
        let kept = call("GET", "/settings/shield", None).await;
        assert_eq!(kept.2, tuned.2);

        let preview = call(
            "GET",
            "/settings/shield/auto-ban/preview?probe_threshold=5",
            None,
        )
        .await;
        assert_eq!(preview.0, StatusCode::OK, "body: {}", preview.2);
        assert_eq!(preview.2["probe_threshold"], 5);
        // Without a threshold it counts for the saved one.
        let saved = call("GET", "/settings/shield/auto-ban/preview", None).await;
        assert_eq!(saved.2["probe_threshold"], 5, "body: {}", saved.2);
        for threshold in [0, 1001] {
            let refused = call(
                "GET",
                &format!("/settings/shield/auto-ban/preview?probe_threshold={threshold}"),
                None,
            )
            .await;
            assert_problem(&refused, StatusCode::BAD_REQUEST, "Invalid Shield Request");
            assert_eq!(
                refused.2["detail"],
                format!("probe_threshold is {threshold}; it must be between 1 and 1000")
            );
        }
        // The recorded events cannot be read: nothing listens there.
        let unreachable = ::clickhouse::Client::default().with_url("http://127.0.0.1:1");
        let unread = send(
            app_reading(
                db.clone(),
                Arc::new(crate::storage::shield_stats::ClickHouseShieldStats::new(
                    unreachable,
                )),
                Some(admin.clone()),
                None,
                audit.clone(),
            ),
            request("GET", "/settings/shield/auto-ban/preview?probe_threshold=5"),
        )
        .await;
        assert_problem(
            &unread,
            StatusCode::SERVICE_UNAVAILABLE,
            "Preview Unavailable",
        );

        let recorded = audit.recorded();
        let names: Vec<&str> = recorded.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "SHIELD_PROPOSAL_REJECTED",
                "SHIELD_PROPOSAL_ALLOWED",
                "SHIELD_SETTINGS_UPDATED"
            ]
        );
    }

    /// A client that disconnects once its write is done does not take the
    /// audit entry with it: the write and its entry finish on their own.
    /// Every Shield write that is audited is here.
    #[tokio::test]
    async fn a_client_that_leaves_does_not_lose_the_audit_entry() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker not available, skipping Shield disconnect test");
                return;
            }
            Err(error) => panic!("test database: {error}"),
        };
        let db = test_db.connection_arc();
        sea_orm::ConnectionTrait::execute_unprepared(
            db.as_ref(),
            "INSERT INTO users (id, name, email, created_at, updated_at) VALUES \
             (1, 'Test User', 'user1@example.test', now(), now()); \
             INSERT INTO shield_observed (id, kind, subject, verdict, reason, first_seen, \
             last_seen, hits, expires_at) \
             SELECT n, 'ip', '203.0.113.' || n, 'block', 'probe secrets-probe', now(), now(), 9, \
             now() + interval '7 days' FROM generate_series(3, 4) AS n; \
             INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch, \
             preset, created_at, updated_at, slug) VALUES \
             (5, 'shield-routes', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), 'shield-routes'); \
             INSERT INTO environments (id, project_id, name, slug, subdomain, host, upstreams, \
             created_at, updated_at) VALUES \
             (9, 5, 'production', 'production', 'shield-routes-prod', '', '[]', now(), now()); \
             INSERT INTO shield_bypass_tokens (id, project_id, environment_id, name, token_hash, \
             created_at) VALUES (81, 5, 9, 'Left behind', 'not-a-real-hash', now()); \
             INSERT INTO shield_operator_entries (id, scope, project_id, network, verdict, \
             created_at) VALUES \
             (71, 'project', 5, '198.51.100.0/24', 'block', now()), \
             (72, 'platform', NULL, '198.51.100.0/24', 'block', now())",
        )
        .await
        .expect("seed user, proposals, project, token and entries");
        // Every audit entry waits here, as a slow audit log would make it.
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let audit = Arc::new(RecordingAudit {
            gate: Some(gate.clone()),
            ..Default::default()
        });
        let admin = AuthContext::new_session(user(), Role::Admin);
        for (method, uri, entry) in [
            (
                "POST",
                "/settings/shield/proposals/3/approve",
                "SHIELD_PROPOSAL_APPROVED",
            ),
            (
                "POST",
                "/settings/shield/proposals/decide",
                "SHIELD_PROPOSAL_REJECTED",
            ),
            (
                "POST",
                "/settings/shield/proposals/4/allow",
                "SHIELD_PROPOSAL_ALLOWED",
            ),
            ("PUT", "/settings/shield", "SHIELD_SETTINGS_UPDATED"),
            (
                "POST",
                "/projects/5/environments/9/shield/tokens",
                "SHIELD_BYPASS_TOKEN_CREATED",
            ),
            (
                "DELETE",
                "/projects/5/environments/9/shield/tokens/81",
                "SHIELD_BYPASS_TOKEN_REVOKED",
            ),
            ("POST", "/projects/5/shield/entries", "SHIELD_ENTRY_CREATED"),
            (
                "PUT",
                "/projects/5/shield/entries/71",
                "SHIELD_ENTRY_UPDATED",
            ),
            (
                "DELETE",
                "/projects/5/shield/entries/71",
                "SHIELD_ENTRY_DELETED",
            ),
            ("POST", "/settings/shield/entries", "SHIELD_ENTRY_CREATED"),
            ("PUT", "/settings/shield/entries/72", "SHIELD_ENTRY_UPDATED"),
            (
                "DELETE",
                "/settings/shield/entries/72",
                "SHIELD_ENTRY_DELETED",
            ),
        ] {
            let before = audit.recorded().len();
            let leaving = send(
                app(db.clone(), Some(admin.clone()), None, audit.clone()),
                request(method, uri),
            );
            // The write is done and its entry waits; the client gives up.
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(1500), leaving)
                    .await
                    .is_err(),
                "{method} {uri} answered before its audit entry was written"
            );
            gate.add_permits(1);
            for _ in 0..500 {
                if audit.recorded().len() > before {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let recorded = audit.recorded();
            assert_eq!(recorded.len(), before + 1, "{method} {uri}");
            assert_eq!(recorded[before].0, entry, "{method} {uri}");
        }
    }

    /// The minted token is returned once, uncached, and never reaches the
    /// audit log; the platform settings save is audited with both values.
    #[tokio::test]
    async fn a_new_token_is_shown_once_and_kept_out_of_the_audit_log() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker not available, skipping Shield token route test");
                return;
            }
            Err(error) => panic!("test database: {error}"),
        };
        let db = test_db.connection_arc();
        sea_orm::ConnectionTrait::execute_unprepared(
            db.as_ref(),
            "INSERT INTO users (id, name, email, created_at, updated_at) VALUES \
             (1, 'Test User', 'user1@example.test', now(), now()); \
             INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch, \
             preset, created_at, updated_at, slug) VALUES \
             (5, 'shield-routes', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), 'shield-routes'); \
             INSERT INTO environments (id, project_id, name, slug, subdomain, host, upstreams, \
             created_at, updated_at) VALUES \
             (9, 5, 'production', 'production', 'shield-routes-prod', '', '[]', now(), now())",
        )
        .await
        .expect("seed project and environment");
        let audit = Arc::new(RecordingAudit::default());
        let admin = AuthContext::new_session(user(), Role::Admin);
        let outcome = send(
            app(db.clone(), Some(admin.clone()), None, audit.clone()),
            request("POST", &format!("{ENV}/tokens")),
        )
        .await;
        assert_eq!(outcome.0, StatusCode::CREATED, "body: {}", outcome.2);
        assert_eq!(outcome.1[header::CACHE_CONTROL], "no-store");
        let secret = outcome.2["secret"]
            .as_str()
            .expect("secret returned")
            .to_string();
        assert!(secret.starts_with("tst_"), "{secret}");
        assert_eq!(outcome.2["scope"], "environment");
        assert_eq!(outcome.2["name"], "CI");

        let listed = send(
            app(db.clone(), Some(admin.clone()), None, audit.clone()),
            request("GET", &format!("{ENV}/tokens")),
        )
        .await;
        assert_eq!(listed.0, StatusCode::OK, "body: {}", listed.2);
        assert!(!listed.2.to_string().contains(&secret));
        assert_eq!(listed.2[0]["id"], outcome.2["id"]);

        let settings = send(
            app(db.clone(), Some(admin), None, audit.clone()),
            request("PUT", "/settings/shield"),
        )
        .await;
        assert_eq!(settings.0, StatusCode::OK, "body: {}", settings.2);
        assert_eq!(settings.2["share_observations"], false);

        let recorded = audit.recorded();
        assert_eq!(recorded[0].0, "SHIELD_BYPASS_TOKEN_CREATED");
        assert!(recorded
            .iter()
            .all(|(_, payload)| !payload.contains(&secret)));
        assert_eq!(recorded[1].0, "SHIELD_SETTINGS_UPDATED");
        assert!(
            recorded[1]
                .1
                .contains(r#""previous":{"share_observations":true,"auto_ban":{"enabled":false"#),
            "{}",
            recorded[1].1
        );
    }
}
