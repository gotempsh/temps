// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Why an approval request could not be recorded, decided or run.

use chrono::{DateTime, Utc};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ApprovalError {
    #[error("Approval request {request_id} was not found")]
    NotFound { request_id: i32 },

    #[error("Approval request {request_id} is {status}; only a pending request can be decided")]
    NotPending { request_id: i32, status: String },

    #[error("Approval request {request_id} expired at {expired_at} and can no longer be approved")]
    Expired {
        request_id: i32,
        expired_at: DateTime<Utc>,
    },

    #[error(
        "User {user_id} asked for approval request {request_id} and cannot decide it; \
         a different person has to"
    )]
    ApproverIsRequester { request_id: i32, user_id: i32 },

    #[error(
        "Approval request {request_id} can only be decided from a signed-in browser session; \
         API keys, CLI tokens and deployment tokens can ask for approval but never give it"
    )]
    SessionRequired { request_id: i32 },

    #[error(
        "User {user_id} has no second factor enrolled in Temps and cannot approve request \
         {request_id}; enrol one in account settings first"
    )]
    ApproverMfaNotEnrolled { request_id: i32, user_id: i32 },

    #[error(
        "User {user_id} enrolled their second factor too recently to approve request \
         {request_id}; they can approve from {eligible_at}"
    )]
    ApproverMfaTooRecent {
        request_id: i32,
        user_id: i32,
        eligible_at: DateTime<Utc>,
    },

    #[error(
        "No enrolment time is recorded for user {user_id}'s second factor, so they cannot \
         approve request {request_id}; re-enrol the second factor"
    )]
    ApproverMfaEnrollmentUnknown { request_id: i32, user_id: i32 },

    #[error(
        "Approving request {request_id} requires user {user_id} to verify their second factor \
         in this session first"
    )]
    StepUpRequired { request_id: i32, user_id: i32 },

    #[error("Permission '{permission}' is required to approve request {request_id}")]
    MissingPermission { request_id: i32, permission: String },

    #[error(
        "The account or credential that asked for approval request {request_id} no longer \
         exists or was revoked, so the request cannot be approved"
    )]
    RequesterGone { request_id: i32 },

    #[error(
        "User {user_id} created the credential that asked for approval request {request_id}, \
         so someone else must decide it"
    )]
    ApproverCreatedCredential { request_id: i32, user_id: i32 },

    #[error(
        "Approval request {request_id} changes the account of user {user_id}, so someone else \
         must approve it"
    )]
    ApproverIsTarget { request_id: i32, user_id: i32 },

    #[error(
        "User {user_id} approved a password reset of user {requester_id} (request \
         {reset_request_id}) and was shown the new password, so someone else must approve \
         request {request_id}, which user {requester_id} stands behind; a later reset does not \
         change that"
    )]
    ApproverHoldsRequesterPassword {
        request_id: i32,
        user_id: i32,
        requester_id: i32,
        reset_request_id: i32,
    },

    #[error(
        "User {requester_id}, who stands behind request {request_id}, approved a \
         password reset of user {user_id} (request {reset_request_id}) and was shown the new \
         password, so user {user_id} cannot approve it; someone else must, and a later reset \
         does not change that"
    )]
    RequesterHoldsApproverPassword {
        request_id: i32,
        user_id: i32,
        requester_id: i32,
        reset_request_id: i32,
    },

    #[error(
        "User {user_id} became an administrator too recently to approve request {request_id}; \
         they can approve from {eligible_at}"
    )]
    ApproverRoleTooRecent {
        request_id: i32,
        user_id: i32,
        eligible_at: DateTime<Utc>,
    },

    #[error(
        "User {user_id}, who asked for approval request {request_id}, no longer holds the \
         permission '{permission}' it needs, so it cannot run"
    )]
    RequesterLostPermission {
        request_id: i32,
        user_id: i32,
        permission: String,
    },

    #[error(
        "User {user_id} is allowed less now than when they asked for approval request \
         {request_id}, so it cannot run; if it is still wanted, someone who may make the change \
         must ask again"
    )]
    RequesterAllowedLess { request_id: i32, user_id: i32 },

    #[error(
        "Could not check whether the requester of approval request {request_id} still reaches \
         project {project_id}: {reason}"
    )]
    ProjectAccessCheck {
        request_id: i32,
        project_id: i32,
        reason: String,
    },

    #[error(
        "Approval request {request_id} was asked for by deployment token {token_id}; Temps \
         hands deployment tokens to the deployments and workspaces it runs, so no person \
         stands behind it and it cannot be approved; ask again with an API key or from the \
         console"
    )]
    UnattributedCredential { request_id: i32, token_id: i32 },

    #[error("Only the account that asked for approval request {request_id} can cancel it")]
    NotRequester { request_id: i32 },

    #[error("A note on request {request_id} is {length} characters; the limit is {limit}")]
    NoteTooLong {
        request_id: i32,
        length: usize,
        limit: usize,
    },

    #[error(
        "Approval request {request_id} cannot be run: the approval service is not connected \
         to the API router yet"
    )]
    ReplayUnavailable { request_id: i32 },

    #[error("Approval setting '{field}' is invalid: {reason}")]
    InvalidSettings { field: &'static str, reason: String },

    #[error(
        "These approval settings were not saved: nobody could approve a request from user \
         {user_id}. It takes another administrator who has had both a second factor and the \
         administrator role for {min_age_hours} hours, and neither of the two may ever have been \
         shown the other's password by an approved reset"
    )]
    NoEligibleApprover { user_id: i32, min_age_hours: i32 },

    #[error(
        "The approval settings changed while this save was checked (checked against {checked:?}, \
         now {current:?}); nothing was saved"
    )]
    SettingsChanged {
        checked: super::settings::ApprovalSettings,
        current: super::settings::ApprovalSettings,
    },

    /// The save was approved, and its approval's time is over.
    #[error(transparent)]
    Clearance(#[from] temps_core::ClearanceRefused),

    #[error("Failed to {operation} the stored request of approval request {request_id}: {reason}")]
    Encryption {
        operation: &'static str,
        request_id: i32,
        reason: String,
    },

    #[error("Database error while handling approvals: {0}")]
    Database(#[from] sea_orm::DbErr),
}
