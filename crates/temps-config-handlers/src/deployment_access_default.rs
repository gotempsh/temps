// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What new projects' deployments may do in the Temps API: who may widen that
//! default, and its audit record.

use axum::http::StatusCode;
use temps_auth::AuthContext;
use temps_config::AppSettings;
use temps_core::{
    error_builder::ErrorBuilder, problemdetails::Problem, AuditContext, AuditLogger,
    AuditOperation, SensitiveAction, SensitiveActionAuthorizer,
};
use temps_entities::deployment_tokens::DeploymentTokenPermission;
use temps_entities::project_deployment_api_access::DeploymentApiAccess;
use tracing::error;

/// A settings save that changes the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DefaultAccessChange {
    previous: DeploymentApiAccess,
    new: DeploymentApiAccess,
}

impl DefaultAccessChange {
    /// `None` when the save leaves the default alone.
    pub(crate) fn between(stored: &AppSettings, next: &AppSettings) -> Option<Self> {
        let (previous, new) = (
            stored.default_deployment_api_access,
            next.default_deployment_api_access,
        );
        (previous != new).then_some(Self { previous, new })
    }

    fn widens(self) -> bool {
        reach(self.new) > reach(self.previous)
    }

    /// Giving every project to come more access is held to what giving it to
    /// one project is: the caller holds what is given, and the installation's
    /// rule for sensitive actions is met. Taking access away never waits.
    pub(crate) async fn authorize(
        self,
        authorizer: &dyn SensitiveActionAuthorizer,
        auth: &AuthContext,
    ) -> Result<(), Problem> {
        if !self.widens() {
            return Ok(());
        }
        let given = match self.new {
            DeploymentApiAccess::Full => DeploymentTokenPermission::FullAccess,
            // A new project starts with no feature chosen: its token can only
            // send telemetry.
            DeploymentApiAccess::Features | DeploymentApiAccess::NoToken => {
                DeploymentTokenPermission::EventsWrite
            }
        };
        if let Some(missing) = auth.missing_permission_to_grant(&given) {
            return Err(ErrorBuilder::new(StatusCode::FORBIDDEN)
                .type_("https://temps.sh/probs/permission-ceiling-exceeded")
                .title("Forbidden")
                .detail(format!(
                    "Cannot change default_deployment_api_access from '{}' to '{}': it needs \
                     '{missing}', which exceeds your own permissions. Nothing was saved.",
                    self.previous.as_str(),
                    self.new.as_str(),
                ))
                .value("error_code", "PERMISSION_CEILING_EXCEEDED")
                .build());
        }
        temps_auth::require_sensitive_action(
            authorizer,
            auth,
            SensitiveAction::WidenDefaultDeploymentApiAccess,
        )
        .await?;
        Ok(())
    }

    /// Record the saved change with both sides.
    pub(crate) async fn audit(self, audit: &dyn AuditLogger, context: AuditContext) {
        let record = DefaultDeploymentApiAccessUpdatedAudit {
            context,
            previous: self.previous.as_str(),
            new: self.new.as_str(),
        };
        if let Err(error) = audit.create_audit_log(&record).await {
            error!(
                previous = record.previous,
                new = record.new,
                "Failed to audit a change of the default deployment API access: {error}"
            );
        }
    }
}

fn reach(access: DeploymentApiAccess) -> u8 {
    match access {
        DeploymentApiAccess::NoToken => 0,
        DeploymentApiAccess::Features => 1,
        DeploymentApiAccess::Full => 2,
    }
}

/// `DEFAULT_DEPLOYMENT_API_ACCESS_UPDATED`: `SETTINGS_UPDATED` names no field.
#[derive(Debug, Clone, serde::Serialize)]
struct DefaultDeploymentApiAccessUpdatedAudit {
    context: AuditContext,
    previous: &'static str,
    new: &'static str,
}

impl AuditOperation for DefaultDeploymentApiAccessUpdatedAudit {
    fn operation_type(&self) -> String {
        "DEFAULT_DEPLOYMENT_API_ACCESS_UPDATED".to_string()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::tests::{
        guard_principal, rotation_test_user, settings_test_state, IdentityAudit,
    };
    use std::sync::Arc;
    use temps_auth::{Permission, Role};
    use temps_core::{
        SensitiveActionAuthorizationError, SensitiveActionDecision, SensitiveActionPrincipal,
    };
    use DeploymentApiAccess::{Features, Full, NoToken};

    /// Asks for the second factor before the one action there is here.
    struct Ask;

    #[async_trait::async_trait]
    impl SensitiveActionAuthorizer for Ask {
        async fn authorize(
            &self,
            action: &SensitiveAction,
            _: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            assert_eq!(*action, SensitiveAction::WidenDefaultDeploymentApiAccess);
            Ok(SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false,
            })
        }
    }

    fn change(previous: DeploymentApiAccess, new: DeploymentApiAccess) -> DefaultAccessChange {
        let settings = |access| AppSettings {
            default_deployment_api_access: access,
            ..Default::default()
        };
        DefaultAccessChange::between(&settings(previous), &settings(new)).expect("a change")
    }

