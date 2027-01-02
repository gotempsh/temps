// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP handlers for approval requests and the approval settings.

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use temps_core::ai_tool_call::{require_human_caller, AiToolCall};
use temps_core::problemdetails::Problem;
use temps_core::{ApprovalDetail, ApprovedChange, RequestMetadata, SensitiveAction};
use tracing::error;
use utoipa::OpenApi;

use super::audit::{ApprovalCancelledAudit, ApprovalSettingsUpdatedAudit, AuditContext};
use super::error::ApprovalError;
use super::gate::{ApprovalSubmission, HeldJson};
use super::service::{interactive_session, ApprovalViewer};
use super::settings::ApprovalSettings;
use super::types::*;
use crate::context::AuthContext;
use crate::permissions::Permission;
use crate::{permission_guard, RequireAuth};
use temps_authz::second_person::verification_required_problem;

#[derive(OpenApi)]
#[openapi(
    paths(
        get_approvals_status,
        get_approval_settings,
        update_approval_settings,
        list_approval_requests,
        get_approval_request,
        approve_approval_request,
        reject_approval_request,
        cancel_approval_request,
    ),
    components(schemas(
        ApprovalsStatusResponse,
        ApprovalSettingsResponse,
        UpdateApprovalSettingsRequest,
        ApprovalRequestResponse,
        ApprovalRequestListResponse,
        ApprovalRequestStatus,
        ApprovalListStatus,
        ApprovalPersonResponse,
        ApprovalDetailResponse,
        ApprovalRequestFieldResponse,
        IssuedCredentialResponse,
        RejectApprovalRequest,
    )),
    tags((name = "Approvals", description = "Second-person approval of sensitive changes"))
)]
pub struct ApprovalsApiDoc;

pub fn configure_routes() -> Router<Arc<ApprovalsState>> {
    Router::new()
        .route("/approvals/status", get(get_approvals_status))
        .route(
            "/approvals/settings",
            // A save goes on to its audit entry, also when its approval has
            // stopped waiting for it. Approving is not among these: it waits
            // for the change it runs.
            get(get_approval_settings)
                .put(update_approval_settings)
                .layer(axum::middleware::from_fn(
                    temps_core::completed_writes::run_writes_to_completion,
                )),
        )
        .route("/approvals/requests", get(list_approval_requests))
        .route("/approvals/requests/{id}", get(get_approval_request))
        .route(
            "/approvals/requests/{id}/approve",
            post(approve_approval_request),
        )
        .route(
            "/approvals/requests/{id}/reject",
            post(reject_approval_request),
        )
        .route(
            "/approvals/requests/{id}/cancel",
            post(cancel_approval_request),
        )
}

