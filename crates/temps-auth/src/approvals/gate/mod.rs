// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The gate a handler puts in front of an action that can wait for a second
//! person's approval.
//!
//! [`ApprovalGate::require`] asks the sensitive-action authorizer. When the
//! answer is "needs approval", it records the request the handler received
//! and answers 403 `APPROVAL_REQUIRED` with the request's id: the change has
//! not run. When the same request comes back carrying the approval (see
//! [`temps_core::ApprovedChange`]), the gate lets it through once.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, FromRequestParts, OriginalUri, Request};
use axum::http::{request::Parts, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::de::DeserializeOwned;
use temps_authz::second_person::{
    approval_unheld_problem, authorization_failed_problem, denied_problem,
    sensitive_action_principal_or_unattended, session_required_problem,
    verification_required_problem,
};
use temps_core::problemdetails::Problem;
use temps_core::{
    ApprovalDetail, ApprovedChange, AuditLogger, ChangeApprovalError, ChangeApprovals,
    ChangeRequestTicket, ChangeRequester, Clearance, NewChangeRequest, ReplayableRequest,
    RequestMetadata, SensitiveAction, SensitiveActionAuthorizer, SensitiveActionDecision,
    SensitiveActionPrincipal,
};

use super::audit::ApprovalRequestedAudit;
use super::grant::RequesterGrant;

use crate::context::AuthContext;
use crate::permissions::Permission;

/// What a handler tells the approver about the change it was asked to make.
pub struct ApprovalSubmission {
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    /// The permission the handler required of the requester; the approver
    /// must hold it too.
    pub required_permission: Permission,
    /// One sentence naming the change.
    pub summary: String,
    /// What it will do. Names and counts, never secret values.
    pub details: Vec<ApprovalDetail>,
    /// The request as it arrived, to run again on approval.
    pub request: ReplayableRequest,
    /// See [`NewChangeRequest::precondition`]: a fingerprint of the state the
    /// body overwrites, compared again when the approved request runs.
    pub precondition: Option<String>,
}

/// The authorizer and the place approval requests are recorded, as one
/// handler dependency.
#[derive(Clone)]
pub struct ApprovalGate {
    authorizer: Arc<dyn SensitiveActionAuthorizer>,
    approvals: Arc<dyn ChangeApprovals>,
    audit: Arc<dyn AuditLogger>,
}

impl ApprovalGate {
    pub fn new(
        authorizer: Arc<dyn SensitiveActionAuthorizer>,
        approvals: Arc<dyn ChangeApprovals>,
        audit: Arc<dyn AuditLogger>,
    ) -> Self {
        Self {
            authorizer,
            approvals,
            audit,
        }
    }

    /// The same gate asking a different policy.
    pub fn with_authorizer(mut self, authorizer: Arc<dyn SensitiveActionAuthorizer>) -> Self {
        self.authorizer = authorizer;
        self
    }

    /// Build the gate from the registered authorizer, approval service and
    /// audit logger. For a plugin's `configure_routes`, where every plugin
    /// has registered its services.
    pub fn from_context(context: &temps_core::plugin::PluginContext) -> Self {
        Self::new(
            context.require_service::<dyn SensitiveActionAuthorizer>(),
            context.require_service::<dyn ChangeApprovals>(),
            context.require_service::<dyn AuditLogger>(),
        )
    }

    /// Let `action` through, or stop it with the response the caller should
    /// send.
    ///
    /// `approved` is the handler's `Option<Extension<ApprovedChange>>`: set
    /// only when the approvals service is running a stored request. Call this
    /// after the handler's permission checks and before it changes anything;
    /// `submission` is only built when a request has to be recorded.
    ///
    /// The answer is a [`Clearance`], not a go-ahead: both what an approver
    /// read about and whether approvals are off may change before the
    /// handler writes, so the write confirms it in its own transaction
    /// (ADR-136 D5).
    pub async fn require<F>(
        &self,
        auth: &AuthContext,
        metadata: &RequestMetadata,
        approved: Option<&ApprovedChange>,
        action: SensitiveAction,
        submission: F,
    ) -> Result<Clearance, Problem>
    where
        F: FnOnce() -> ApprovalSubmission,
    {
        let action_name = action.as_str();
        let target_user_id = action.target_user_id();
        if let Some(approved) = approved {
            if approved.action() == action_name {
                // Rebuilt only to read the target's state now. A target that
                // has none any more is not the one that was held.
                Clearance::approved(approved)
                    .ensure_current(|| submission().precondition.unwrap_or_default())?;
            }
            return if approved.claim(action_name) {
                Ok(Clearance::approved(approved))
            } else {
                tracing::warn!(
                    request_id = approved.request_id(),
                    approved_action = approved.action(),
                    action = action_name,
                    "An approved change reached a gate it was not approved for"
                );
                Err(temps_core::error_builder::conflict()
                    .title("Approved Change Does Not Match")
                    .detail(format!(
                        "Approval request {} was approved for '{}' and cannot be used for \
                         '{action_name}'",
                        approved.request_id(),
                        approved.action()
                    ))
                    .value("error_code", "APPROVED_CHANGE_MISMATCH")
                    .value("action", action_name)
                    .build())
            };
        }

        let attended = auth.sensitive_action_principal().is_some();
        let principal = sensitive_action_principal_or_unattended(auth);
        match self.authorizer.authorize(&action, &principal).await {
            Ok(SensitiveActionDecision::Allow) => Ok(unasked(&action, &principal)),
            Ok(SensitiveActionDecision::RequireVerification { mfa_setup_required }) => {
                Err(if attended {
                    verification_required_problem(action_name, mfa_setup_required)
                } else {
                    session_required_problem(action_name)
                })
            }
            Ok(SensitiveActionDecision::Deny { reason }) => {
                Err(denied_problem(action_name, &reason))
            }
            Ok(SensitiveActionDecision::RequireApproval)
                if matches!(principal, SensitiveActionPrincipal::DeploymentToken { .. }) =>
            {
                // Temps hands deployment tokens to what it runs: every
                // deployment gets one and a workspace's TEMPS_API_TOKEN is
                // one, so whoever can read that environment may hold it. No
                // person can be bound to what it asks, so nobody could
                // approve it: refuse now rather than record a dead request.
                Err(approval_unheld_problem(
                    action_name,
                    "A deployment token cannot ask for a second person's approval; ask with \
                     an API key or from the console, so the request names who made it.",
                ))
            }
            Ok(SensitiveActionDecision::RequireApproval) => {
                let submission = submission();
                let requester = ChangeRequester::from(&principal);
                let (project_id, environment_id) =
                    (submission.project_id, submission.environment_id);
                let ticket = self
                    .approvals
                    .request_approval(NewChangeRequest {
                        action: action_name,
                        requester,
                        project_id,
                        environment_id,
                        target_user_id,
                        required_permission: submission.required_permission.to_string(),
                        requester_grant: RequesterGrant::of(auth).to_stored(),
                        summary: submission.summary,
                        details: submission.details,
                        request: submission.request,
                        precondition: submission.precondition,
                    })
                    .await
                    .map_err(change_approval_problem)?;
                let audit = ApprovalRequestedAudit {
                    context: temps_core::AuditContext {
                        user_id: auth.user_id(),
                        ip_address: Some(metadata.ip_address.clone()),
                        user_agent: metadata.user_agent.clone(),
                    },
                    request_id: ticket.id,
                    action: action_name.to_string(),
                    requester_kind: requester.kind.as_str().to_string(),
                    project_id,
                    environment_id,
                    summary: ticket.summary.clone(),
                };
                if let Err(error) = self.audit.create_audit_log(&audit).await {
                    tracing::error!(
                        request_id = ticket.id,
                        action = action_name,
                        %error,
                        "Failed to create audit log for an approval request"
                    );
                }
                Err(approval_required_problem(&ticket))
            }
            Err(error) => Err(authorization_failed_problem(action_name, &error)),
        }
    }

    /// The clearance of `action` when the policy lets it through as it
    /// stands. For a handler that has to read something before it can tell
    /// whether a request is the gated change: with a clearance it skips the
    /// read and behaves as it does without the gate; otherwise it goes on to
    /// [`ApprovalGate::require`], which gives the caller the reason.
    pub async fn allows(&self, auth: &AuthContext, action: &SensitiveAction) -> Option<Clearance> {
        let principal = sensitive_action_principal_or_unattended(auth);
        match self.authorizer.authorize(action, &principal).await {
            Ok(SensitiveActionDecision::Allow) => Some(unasked(action, &principal)),
            Ok(_) | Err(_) => None,
        }
    }

    /// The gate for a path that makes a gated change but cannot be held for
    /// approval: an upload, or a change made as one step of a larger one.
    ///
    /// The policy is asked exactly as [`ApprovalGate::require`] asks it. When
    /// it wants a second person the change is refused, and `instead` tells
    /// the caller which request can be held; running it here would skip the
    /// approval.
    pub async fn require_unheld(
        &self,
        auth: &AuthContext,
        action: SensitiveAction,
        instead: &str,
    ) -> Result<Clearance, Problem> {
        let cleared = temps_authz::second_person::require_unheld(
            self.authorizer.as_ref(),
            auth,
            action.clone(),
            instead,
        )
        .await?;
        Ok(
            match unasked(&action, &sensitive_action_principal_or_unattended(auth)) {
                Clearance::Settled => Clearance::Settled,
                Clearance::NotAsked { .. } | Clearance::Approved { .. } => cleared,
            },
        )
    }
}

/// The clearance of an `action` the policy let `principal` take without a
/// second person. Settled when it asks nobody with approvals on either, such
/// as disabling an identity provider, which must work at once in an incident.
fn unasked(action: &SensitiveAction, principal: &SensitiveActionPrincipal) -> Clearance {
    if crate::sensitive_action::may_need_second_person(action, principal) {
        Clearance::NotAsked {
            action: action.as_str(),
        }
    } else {
        Clearance::Settled
    }
}

/// The answer to a request that now waits for a second person. A 403 rather
/// than a 2xx: the change has not run, and a client that only checks for
/// success must not conclude that it did.
pub fn approval_required_problem(ticket: &ChangeRequestTicket) -> Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
        .type_("https://temps.sh/probs/approval-required")
        .title("Approval Required")
        .detail(format!(
            "{} needs a second person's approval. Approval request {} was recorded and runs \
             as soon as someone else approves it; it expires at {}.",
            ticket.summary,
            ticket.id,
            ticket
                .expires_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ))
        .value("error_code", "APPROVAL_REQUIRED")
        .value("action", ticket.action.as_str())
        .value("approval_request_id", ticket.id)
        .value(
            "expires_at",
            ticket
                .expires_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )
        .build()
}

