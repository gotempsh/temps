// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit records of node enrollment tokens. A token lets a machine join the
//! cluster, so who minted or revoked it is recorded; the token and its hash
//! never are.

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation, UtcDateTime};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct EnrollmentTokenMintedAudit {
    pub(crate) context: AuditContext,
    pub(crate) token_id: i32,
    pub(crate) max_uses: i32,
    pub(crate) expires_at: UtcDateTime,
    /// `None`: the token enrolls a node of any name.
    pub(crate) bound_node_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct EnrollmentTokenRevokedAudit {
    pub(crate) context: AuditContext,
    pub(crate) token_id: i32,
    /// Nodes the token had enrolled before it was revoked.
    pub(crate) used_count: i32,
    pub(crate) max_uses: i32,
    pub(crate) expires_at: UtcDateTime,
    pub(crate) bound_node_name: Option<String>,
}

impl AuditOperation for EnrollmentTokenMintedAudit {
    fn operation_type(&self) -> String {
        "NODE_ENROLLMENT_TOKEN_MINTED".to_string()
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

impl AuditOperation for EnrollmentTokenRevokedAudit {
    fn operation_type(&self) -> String {
        "NODE_ENROLLMENT_TOKEN_REVOKED".to_string()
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