    #[test]
    fn the_same_default_is_no_change() {
        let settings = AppSettings::default();
        assert_eq!(DefaultAccessChange::between(&settings, &settings), None);
    }

    #[tokio::test]
    async fn only_widening_the_default_asks_for_the_second_factor() {
        let admin = temps_auth::AuthContext::new_persisted_session(
            rotation_test_user(true),
            Role::Admin,
            11,
        );
        for (previous, new) in [(NoToken, Features), (NoToken, Full), (Features, Full)] {
            let problem = change(previous, new)
                .authorize(&Ask, &admin)
                .await
                .expect_err("widening waits");
            assert_eq!(problem.status_code, StatusCode::PRECONDITION_REQUIRED);
        }
        for (previous, new) in [(Full, Features), (Full, NoToken), (Features, NoToken)] {
            change(previous, new)
                .authorize(&Ask, &admin)
                .await
                .expect("narrowing never waits");
        }
    }

    /// A key that may only write settings cannot give apps more than it holds.
    #[tokio::test]
    async fn nobody_gives_new_projects_more_than_they_hold() {
        let key = temps_auth::AuthContext::new_api_key(
            guard_principal(Role::Admin).user.expect("a user"),
            None,
            Some(vec![Permission::SettingsWrite]),
            "settings-key".to_string(),
            19,
        );
        for new in [Features, Full] {
            let problem = change(NoToken, new)
                .authorize(&Ask, &key)
                .await
                .expect_err("above its permissions");
            assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
            assert_eq!(
                problem.body.get("error_code"),
                Some(&serde_json::json!("PERMISSION_CEILING_EXCEEDED"))
            );
        }
        change(Full, NoToken)
            .authorize(&Ask, &key)
            .await
            .expect("narrowing gives nothing");
    }

    /// Through the settings route: narrowing is saved and recorded with both
    /// sides, and widening saves nothing until the second factor is given.
    #[tokio::test]
    async fn a_settings_save_that_widens_the_default_waits() {
        use sea_orm::{ActiveModelTrait, IntoActiveModel};
        use tower::ServiceExt;
        if !temps_test_utils::docker_available().await {
            eprintln!("Skipping default API access settings test: Docker unavailable");
            return;
        }
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .expect("test database");
        let administrator: temps_entities::users::ActiveModel =
            rotation_test_user(true).into_active_model();
        administrator
            .insert(test_db.connection_arc().as_ref())
            .await
            .expect("the administrator who saves");
        let audit = Arc::new(IdentityAudit::default());
        let mut state =
            Arc::into_inner(settings_test_state(test_db.connection_arc(), audit.clone()))
                .expect("the only handle");
        state.sensitive_action_authorizer = Arc::new(Ask);
        let state = Arc::new(state);
        let save = |access: &str| {
            let state = state.clone();
            let request = axum::http::Request::put("/settings")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .extension(AuthContext::new_persisted_session(
                    rotation_test_user(true),
                    Role::Admin,
                    11,
                ))
                .extension(temps_core::RequestMetadata {
                    ip_address: "127.0.0.1".to_string(),
                    user_agent: "test".to_string(),
                    headers: Default::default(),
                    visitor_id_cookie: None,
                    session_id_cookie: None,
                    base_url: "http://localhost".to_string(),
                    scheme: "http".to_string(),
                    host: "localhost".to_string(),
                    is_secure: false,
                })
                .body(axum::body::Body::from(
                    serde_json::json!({ "default_deployment_api_access": access }).to_string(),
                ))
                .expect("a request");
            async move {
                crate::configure_routes()
                    .with_state(state)
                    .oneshot(request)
                    .await
                    .expect("an answer")
                    .status()
            }
        };

        // As an administrator who had chosen it left it.
        temps_entities::settings::ActiveModel {
            id: sea_orm::Set(1),
            data: sea_orm::Set(serde_json::json!({ "default_deployment_api_access": "full" })),
            created_at: sea_orm::Set(chrono::Utc::now()),
            updated_at: sea_orm::Set(chrono::Utc::now()),
        }
        .insert(test_db.connection_arc().as_ref())
        .await
        .expect("the settings");
        assert_eq!(save("none").await, StatusCode::OK);
        assert_eq!(save("full").await, StatusCode::PRECONDITION_REQUIRED);
        // Saying the same again changes nothing, so it asks for nothing.
        assert_eq!(save("none").await, StatusCode::OK);
        let stored = state
            .config_service
            .get_settings_uncached()
            .await
            .expect("the settings");
        assert_eq!(stored.default_deployment_api_access, NoToken);
        let records: Vec<serde_json::Value> = audit
            .0
            .lock()
            .expect("the records")
            .iter()
            .filter(|(operation, _)| operation == "DEFAULT_DEPLOYMENT_API_ACCESS_UPDATED")
            .map(|(_, record)| serde_json::from_str(record).expect("a record"))
            .collect();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["previous"], "full");
        assert_eq!(records[0]["new"], "none");
    }
}
