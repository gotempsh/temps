// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The record of a change to an environment's public hostnames.
//!
//! Its routes ask for `domains:write` in the project role as well
//! (`role_also`): a deployer changes environments, not where the project is
//! reached, and a project's custom domains refuse them too.

use super::audit::EnvironmentDomainChangedAudit;
use super::types::AppState;
use temps_core::{AuditContext, RequestMetadata};
use tracing::error;

/// Audit failures are logged and never fail the change that already committed.
pub(super) async fn record_domain_change(
    state: &AppState,
    auth: &temps_auth::AuthContext,
    metadata: RequestMetadata,
    operation: &'static str,
    project_id: i32,
    domain: &temps_entities::environment_domains::Model,
) {
    let audit = EnvironmentDomainChangedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address),
            user_agent: metadata.user_agent,
        },
        operation,
        project_id,
        environment_id: domain.environment_id,
        domain_id: domain.id,
        domain: domain.domain.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            project_id,
            environment_id = domain.environment_id,
            domain_id = domain.id,
            operation,
            error = %e,
            "Failed to create audit log for a change of an environment's domains"
        );
    }
}
