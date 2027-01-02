// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may change an environment's public hostnames, and the record of it.

use super::audit::EnvironmentDomainChangedAudit;
use super::types::AppState;
use std::sync::Arc;
use temps_auth::Permission;
use temps_core::problemdetails::{PermissionDenialKind, Problem};
use temps_core::{AuditContext, RequestMetadata};
use tracing::error;

/// The project role must include `domains:write`, as it must include a
/// permission above deployer for a project's custom domains: a deployer
/// changes environments, not where the project is reached.
///
/// It narrows the role alone. Whether the account, key or token may do this is
/// the route's own permission guard, which asks for `environments:write`, or
/// `environments:delete` to remove a hostname, so a credential without `domains:write` keeps working where no role restricts it.
/// Like `project_permission_guard!`, it leaves instance administrators and
/// deployment tokens alone, and a failed lookup denies.
pub(super) async fn require_domain_role(
    checker: Option<&Arc<dyn temps_core::ProjectAccessChecker>>,
    auth: &temps_auth::AuthContext,
    project_id: i32,
) -> Result<(), Problem> {
    let (Some(checker), Some(user_id)) = (checker, auth.user_id_opt()) else {
        return Ok(());
    };
    if auth.is_deployment_token() || auth.bypasses_project_membership() {
        return Ok(());
    }
    let required = Permission::DomainsWrite.to_string();
    match checker
        .effective_project_permissions(user_id, project_id)
        .await
    {
        // No role on this project: the route's own guard checked membership.
        Ok(None) => Ok(()),
        Ok(Some(permissions)) if permissions.contains(&required) => Ok(()),
        Ok(Some(_)) => Err(temps_core::error_builder::forbidden()
            .type_("https://temps.sh/probs/project-permission-denied")
            .title("Project Permission Denied")
            .detail(format!(
                "Your role on project {project_id} does not include the {required} permission, \
                 which changing an environment's public hostnames requires"
            ))
            .value("required_permission", required.clone())
            .permission_denial(PermissionDenialKind::ProjectPermission, Some(required))
            .build()),
        Err(cause) => {
            error!(
                project_id,
                user_id,
                error = %cause,
                "Could not resolve project permissions for a hostname change; denying"
            );
            Err(temps_core::error_builder::internal_server_error()
                .title("Project Permission Check Failed")
                .detail(format!(
                    "Could not verify your role on project {project_id}; please try again"
                ))
                .build())
        }
    }
}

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
            "Failed to create audit log for {operation} on domain {} of environment {}: {e}",
            domain.id, domain.environment_id
        );
    }
}
