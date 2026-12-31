// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The audit event of a role taken away, on its own or by a replacement.

use temps_core::AuditContext;
use temps_entities::users;
use tracing::error;

use crate::audit::RoleRemovedAudit;
use crate::state::AuthState;

/// Record that `user` lost `role`. A failed audit write is logged; the role
/// is gone either way.
pub(super) async fn role_removed(
    app_state: &AuthState,
    context: AuditContext,
    user: &users::Model,
    role: String,
) {
    let audit = RoleRemovedAudit {
        context,
        target_user_id: user.id,
        role,
        username: user.name.clone(),
        source: None,
        provider_name: None,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }
}