fn change_approval_problem(error: ChangeApprovalError) -> Problem {
    let detail = error.to_string();
    match error {
        ChangeApprovalError::RequestTooLarge { action, .. } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::PAYLOAD_TOO_LARGE)
                .type_("https://temps.sh/probs/approval-request-too-large")
                .title("Request Too Large To Hold For Approval")
                .detail(detail)
                .value("error_code", "APPROVAL_REQUEST_TOO_LARGE")
                .value("action", action)
                .build()
        }
        ChangeApprovalError::TooManyPending { action, .. } => {
            temps_core::error_builder::too_many_requests()
                .title("Too Many Pending Approval Requests")
                .detail(detail)
                .value("error_code", "APPROVAL_REQUESTS_PENDING_LIMIT")
                .value("action", action)
                .build()
        }
        ChangeApprovalError::Storage { action, .. } => {
            tracing::error!(action, error = %detail, "Failed to record an approval request");
            temps_core::error_builder::internal_server_error()
                .title("Approval Request Not Recorded")
                .detail(format!(
                    "'{action}' needs a second person's approval, but the request could not \
                     be recorded, so nothing was changed"
                ))
                .value("error_code", "APPROVAL_REQUEST_FAILED")
                .value("action", action)
                .build()
        }
    }
}

/// Where a request was sent: the method and the path and query the console
/// router saw. Never fails to extract.
#[derive(Debug, Clone)]
pub struct HeldTarget {
    method: Method,
    uri: String,
}

