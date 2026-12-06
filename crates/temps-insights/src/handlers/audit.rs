// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit events for insights writes.
//!
//! A person deletion exists to erase someone, so its audit record carries the
//! SHA-256 of the user id, never the id itself.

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
    };
}

#[derive(Debug, Clone, Serialize)]
pub struct PersonVisitorUnlinkedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub visitor_id: i32,
    /// SHA-256 of the user id the visitor carried before, if any.
    pub previous_user_id_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PersonDeletionRequestedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub deletion_id: i32,
    /// `user_id` or `visitor`.
    pub subject_kind: String,
    pub user_id_sha256: Option<String>,
    pub visitors_requested: i32,
}

impl_audit_operation!(PersonVisitorUnlinkedAudit, "ANALYTICS_PERSON_UNLINKED");
impl_audit_operation!(
    PersonDeletionRequestedAudit,
    "ANALYTICS_PERSON_DELETION_REQUESTED"
);

/// An experiment write by a user. `operation` is `EXPERIMENT_CREATED`,
/// `EXPERIMENT_UPDATED`, `EXPERIMENT_STARTED`, `EXPERIMENT_STOPPED` or
/// `EXPERIMENT_DELETED`; `detail` says what changed.
#[derive(Debug, Clone, Serialize)]
pub struct ExperimentAudit {
    pub operation: &'static str,
    pub context: AuditContext,
    pub project_id: i32,
    pub experiment_id: i32,
    pub flag_key: String,
    pub name: String,
    pub status: String,
    pub detail: Option<String>,
}

impl AuditOperation for ExperimentAudit {
    fn operation_type(&self) -> String {
        self.operation.to_string()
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

/// `SAVED_INSIGHT_CREATED`, `SAVED_INSIGHT_UPDATED` or
/// `SAVED_INSIGHT_DELETED`.
#[derive(Debug, Clone, Serialize)]
pub struct SavedInsightAudit {
    pub operation: &'static str,
    pub context: AuditContext,
    pub project_id: i32,
    pub saved_insight_id: i32,
    pub name: String,
    pub kind: &'static str,
}

impl AuditOperation for SavedInsightAudit {
    fn operation_type(&self) -> String {
        self.operation.to_string()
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

#[derive(Debug, Clone, Serialize)]
pub struct ExperimentSafetySettingsUpdatedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub before: crate::experiments::ExperimentSafetySettings,
    pub after: crate::experiments::ExperimentSafetySettings,
}

impl_audit_operation!(
    ExperimentSafetySettingsUpdatedAudit,
    "EXPERIMENT_SAFETY_SETTINGS_UPDATED"
);
