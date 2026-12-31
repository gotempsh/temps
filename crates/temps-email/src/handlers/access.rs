// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The administrator check shared by the email handlers.

use temps_authz::AuthContext;
use temps_core::{error_builder::forbidden, problemdetails::Problem};

use crate::services::DomainAuthority;

/// Refuse `action` to anyone who does not administer the instance.
///
/// Email providers and sender domains belong to the instance, not to a
/// project, so their permissions (which the ordinary user role holds) do not
/// say who may act for the whole installation. This runs after
/// `permission_guard!`, never instead of it. An API key with its own
/// permission list is refused, whoever owns it.
///
/// `action` completes "Only an instance administrator may ...".
pub(super) fn require_instance_admin(auth: &AuthContext, action: &str) -> Result<(), Problem> {
    if auth.is_instance_admin() {
        return Ok(());
    }
    Err(forbidden()
        .title("Insufficient Permissions")
        .detail(format!("Only an instance administrator may {action}"))
        .value("user_role", auth.effective_role.to_string())
        .build())
}

/// The caller's say over a sender domain nobody can check.
pub(super) fn domain_authority(auth: &AuthContext) -> DomainAuthority {
    if auth.is_instance_admin() {
        DomainAuthority::InstanceAdmin
    } else {
        DomainAuthority::Member
    }
}
