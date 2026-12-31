// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of the approvals API, and its handler state.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_core::AuditLogger;
use utoipa::{IntoParams, ToSchema};

use super::gate::ApprovalGate;
use super::service::{
    ApprovalListFilter, ApprovalPerson, ApprovalRequestPage, ApprovalRequestView, ApprovalService,
    ApprovalViewer,
};
use super::settings::{ApprovalSettings, ApprovalSettingsService};

/// Where the console sends someone to turn approvals on.
pub const APPROVALS_SETUP_PATH: &str = "/settings/approvals/settings";

pub struct ApprovalsState {
    pub approvals: Arc<ApprovalService>,
    pub settings: Arc<ApprovalSettingsService>,
    pub gate: ApprovalGate,
    pub audit_service: Arc<dyn AuditLogger>,
}

/// Lifecycle status of an approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRequestStatus {
    /// Waiting for a second person.
    Pending,
    /// Approved; the stored request is running.
    Executing,
    /// Approved and ran successfully.
    Executed,
    /// Approved, and the stored request failed; `error` says why.
    Failed,
    /// Approved, and it is not known whether the change took effect: the
    /// server stopped while it ran, or it did not answer in time. Check the
    /// target before asking again.
    Interrupted,
    /// An approver said no.
    Rejected,
    /// The requester withdrew it.
    Cancelled,
    /// Nobody decided before it expired.
    Expired,
}

impl ApprovalRequestStatus {
    /// The status stored on a row. A value this build does not know is
    /// reported as `failed` rather than guessed.
    fn from_stored(status: &str, request_id: i32) -> Self {
        match status {
            "pending" => Self::Pending,
            "executing" => Self::Executing,
            "executed" => Self::Executed,
            "failed" => Self::Failed,
            "interrupted" => Self::Interrupted,
            "rejected" => Self::Rejected,
            "cancelled" => Self::Cancelled,
            "expired" => Self::Expired,
            other => {
                tracing::error!(
                    request_id,
                    status = other,
                    "Approval request has an unknown status; reporting it as failed"
                );
                Self::Failed
            }
        }
    }
}

/// Which requests to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalListStatus {
    /// Waiting for a decision (the default).
    #[default]
    Pending,
    /// No longer waiting: executed, failed, interrupted, rejected, cancelled
    /// or expired.
    Decided,
    All,
}

impl From<ApprovalListStatus> for ApprovalListFilter {
    fn from(status: ApprovalListStatus) -> Self {
        match status {
            ApprovalListStatus::Pending => Self::Pending,
            ApprovalListStatus::Decided => Self::Decided,
            ApprovalListStatus::All => Self::All,
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct ListApprovalRequestsQuery {
    /// `pending` (default), `decided` or `all`.
    pub status: Option<ApprovalListStatus>,
    /// Only the requests about this project.
    pub project_id: Option<i32>,
    /// Page number, starting at 1.
    pub page: Option<u64>,
    /// Requests per page: 20 by default, 100 at most.
    pub page_size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ApprovalPersonResponse {
    pub id: i32,
    pub name: String,
    pub email: String,
}

impl From<ApprovalPerson> for ApprovalPersonResponse {
    fn from(person: ApprovalPerson) -> Self {
        Self {
            id: person.id,
            name: person.name,
            email: person.email,
        }
    }
}

/// One line of what a change will do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ApprovalDetailResponse {
    pub label: String,
    pub value: String,
}

/// One field the held request sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ApprovalRequestFieldResponse {
    /// Where it is in the request, such as `services[0].name`.
    pub name: String,
    /// Its whole value, or `***` in place of a secret.
    pub value: String,
    /// Whether the value, or part of it, is hidden because it is a secret.
    pub masked: bool,
}

/// A credential an approved change made, such as a temporary password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct IssuedCredentialResponse {
    /// What it is.
    pub label: String,
    /// The credential, in plain text.
    pub secret: String,
}

/// An approval request. The stored request's body is never returned as it is:
/// `request_fields` lists what it sets, with the secrets hidden.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ApprovalRequestResponse {
    pub id: i32,
    /// Stable name of the gated action, e.g. `create_project`.
    pub action: String,
    pub status: ApprovalRequestStatus,
    /// One sentence naming the change.
    pub summary: String,
    /// What the change will do.
    pub details: Vec<ApprovalDetailResponse>,
    /// Every field the held request sets, whole. Present only when one
    /// request is read in a browser session by someone who can decide it;
    /// values that are secrets are hidden, their names are not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_fields: Option<Vec<ApprovalRequestFieldResponse>>,
    /// How the requester authenticated: `user_session`, `api_key`,
    /// `cli_token`, `deployment_token` or `unattended`.
    pub requester_kind: String,
    /// Who asked. Absent for a credential with no account.
    pub requested_by: Option<ApprovalPersonResponse>,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    /// Permission an approver needs besides `approvals:write`.
    pub required_permission: String,
    /// HTTP method of the request that runs on approval.
    pub request_method: String,
    /// Path of the request that runs on approval.
    pub request_path: String,
    /// Who approved or rejected it.
    pub decided_by: Option<ApprovalPersonResponse>,
    /// The approver's note on a rejection.
    pub decision_note: Option<String>,
    /// HTTP status the request answered with when it ran.
    pub result_status: Option<i32>,
    /// Why the run failed, or why its outcome is not known.
    pub error: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Whether the caller may decide it, which always includes rejecting:
    /// it is pending, they hold `approvals:write`, and they neither asked for
    /// it nor created the credential that did.
    pub can_decide: bool,
    /// Whether the caller may also approve it: `can_decide`, the change is
    /// not to their own account, and the session or credential that asked
    /// still stands (it was not revoked and did not expire, and it is not a
    /// token Temps minted for a workload). A request nobody can approve can
    /// still be rejected. Approving also needs a second factor and a
    /// requester who still holds the permission, checked when they try.
    pub can_approve: bool,
    /// Whether the caller asked for it and can still withdraw it.
    pub can_cancel: bool,
    /// A credential the approved change made. Present once, in the answer to
    /// the approval that ran it; it cannot be read again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issued_credential: Option<IssuedCredentialResponse>,
}