impl HeldTarget {
    fn from_parts(parts: &Parts) -> Self {
        let uri = parts
            .extensions
            .get::<OriginalUri>()
            .map_or(&parts.uri, |original| &original.0);
        Self {
            method: parts.method.clone(),
            uri: uri.path_and_query().map_or_else(
                || uri.path().to_string(),
                |value| value.as_str().to_string(),
            ),
        }
    }

    /// The request to run again, for a handler that takes no body.
    pub fn without_body(self) -> ReplayableRequest {
        self.with_body(Bytes::new())
    }

    pub fn with_body(self, body: Bytes) -> ReplayableRequest {
        ReplayableRequest {
            method: self.method,
            uri: self.uri,
            body,
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for HeldTarget {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self::from_parts(parts))
    }
}

/// A JSON body, exactly as [`axum::Json`] extracts it, together with the
/// request it came in: the bytes a second person approves are the bytes that
/// run.
///
/// It rejects what `Json<T>` rejects, with the same responses.
pub struct HeldJson<T> {
    pub value: T,
    pub request: ReplayableRequest,
}

impl<T, S> FromRequest<S> for HeldJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let (parts, body) = request.into_parts();
        let target = HeldTarget::from_parts(&parts);
        let body = Bytes::from_request(Request::from_parts(parts.clone(), body), state)
            .await
            .map_err(IntoResponse::into_response)?;
        let Json(value) =
            Json::<T>::from_request(Request::from_parts(parts, Body::from(body.clone())), state)
                .await
                .map_err(IntoResponse::into_response)?;
        Ok(Self {
            value,
            request: target.with_body(body),
        })
    }
}

#[cfg(test)]
mod tests;
