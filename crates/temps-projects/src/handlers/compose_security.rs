// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::services::compose_security::ComposeSecurityService;
use axum::{
    extract::{Extension, Path, State},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_auth::{project_permission_guard, project_scope_guard, RequireAuth};
use temps_core::{problemdetails::Problem, AuditLogger, AuditOperation, RequestMetadata};
use temps_entities::compose_security::{ComposeSecurityCheck, ComposeSecurityPolicy};
use temps_presets::compose_security::{ComposeSecurityCheckDefinition, ComposeSecurityCheckExt};
use utoipa::ToSchema;

/// State for the Compose security routes. Kept separate from the projects
/// `AppState` so they depend only on what they use.
pub struct ComposeSecurityAppState {
    pub compose_security_service: Arc<ComposeSecurityService>,
    pub audit_service: Arc<dyn AuditLogger>,
    /// Asked before a policy changes (ADR-136).
    pub approval_gate: temps_auth::ApprovalGate,
    /// Team-based project access; `None` when no plugin provides the check.
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

pub fn configure_compose_security_routes() -> Router<Arc<ComposeSecurityAppState>> {
    Router::new()
        .route(
            "/projects/{id}/compose-security",
            get(get_compose_security).put(update_compose_security),
        )
        // The policy is saved before its audit record is written. A console
        // that disconnects in between must not leave a changed policy without
        // the record, which is also what notifies administrators.
        .layer(axum::middleware::from_fn(
            temps_core::completed_writes::run_writes_to_completion,
        ))
}

#[derive(Serialize, ToSchema)]
pub struct ComposeSecurityResponse {
    pub policy: ComposeSecurityPolicy,
    pub checks: Vec<ComposeSecurityCheckDefinition>,
    pub can_edit: bool,
    pub legacy_migration_pending: bool,
    /// Checks this server's host policy file pins. An exception for one of
    /// them cannot be saved, by anyone, through the API. Empty when the
    /// server has no host policy.
    pub host_pinned_checks: Vec<ComposeSecurityCheck>,
    /// Saved exceptions that stopped applying because this server's host
    /// policy now pins their check. They are still stored; the next
    /// deployment that needs one is refused.
    pub inactive_exceptions: Vec<ComposeSecurityCheck>,
    /// Why checks are pinned and how to change it. Absent when none are.
    pub host_policy_notice: Option<String>,
}

impl ComposeSecurityResponse {
    fn new(
        state: &ComposeSecurityAppState,
        policy: ComposeSecurityPolicy,
        can_edit: bool,
        legacy_migration_pending: bool,
    ) -> Self {
        let checks = ComposeSecurityCheck::catalog();
        let report = state
            .compose_security_service
            .host_policy_report(&policy, checks.iter().map(|check| check.id));
        Self {
            policy,
            checks,
            can_edit,
            legacy_migration_pending,
            host_pinned_checks: report.pinned_checks,
            inactive_exceptions: report.inactive_exceptions,
            host_policy_notice: report.notice,
        }
    }
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateComposeSecurityRequest {
    pub policy: ComposeSecurityPolicy,
    /// Policy read by the editor; compared while holding the project lock.
    pub expected_policy: ComposeSecurityPolicy,
    #[serde(default)]
    pub acknowledge_legacy_migration: bool,
    #[serde(default)]
    pub acknowledge_risks: bool,
}

#[utoipa::path(get, path = "/projects/{id}/compose-security", tag = "Projects",
    params(("id" = i32, Path, description = "Project ID")),
    responses((status = 200, body = ComposeSecurityResponse), (status = 403, description = "Forbidden"), (status = 404, description = "Project not found")))]
pub async fn get_compose_security(
    State(state): State<Arc<ComposeSecurityAppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<ComposeSecurityResponse>, Problem> {
    project_permission_guard!(auth, ProjectsRead, id, state.project_access_checker);
    project_scope_guard!(auth, id);
    let policy = state.compose_security_service.policy(id).await?;
    let legacy_migration_pending = state
        .compose_security_service
        .legacy_migration_pending(id)
        .await?;
    Ok(Json(ComposeSecurityResponse::new(
        &state,
        policy,
        auth.is_admin() && auth.has_permission(&temps_auth::Permission::ProjectsWrite),
        legacy_migration_pending,
    )))
}

#[utoipa::path(put, path = "/projects/{id}/compose-security", tag = "Projects",
    params(("id" = i32, Path, description = "Project ID")), request_body = UpdateComposeSecurityRequest,
    responses((status = 200, body = ComposeSecurityResponse), (status = 400, description = "Invalid settings, missing acknowledgement, or a new exception for a check this server's host policy pins (`code`: `host_policy_compose_check_pinned`, with the `checks` refused)"), (status = 409, description = "The policy changed; refresh before retrying. Or an approved policy no longer matches the one it was held against (`error_code` `APPROVED_CHANGE_STALE`), or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again"), (status = 403, description = "Instance administrator required, or the change now waits for a second person's approval (`error_code` `APPROVAL_REQUIRED`, with `approval_request_id`)"), (status = 404, description = "Project not found")))]
