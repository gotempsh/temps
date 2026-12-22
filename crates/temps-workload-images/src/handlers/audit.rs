// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit events for the image policy. Both record the old and the new value:
//! loosening what may run on a server must leave a trace.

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
pub struct ServerImagePolicyUpdatedAudit {
    pub context: AuditContext,
    pub old_require_digest: bool,
    pub new_require_digest: bool,
    pub revision: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentImagePolicyUpdatedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub old_require_digest: bool,
    pub new_require_digest: bool,
    pub revision: i32,
}

impl_audit_operation!(ServerImagePolicyUpdatedAudit, "SERVER_IMAGE_POLICY_UPDATED");
impl_audit_operation!(
    EnvironmentImagePolicyUpdatedAudit,
    "ENVIRONMENT_IMAGE_POLICY_UPDATED"
);