impl From<ApprovalError> for Problem {
    fn from(error: ApprovalError) -> Self {
        use temps_core::error_builder::{
            bad_request, conflict, forbidden, internal_server_error, not_found, ErrorBuilder,
        };
        let detail = error.to_string();
        match error {
            ApprovalError::NotFound { .. } => not_found()
                .title("Approval Request Not Found")
                .detail(detail)
                .build(),
            ApprovalError::NotPending { .. } => conflict()
                .title("Approval Request Already Decided")
                .detail(detail)
                .value("error_code", "APPROVAL_NOT_PENDING")
                .build(),
            ApprovalError::Expired { .. } => conflict()
                .title("Approval Request Expired")
                .detail(detail)
                .value("error_code", "APPROVAL_EXPIRED")
                .build(),
            ApprovalError::ApproverIsRequester { .. } => forbidden()
                .title("A Second Person Must Decide")
                .detail(detail)
                .value("error_code", "APPROVER_IS_REQUESTER")
                .build(),
            // Creating the credential that asked is asking, for this rule.
            ApprovalError::ApproverCreatedCredential { .. } => forbidden()
                .title("A Second Person Must Decide")
                .detail(detail)
                .value("error_code", "APPROVER_IS_REQUESTER")
                .build(),
            ApprovalError::ApproverIsTarget { .. } => forbidden()
                .title("Someone Else Must Approve")
                .detail(detail)
                .value("error_code", "APPROVER_IS_TARGET")
                .build(),
            ApprovalError::ApproverHoldsRequesterPassword { .. } => forbidden()
                .title("Someone Else Must Approve")
                .detail(detail)
                .value("error_code", "APPROVER_HOLDS_REQUESTER_PASSWORD")
                .build(),
            ApprovalError::RequesterHoldsApproverPassword { .. } => forbidden()
                .title("Someone Else Must Approve")
                .detail(detail)
                .value("error_code", "REQUESTER_HOLDS_APPROVER_PASSWORD")
                .build(),
            ApprovalError::ApproverRoleTooRecent { eligible_at, .. } => forbidden()
                .title("Became An Administrator Too Recently")
                .detail(detail)
                .value("error_code", "APPROVER_ROLE_TOO_RECENT")
                .value(
                    "eligible_at",
                    eligible_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                )
                .build(),
            ApprovalError::RequesterLostPermission { .. }
            | ApprovalError::RequesterAllowedLess { .. } => conflict()
                .title("Requester No Longer Has Permission")
                .detail(detail)
                .value("error_code", "APPROVAL_REQUESTER_LOST_PERMISSION")
                .build(),
            ApprovalError::ProjectAccessCheck { request_id, .. } => {
                error!(request_id, error = %detail, "Requester's project access could not be checked");
                internal_server_error()
                    .title("Project Access Check Failed")
                    .detail(format!(
                        "Could not check whether the requester of approval request \
                         {request_id} still reaches its project; try again"
                    ))
                    .build()
            }
            ApprovalError::SessionRequired { .. } => forbidden()
                .title("Browser Session Required")
                .detail(detail)
                .value("error_code", "APPROVAL_SESSION_REQUIRED")
                .build(),
            ApprovalError::ApproverMfaNotEnrolled { .. } => forbidden()
                .title("Second Factor Required To Approve")
                .detail(detail)
                .value("error_code", "APPROVER_MFA_REQUIRED")
                .value("mfa_setup_required", true)
                .build(),
            ApprovalError::ApproverMfaTooRecent { eligible_at, .. } => forbidden()
                .title("Second Factor Enrolled Too Recently")
                .detail(detail)
                .value("error_code", "APPROVER_MFA_TOO_RECENT")
                .value(
                    "eligible_at",
                    eligible_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                )
                .build(),
            ApprovalError::ApproverMfaEnrollmentUnknown { .. } => forbidden()
                .title("Second Factor Enrolment Unknown")
                .detail(detail)
                .value("error_code", "APPROVER_MFA_ENROLLMENT_UNKNOWN")
                .build(),
            // The same response as every other step-up, so the console's
            // verification dialog handles it and retries.
            ApprovalError::StepUpRequired { .. } => {
                verification_required_problem("approve_change_request", false)
            }
            ApprovalError::MissingPermission { .. } => forbidden()
                .title("Insufficient Permissions To Approve")
                .detail(detail)
                .value("error_code", "APPROVER_PERMISSION_REQUIRED")
                .build(),
            ApprovalError::RequesterGone { .. } => conflict()
                .title("Requester No Longer Exists")
                .detail(detail)
                .value("error_code", "APPROVAL_REQUESTER_GONE")
                .build(),
            ApprovalError::UnattributedCredential { .. } => conflict()
                .title("No Person Stands Behind This Request")
                .detail(detail)
                .value("error_code", "APPROVAL_REQUESTER_UNATTRIBUTED")
                .build(),
            ApprovalError::NotRequester { .. } => forbidden()
                .title("Only The Requester Can Cancel")
                .detail(detail)
                .value("error_code", "APPROVAL_NOT_REQUESTER")
                .build(),
            ApprovalError::NoteTooLong { .. } => {
                bad_request().title("Note Too Long").detail(detail).build()
            }
            ApprovalError::ReplayUnavailable { .. } => {
                ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
                    .title("Approvals Not Ready")
                    .detail(detail)
                    .build()
            }
            ApprovalError::InvalidSettings { .. } => bad_request()
                .title("Invalid Approval Settings")
                .detail(detail)
                .build(),
            ApprovalError::SettingsChanged { .. } => conflict()
                .title("Approval Settings Changed")
                .detail(detail)
                .value("error_code", "APPROVAL_SETTINGS_CHANGED")
                .build(),
            ApprovalError::Clearance(refused) => refused.into(),
            ApprovalError::NoEligibleApprover { .. } => conflict()
                .title("Nobody Could Approve")
                .detail(detail)
                .value("error_code", "APPROVALS_NO_ELIGIBLE_APPROVER")
                .build(),
            ApprovalError::Encryption { request_id, .. } => {
                error!(request_id, error = %detail, "Approval request could not be read");
                internal_server_error()
                    .title("Approval Request Unreadable")
                    .detail(format!(
                        "The stored request of approval request {request_id} could not be read"
                    ))
                    .build()
            }
            ApprovalError::Database(source) => {
                error!(error = %source, "Database error while handling approvals");
                internal_server_error()
                    .title("Database Error")
                    .detail("A database error occurred while handling approvals")
                    .build()
            }
        }
    }
}

