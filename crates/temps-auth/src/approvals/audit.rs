// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit events for approval requests and the approval settings.
//!
//! None carries the stored request's body: it can hold secret values. Each
//! names the request by id, the action and the people involved.

use chrono::{DateTime, Utc};
use serde::Serialize;
pub use temps_core::AuditContext;
use temps_core::AuditOperation;

macro_rules! impl_audit_operation {
    ($ty:ty, $op:literal) => {
        impl AuditOperation for $ty {
            fn operation_type(&self) -> String {
                $op.to_string()
            }

            fn user_id(&self) -> Option<i32> {
                // A deployment token has no account; its context carries 0.
                (self.context.user_id != 0).then_some(self.context.user_id)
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
    };
}

/// A gated change was held for a second person instead of running.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalRequestedAudit {
    pub context: AuditContext,
    pub request_id: i32,
    pub action: String,
    pub requester_kind: String,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub summary: String,
}

/// A second person approved a request, and how the stored request ended.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalGrantedAudit {
    pub context: AuditContext,
    pub request_id: i32,
    pub action: String,
    pub requested_by: Option<i32>,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    /// `executed`, `failed`, or `interrupted` when it is not known whether the
    /// change took effect.
    pub outcome: String,
    pub result_status: Option<i32>,
    /// When it was approved; the event itself may be written later.
    pub decided_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApprovalRejectedAudit {
    pub context: AuditContext,
    pub request_id: i32,
    pub action: String,
    pub requested_by: Option<i32>,
    pub note: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApprovalCancelledAudit {
    pub context: AuditContext,
    pub request_id: i32,
    pub action: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApprovalSettingsUpdatedAudit {
    pub context: AuditContext,
    pub old_enabled: bool,
    pub new_enabled: bool,
    pub old_approver_mfa_min_age_hours: i32,
    pub new_approver_mfa_min_age_hours: i32,
    pub old_request_ttl_hours: i32,
    pub new_request_ttl_hours: i32,
}

impl_audit_operation!(ApprovalRequestedAudit, "APPROVAL_REQUESTED");
impl_audit_operation!(ApprovalGrantedAudit, "APPROVAL_GRANTED");
impl_audit_operation!(ApprovalRejectedAudit, "APPROVAL_REJECTED");
impl_audit_operation!(ApprovalCancelledAudit, "APPROVAL_CANCELLED");
impl_audit_operation!(ApprovalSettingsUpdatedAudit, "APPROVAL_SETTINGS_UPDATED");