pub async fn update_compose_security(
    State(state): State<Arc<ComposeSecurityAppState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<temps_core::ApprovedChange>>,
    temps_auth::HeldJson {
        value: request,
        request: held,
    }: temps_auth::HeldJson<UpdateComposeSecurityRequest>,
) -> Result<Json<ComposeSecurityResponse>, Problem> {
    project_permission_guard!(auth, ProjectsWrite, id, state.project_access_checker);
    project_scope_guard!(auth, id);
    require_policy_admin(&auth)?;
    let clearance = super::approval_gates::compose_security_policy(
        super::approval_gates::GateCall {
            gate: &state.approval_gate,
            auth: &auth,
            metadata: &metadata,
            approved: approved.as_deref(),
            held,
        },
        id,
        &request.policy,
    )
    .await?;
    let previous = state
        .compose_security_service
        .update(
            id,
            auth.user_id(),
            crate::services::compose_security::PolicyChange {
                policy: request.policy.clone(),
                acknowledged: request.acknowledge_risks,
                expected_policy: request.expected_policy,
                acknowledge_legacy_migration: request.acknowledge_legacy_migration,
            },
            &clearance,
        )
        .await?;
    let event = ComposeSecurityAudit {
        project_id: id,
        actor: auth.user_id(),
        ip_address: metadata.ip_address.to_string(),
        user_agent: metadata.user_agent,
        previous,
        policy: request.policy.clone(),
        acknowledged_legacy_migration: request.acknowledge_legacy_migration,
    };
    if let Err(error) = state.audit_service.create_audit_log(&event).await {
        tracing::error!(project_id = id, actor = auth.user_id(), %error, "Failed to record Compose security policy audit event");
    }
    let legacy_migration_pending = state
        .compose_security_service
        .legacy_migration_pending(id)
        .await?;
    Ok(Json(ComposeSecurityResponse::new(
        &state,
        request.policy,
        true,
        legacy_migration_pending,
    )))
}

fn require_policy_admin(auth: &temps_auth::AuthContext) -> Result<(), Problem> {
    if !auth.is_admin() {
        return Err(temps_core::problemdetails::new(http::StatusCode::FORBIDDEN)
            .with_title("Instance administrator required")
            .with_detail("Only an instance administrator may change Compose security policies"));
    }
    Ok(())
}

#[derive(Serialize)]
struct ComposeSecurityAudit {
    project_id: i32,
    actor: i32,
    ip_address: String,
    user_agent: String,
    previous: ComposeSecurityPolicy,
    policy: ComposeSecurityPolicy,
    acknowledged_legacy_migration: bool,
}
impl AuditOperation for ComposeSecurityAudit {
    fn operation_type(&self) -> String {
        "project.compose_security.updated".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.actor)
    }
    fn ip_address(&self) -> Option<String> {
        Some(self.ip_address.clone())
    }
    fn user_agent(&self) -> &str {
        &self.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Retire legacy grants so imports and generic project updates cannot bypass acknowledgment.
pub fn reject_legacy_sandbox_grants(config: Option<&serde_json::Value>) -> Result<(), Problem> {
    let grants = config
        .and_then(|value| value.get("unsandboxedServices"))
        .and_then(serde_json::Value::as_array);
    if grants.is_some_and(|grants| !grants.is_empty()) {
        return Err(temps_core::problemdetails::new(http::StatusCode::FORBIDDEN)
            .with_title("Use advanced Compose security settings")
            .with_detail("Per-service sandbox exceptions have been replaced by individually acknowledged policies in Advanced security settings. Clear unsandboxedServices and configure the required policies there."));
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod disconnect_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use temps_auth::{AuthContext, Permission, Role};
    use utoipa::OpenApi;

    #[test]
    fn catalog_definition_schema_is_still_published_under_its_own_name() {
        let doc = serde_json::to_value(super::super::ApiDoc::openapi()).unwrap();
        let schema = &doc["components"]["schemas"]["ComposeSecurityCheckDefinition"];
        assert_eq!(
            schema["required"],
            serde_json::json!(["id", "group", "label", "consequence"])
        );
        assert_eq!(
            schema["properties"]["id"]["$ref"],
            "#/components/schemas/ComposeSecurityCheck"
        );
    }

    fn user() -> temps_entities::users::Model {
        temps_entities::users::Model {
            id: 1,
            name: "Test admin".into(),
            email: "admin@example.test".into(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }
    #[test]
    fn only_effective_admin_credentials_can_grant_exceptions() {
        assert!(require_policy_admin(&AuthContext::new_session(user(), Role::Admin)).is_ok());
        for role in [Role::User, Role::Reader, Role::PlatformAdmin, Role::Custom] {
            assert!(require_policy_admin(&AuthContext::new_session(user(), role)).is_err());
        }
        let restricted_key = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::ProjectsWrite]),
            "project writer".into(),
            1,
        );
        assert!(require_policy_admin(&restricted_key).is_err());
        let token =
            AuthContext::new_deployment_token(7, None, None, 1, "deployment".into(), vec![]);
        assert!(require_policy_admin(&token).is_err());
    }
    #[test]
    fn generic_routes_cannot_grant_legacy_sandbox_exemptions() {
        let config = serde_json::json!({"preset":"docker-compose", "unsandboxedServices":["app"]});
        assert!(reject_legacy_sandbox_grants(Some(&config)).is_err());
        assert!(reject_legacy_sandbox_grants(Some(
            &serde_json::json!({"composePath":"compose.yml"})
        ))
        .is_ok());
        assert!(
            reject_legacy_sandbox_grants(Some(&serde_json::json!({"unsandboxedServices":[]})))
                .is_ok()
        );
    }
    #[test]
    fn request_rejects_unknown_policy_ids_and_extra_fields() {
        assert!(serde_json::from_value::<UpdateComposeSecurityRequest>(
            serde_json::json!({"policy":{"disabled_checks":["typo"]},"acknowledge_risks":true})
        )
        .is_err());
        assert!(serde_json::from_value::<UpdateComposeSecurityRequest>(
            serde_json::json!({"policy":{"disabled_checks":[]},"disable_everything":true})
        )
        .is_err());
    }
}