fn audit_context(auth: &AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

/// Run a decision on its own task and wait for it. Approving runs the stored
/// request and then records the outcome and the audit entry; a client that
/// disconnects must not stop that between steps.
async fn run_to_completion<T, F>(
    operation: &'static str,
    request_id: i32,
    work: F,
) -> Result<T, Problem>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, Problem>> + Send + 'static,
{
    match tokio::spawn(temps_core::saves::note_for_caller(work)).await {
        Ok(result) => result,
        Err(join_error) => {
            error!(request_id, operation, %join_error, "Approval task did not finish");
            Err(temps_core::error_builder::internal_server_error()
                .title("Approval Did Not Complete")
                .detail(format!(
                    "The {operation} of approval request {request_id} stopped unexpectedly; \
                     reload the request to see its state"
                ))
                .build())
        }
    }
}

/// Whether approvals are on, and what waits for the caller
#[utoipa::path(
    tag = "Approvals",
    get,
    path = "/approvals/status",
    responses(
        (status = 200, description = "Whether approvals are on and what is waiting", body = ApprovalsStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_approvals_status(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApprovalsState>>,
) -> Result<Json<ApprovalsStatusResponse>, Problem> {
    permission_guard!(auth, ApprovalsRead);
    let viewer = ApprovalViewer::from_auth(&auth);
    let settings = state.settings.get().await?;
    let counts = state.approvals.counts(viewer).await?;
    Ok(Json(ApprovalsStatusResponse {
        configured: settings.enabled,
        reason: (!settings.enabled).then(|| "Second-person approvals are turned off".to_string()),
        setup_path: (!settings.enabled).then(|| APPROVALS_SETUP_PATH.to_string()),
        can_decide: viewer.can_decide,
        awaiting_my_decision: counts.awaiting_my_decision,
        my_pending: counts.my_pending,
    }))
}

/// Get the approval settings
#[utoipa::path(
    tag = "Approvals",
    get,
    path = "/approvals/settings",
    responses(
        (status = 200, description = "The approval settings", body = ApprovalSettingsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_approval_settings(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApprovalsState>>,
) -> Result<Json<ApprovalSettingsResponse>, Problem> {
    permission_guard!(auth, ApprovalsRead);
    let settings = state.settings.get().await?;
    let others = state
        .settings
        .other_eligible_approvers(auth.user_id(), settings)
        .await?;
    Ok(Json(ApprovalSettingsResponse::new(
        settings,
        auth.has_permission(&Permission::ApprovalsWrite),
        others,
    )))
}

/// Change the approval settings
///
/// A save that leaves approvals on needs another administrator who could
/// approve under it: their second factor and their administrator role are at
/// least `approver_mfa_min_age_hours` old, and neither was ever shown the
/// other's password by an approved reset. While approvals are on, any change
/// here, turning them off included, is itself held for a second person's
/// approval.
#[utoipa::path(
    tag = "Approvals",
    put,
    path = "/approvals/settings",
    request_body = UpdateApprovalSettingsRequest,
    responses(
        (status = 200, description = "Settings saved", body = ApprovalSettingsResponse),
        (status = 400, description = "A value is out of range"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or `APPROVAL_REQUIRED`: approvals are on, so the change was recorded and waits for a second person"),
        (status = 409, description = "Approvals cannot be on under these settings: no other administrator could approve for the caller, by the age of their second factor and role or because one of the two was shown the other's password (`APPROVALS_NO_ELIGIBLE_APPROVER`); or the settings changed after this save was checked (`APPROVAL_SETTINGS_CHANGED`), or an approved change no longer matches them (`APPROVED_CHANGE_STALE`); nothing was saved"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_approval_settings(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApprovalsState>>,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
    approved: Option<Extension<ApprovedChange>>,
    HeldJson {
        value: request,
        request: held,
    }: HeldJson<UpdateApprovalSettingsRequest>,
) -> Result<Json<ApprovalSettingsResponse>, Problem> {
    permission_guard!(auth, ApprovalsWrite);
    require_human_caller(ai_call.as_ref().map(|e| &e.0), "update_approval_settings")?;
    let wanted = ApprovalSettings::from(request);
    wanted.validate()?;
    let current = state.settings.get().await?;

    // An approved request always meets the gate, even once approvals are off
    // or the settings already match: the gate claims the approval, and its
    // precondition refuses a request held against other settings than these
    // (one held while approvals were on would otherwise turn them back on).
    // `update` compares more than the clearance does: under the settings lock,
    // that they are still the ones this was decided from.
    let clearance = if approved.is_some() || (current.enabled && wanted != current) {
        state
            .gate
            .require(
                &auth,
                &metadata,
                approved.as_deref(),
                SensitiveAction::ChangeApprovalSettings,
                || ApprovalSubmission {
                    project_id: None,
                    environment_id: None,
                    required_permission: Permission::ApprovalsWrite,
                    summary: if wanted.enabled {
                        "Changing the approval settings".to_string()
                    } else {
                        "Turning second-person approvals off".to_string()
                    },
                    details: vec![
                        ApprovalDetail::new("Approvals", if wanted.enabled { "On" } else { "Off" }),
                        ApprovalDetail::new(
                            "An approver needs their second factor and administrator role for",
                            format!(
                                "{} hours (now {})",
                                wanted.approver_mfa_min_age_hours,
                                current.approver_mfa_min_age_hours
                            ),
                        ),
                        ApprovalDetail::new(
                            "Requests expire after",
                            format!(
                                "{} hours (now {})",
                                wanted.request_ttl_hours, current.request_ttl_hours
                            ),
                        ),
                    ],
                    // The request sets every field: approved against other
                    // settings than the current ones, it would undo a change.
                    precondition: Some(temps_core::state_fingerprint(&(
                        current.enabled,
                        current.approver_mfa_min_age_hours,
                        current.request_ttl_hours,
                    ))),
                    request: held,
                },
            )
            .await?
    } else {
        temps_core::Clearance::Settled
    };

    // A replay runs as the approver; somebody else has to be able to approve
    // what the person who asked asks for next.
    let requester_id = approved
        .as_deref()
        .and_then(|approved| approved.requested_by())
        .unwrap_or_else(|| auth.user_id());
    let change = state
        .settings
        .update(auth.user_id(), requester_id, current, wanted, &clearance)
        .await?;
    let audit = ApprovalSettingsUpdatedAudit {
        context: audit_context(&auth, &metadata),
        old_enabled: change.previous.enabled,
        new_enabled: change.current.enabled,
        old_approver_mfa_min_age_hours: change.previous.approver_mfa_min_age_hours,
        new_approver_mfa_min_age_hours: change.current.approver_mfa_min_age_hours,
        old_request_ttl_hours: change.previous.request_ttl_hours,
        new_request_ttl_hours: change.current.request_ttl_hours,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for approval settings update: {}",
            e
        );
    }
    let others = state
        .settings
        .other_eligible_approvers(auth.user_id(), change.current)
        .await?;
    Ok(Json(ApprovalSettingsResponse::new(
        change.current,
        true,
        others,
    )))
}

/// List approval requests
///
/// Someone who can decide requests sees all of them; everyone else sees
/// their own. An API key bound to a project sees the ones it made itself.
#[utoipa::path(
    tag = "Approvals",
    get,
    path = "/approvals/requests",
    params(ListApprovalRequestsQuery),
    responses(
        (status = 200, description = "A page of approval requests, newest first", body = ApprovalRequestListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_approval_requests(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApprovalsState>>,
    Query(query): Query<ListApprovalRequestsQuery>,
) -> Result<Json<ApprovalRequestListResponse>, Problem> {
    permission_guard!(auth, ApprovalsRead);
    let viewer = ApprovalViewer::from_auth(&auth);
    let page = state
        .approvals
        .list(
            viewer,
            query.status.unwrap_or_default().into(),
            query.project_id,
            query.page,
            query.page_size,
        )
        .await?;
    Ok(Json(ApprovalRequestListResponse::new(page, viewer)))
}

/// Get an approval request
///
/// Someone who can decide it and reads it in a browser session also gets
/// `request_fields`: everything the held request sets, with the values of
/// secrets hidden. An API key never does, whatever its permissions.
#[utoipa::path(
    tag = "Approvals",
    get,
    path = "/approvals/requests/{id}",
    params(("id" = i32, Path, description = "Approval request ID")),
    responses(
        (status = 200, description = "The approval request", body = ApprovalRequestResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such request, or not one the caller may see"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_approval_request(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApprovalsState>>,
    ai_call: Option<Extension<AiToolCall>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApprovalsRead);
    let viewer = ApprovalViewer::from_auth(&auth);
    // What the encrypted request sets is for the eyes of the person deciding
    // it. A key or a plugin's call decides nothing, and the assistant, which
    // reads as the person it works for, answers to a model provider.
    let view = if ai_call.is_none() && interactive_session(&auth).is_some() {
        state.approvals.get(id, viewer).await?
    } else {
        state.approvals.get_undisclosed(id, viewer).await?
    };
    // For someone who can decide it, the answer shows what the encrypted
    // request sets.
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(ApprovalRequestResponse::new(view, viewer)),
    ))
}

/// Approve a request and run it
///
/// The approver is never the requester, signs in with a browser session,
/// holds the permission the change itself needs, and has verified a second
/// factor that was enrolled in Temps long enough ago. The stored request then
/// runs unchanged; the answer carries its outcome (`executed` or `failed`).
///
/// When the change made a credential, such as the temporary password of a
/// password reset, `issued_credential` holds it: once, in this answer only,
/// for the approver to pass on. It is not stored.
#[utoipa::path(
    tag = "Approvals",
    post,
    path = "/approvals/requests/{id}/approve",
    params(("id" = i32, Path, description = "Approval request ID")),
    responses(
        (status = 200, description = "Approved; `status` is `executed`, or `failed` with `error`", body = ApprovalRequestResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller cannot approve this request: they asked for it, are not on a browser session, lack a permission, are the account it changes, hold a password they reset for the requester, or their second factor or administrator role is missing or too recent"),
        (status = 404, description = "Approval request not found"),
        (status = 409, description = "The request was already decided, expired, or its requester no longer exists or no longer holds the permission it needs"),
        (status = 428, description = "Verify the second factor in this session, then retry"),
        (status = 503, description = "The server is still starting; retry shortly"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn approve_approval_request(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApprovalsState>>,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApprovalsWrite);
    // The assistant works with the session of the person it helps, so the
    // approver rules see that person: only this tells the two apart.
    require_human_caller(ai_call.as_ref().map(|e| &e.0), "approve_approval_request")?;
    let viewer = ApprovalViewer::from_auth(&auth);
    let context = audit_context(&auth, &metadata);
    let view = run_to_completion("approval", id, async move {
        let view = state.approvals.approve(id, &auth).await?;
        state
            .approvals
            .audit_decision(state.audit_service.as_ref(), context, &view.request)
            .await;
        Ok(view)
    })
    .await?;
    // The answer may carry a credential the change just made.
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(ApprovalRequestResponse::new(view, viewer)),
    ))
}

/// Reject a request
#[utoipa::path(
    tag = "Approvals",
    post,
    path = "/approvals/requests/{id}/reject",
    params(("id" = i32, Path, description = "Approval request ID")),
    request_body = RejectApprovalRequest,
    responses(
        (status = 200, description = "Rejected; nothing ran", body = ApprovalRequestResponse),
        (status = 400, description = "The note is too long"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller asked for this request, or is not on a browser session"),
        (status = 404, description = "Approval request not found"),
        (status = 409, description = "The request was already decided or expired"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn reject_approval_request(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApprovalsState>>,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
    Path(id): Path<i32>,
    Json(request): Json<RejectApprovalRequest>,
) -> Result<Json<ApprovalRequestResponse>, Problem> {
    permission_guard!(auth, ApprovalsWrite);
    require_human_caller(ai_call.as_ref().map(|e| &e.0), "reject_approval_request")?;
    let viewer = ApprovalViewer::from_auth(&auth);
    let view = state.approvals.reject(id, &auth, request.note).await?;
    state
        .approvals
        .audit_decision(
            state.audit_service.as_ref(),
            audit_context(&auth, &metadata),
            &view.request,
        )
        .await;
    Ok(Json(ApprovalRequestResponse::new(view, viewer)))
}

/// Withdraw your own request
///
/// An API key bound to a project can withdraw only what it asked for itself.
#[utoipa::path(
    tag = "Approvals",
    post,
    path = "/approvals/requests/{id}/cancel",
    params(("id" = i32, Path, description = "Approval request ID")),
    responses(
        (status = 200, description = "Cancelled; nothing ran", body = ApprovalRequestResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Only the account that asked can cancel"),
        (status = 404, description = "Approval request not found"),
        (status = 409, description = "The request was already decided"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn cancel_approval_request(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApprovalsState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
) -> Result<Json<ApprovalRequestResponse>, Problem> {
    permission_guard!(auth, ApprovalsRead);
    let viewer = ApprovalViewer::from_auth(&auth);
    let view = state.approvals.cancel(id, &auth).await?;
    let audit = ApprovalCancelledAudit {
        context: audit_context(&auth, &metadata),
        request_id: id,
        action: view.request.action.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            request_id = id,
            "Failed to create audit log for approval cancellation: {}", e
        );
    }
    Ok(Json(ApprovalRequestResponse::new(view, viewer)))
}

#[cfg(test)]
mod tests;