impl ApprovalRequestResponse {
    pub fn new(view: ApprovalRequestView, viewer: ApprovalViewer) -> Self {
        let can_decide = view.can_be_decided_by(viewer, Utc::now());
        // Nobody can approve what a revoked or workload-minted credential
        // asked; it can still be rejected.
        let credential_stands = !view.credential.revoked && !view.credential.unattributed;
        let issued_credential = view
            .issued_credential
            .map(|issued| IssuedCredentialResponse {
                label: issued.label.to_string(),
                secret: issued.secret.into_exposed(),
            });
        let request_fields = view.request_fields.map(|fields| {
            fields
                .into_iter()
                .map(|field| ApprovalRequestFieldResponse {
                    name: field.name,
                    value: field.value,
                    masked: field.masked,
                })
                .collect()
        });
        let row = view.request;
        // A change to one's own account is someone else's to approve.
        let is_target = row.target_user_id.is_some() && row.target_user_id == viewer.user_id;
        let status = ApprovalRequestStatus::from_stored(&row.status, row.id);
        let pending = status == ApprovalRequestStatus::Pending && row.expires_at > Utc::now();
        let is_requester = row.requested_by.is_some() && row.requested_by == viewer.user_id;
        let details = serde_json::from_value::<Vec<ApprovalDetailResponse>>(row.details)
            .unwrap_or_else(|error| {
                tracing::error!(
                    request_id = row.id,
                    %error,
                    "Approval request details are not a list of label and value"
                );
                Vec::new()
            });
        let request_path = row
            .request_uri
            .split('?')
            .next()
            .unwrap_or_default()
            .to_string();
        Self {
            id: row.id,
            action: row.action,
            status,
            summary: row.summary,
            details,
            request_fields,
            requester_kind: row.requester_kind,
            requested_by: view.requester.map(Into::into),
            project_id: row.project_id,
            environment_id: row.environment_id,
            required_permission: row.required_permission,
            request_method: row.request_method,
            request_path,
            decided_by: view.decided_by.map(Into::into),
            decision_note: row.decision_note,
            result_status: row.result_status,
            error: row.error,
            expires_at: row.expires_at,
            created_at: row.created_at,
            decided_at: row.decided_at,
            finished_at: row.finished_at,
            can_decide,
            can_approve: can_decide && credential_stands && !is_target,
            can_cancel: pending && is_requester,
            issued_credential,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ApprovalRequestListResponse {
    pub items: Vec<ApprovalRequestResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
    pub total_pages: u64,
}

impl ApprovalRequestListResponse {
    pub fn new(page: ApprovalRequestPage, viewer: ApprovalViewer) -> Self {
        Self {
            total_pages: page.total.div_ceil(page.page_size.max(1)),
            total: page.total,
            page: page.page,
            page_size: page.page_size,
            items: page
                .items
                .into_iter()
                .map(|view| ApprovalRequestResponse::new(view, viewer))
                .collect(),
        }
    }
}

#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RejectApprovalRequest {
    /// Why, for the requester. Optional, at most 500 characters.
    #[serde(default)]
    pub note: Option<String>,
}

/// Whether approvals are on, and what waits for the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ApprovalsStatusResponse {
    /// Whether second-person approvals are turned on.
    pub configured: bool,
    /// Why not, when they are off.
    pub reason: Option<String>,
    /// Console path of the setting that turns them on.
    pub setup_path: Option<String>,
    /// Whether the caller holds `approvals:write`.
    pub can_decide: bool,
    /// Pending requests from other people the caller could decide.
    pub awaiting_my_decision: u64,
    /// The caller's own pending requests.
    pub my_pending: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct ApprovalSettingsResponse {
    /// Whether the gated actions wait for a second person.
    pub enabled: bool,
    /// Hours an approver must have had their second factor and their
    /// administrator role.
    pub approver_mfa_min_age_hours: i32,
    /// Hours a request waits before it expires.
    pub request_ttl_hours: i32,
    /// Whether the caller may change these settings.
    pub can_edit: bool,
    /// Administrators other than the caller who could approve now: their
    /// second factor and their administrator role are both at least
    /// `approver_mfa_min_age_hours` old. Saving with approvals on needs one,
    /// counted with the age being saved.
    pub other_eligible_approvers: u64,
}

impl ApprovalSettingsResponse {
    pub fn new(settings: ApprovalSettings, can_edit: bool, other_eligible_approvers: u64) -> Self {
        Self {
            enabled: settings.enabled,
            approver_mfa_min_age_hours: settings.approver_mfa_min_age_hours,
            request_ttl_hours: settings.request_ttl_hours,
            can_edit,
            other_eligible_approvers,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateApprovalSettingsRequest {
    pub enabled: bool,
    /// 0 to 8760. 0 lets a newly enrolled second factor approve at once.
    pub approver_mfa_min_age_hours: i32,
    /// 1 to 720.
    pub request_ttl_hours: i32,
}

impl From<UpdateApprovalSettingsRequest> for ApprovalSettings {
    fn from(request: UpdateApprovalSettingsRequest) -> Self {
        Self {
            enabled: request.enabled,
            approver_mfa_min_age_hours: request.approver_mfa_min_age_hours,
            request_ttl_hours: request.request_ttl_hours,
        }
    }
}
