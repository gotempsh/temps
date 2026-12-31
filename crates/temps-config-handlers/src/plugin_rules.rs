// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /settings/unenforced-rules`: rules that are set on this server and that
//! no running plugin enforces; `DELETE /settings/unenforced-rules/{key}`: stop
//! being told about one.

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get},
    Json, Router,
};
use serde::Serialize;
use temps_auth::{permission_guard, AuthContext, RequireAuth};
use temps_config::plugin_rules::{PluginRulesError, PluginRulesService};
use temps_core::error_builder::ErrorBuilder;
use temps_core::{
    problemdetails::Problem, AuditContext, AuditLogger, AuditOperation, RequestMetadata,
};
use temps_entities::plugin_rules;
use tracing::error;
use utoipa::{OpenApi, ToSchema};

pub struct PluginRulesHandlerState {
    pub plugin_rules: Arc<PluginRulesService>,
    pub audit_service: Arc<dyn AuditLogger>,
}

pub type PluginRulesRouterState = Arc<PluginRulesHandlerState>;

/// The rules that are set on this server and not enforced.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UnenforcedRulesResponse {
    /// Empty when every rule is enforced, or none is set.
    pub rules: Vec<UnenforcedRule>,
}

/// A rule whose plugin is not running. Nothing is refused because of it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UnenforcedRule {
    /// Stable name.
    pub key: String,
    /// What the rule is about.
    pub label: String,
    /// When the plugin noted it (ISO 8601).
    #[schema(value_type = String, format = DateTime)]
    pub since: chrono::DateTime<chrono::Utc>,
}

impl From<plugin_rules::Model> for UnenforcedRule {
    fn from(rule: plugin_rules::Model) -> Self {
        Self {
            key: rule.key,
            label: rule.label,
            since: rule.created_at,
        }
    }
}

fn plugin_rules_problem(error: PluginRulesError) -> Problem {
    let (status, slug, title) = match &error {
        PluginRulesError::NotFound { .. } => (StatusCode::NOT_FOUND, "not-found", "Rule Not Found"),
        PluginRulesError::Enforced { .. } => (StatusCode::CONFLICT, "enforced", "Rule Is Enforced"),
        PluginRulesError::InvalidKey { .. } | PluginRulesError::InvalidLabel { .. } => {
            (StatusCode::BAD_REQUEST, "invalid", "Invalid Rule")
        }
        PluginRulesError::Database { .. } => {
            error!(%error, "Failed to read or write the rules plugins noted");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage",
                "Rules Unavailable",
            )
        }
    };
    ErrorBuilder::new(status)
        .type_(format!("https://temps.sh/probs/plugin-rule-{slug}"))
        .title(title)
        .detail(error.to_string())
        .build()
}

#[derive(Debug, Clone, Serialize)]
struct UnenforcedRuleDismissedAudit {
    context: AuditContext,
    key: String,
    label: String,
}

impl AuditOperation for UnenforcedRuleDismissedAudit {
    fn operation_type(&self) -> String {
        "UNENFORCED_RULE_DISMISSED".to_string()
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

#[derive(OpenApi)]
#[openapi(
    paths(get_unenforced_rules, dismiss_unenforced_rule),
    components(schemas(UnenforcedRulesResponse, UnenforcedRule))
)]
pub struct PluginRulesApiDoc;

pub fn configure_plugin_rules_routes() -> Router<PluginRulesRouterState> {
    Router::new()
        .route("/settings/unenforced-rules", get(get_unenforced_rules))
        .route(
            "/settings/unenforced-rules/{key}",
            delete(dismiss_unenforced_rule),
        )
}

/// The notice is about the whole server, so it is for who runs it.
fn require_instance_admin(auth: &AuthContext) -> Result<(), Problem> {
    if auth.is_instance_admin() {
        return Ok(());
    }
    Err(ErrorBuilder::new(StatusCode::FORBIDDEN)
        .type_("https://temps.sh/probs/instance-admin-required")
        .title("Instance Administrator Required")
        .detail("Only an instance administrator can dismiss a notice about a rule")
        .build())
}

/// Rules that are set on this server and that nothing enforces.
///
/// A plugin that restricts something notes it. When that plugin is not
/// running, what it restricted is allowed, and the rule is listed here and in
/// the log at every start.
#[utoipa::path(
    tag = "Settings",
    get,
    path = "/settings/unenforced-rules",
    responses(
        (status = 200, description = "The rules nothing enforces", body = UnenforcedRulesResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "The rules could not be read")
    ),
    security(("bearer_auth" = []))
)]
async fn get_unenforced_rules(
    RequireAuth(auth): RequireAuth,
    State(state): State<PluginRulesRouterState>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let rules = state
        .plugin_rules
        .unenforced()
        .await
        .map_err(plugin_rules_problem)?;
    Ok(Json(UnenforcedRulesResponse {
        rules: rules.into_iter().map(UnenforcedRule::from).collect(),
    }))
}

/// Dismiss the notice about a rule nothing enforces.
///
/// For a plugin that is not coming back. Only the notice goes: the plugin's
/// own data stays, and the rule applies again if the plugin runs again.
#[utoipa::path(
    tag = "Settings",
    delete,
    path = "/settings/unenforced-rules/{key}",
    params(("key" = String, Path, description = "The rule's stable name")),
    responses(
        (status = 204, description = "Dismissed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an instance administrator"),
        (status = 404, description = "No plugin noted this rule"),
        (status = 409, description = "The rule is enforced; turn it off where it was set"),
        (status = 500, description = "The notice could not be removed")
    ),
    security(("bearer_auth" = []))
)]
async fn dismiss_unenforced_rule(
    RequireAuth(auth): RequireAuth,
    State(state): State<PluginRulesRouterState>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(key): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    require_instance_admin(&auth)?;
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    // On its own task, so a client that disconnects after the notice was
    // removed does not leave that unaudited.
    tokio::spawn(dismiss_and_audit(state, key, context))
        .await
        .map_err(|error| {
            error!(%error, "Dismissing a rule notice did not complete");
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .type_("https://temps.sh/probs/plugin-rule-dismiss-interrupted")
                .title("Dismissal Did Not Complete")
                .detail("Dismissing the notice did not complete. Reload the list and retry.")
                .build()
        })??;
    Ok(StatusCode::NO_CONTENT)
}

async fn dismiss_and_audit(
    state: PluginRulesRouterState,
    key: String,
    context: AuditContext,
) -> Result<(), Problem> {
    let rule = state
        .plugin_rules
        .dismiss(&key)
        .await
        .map_err(plugin_rules_problem)?;
    let audit = UnenforcedRuleDismissedAudit {
        context,
        key: rule.key,
        label: rule.label,
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        error!(%error, "Failed to record that a rule notice was dismissed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{HeaderMap, Request};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Mutex;
    use temps_auth::{Permission, Role};
    use temps_config::plugin_rules::EnforcedPluginRules;
    use tower::ServiceExt;

    #[derive(Default)]
    struct RecordingAudit(Mutex<Vec<(String, String)>>);

    #[async_trait::async_trait]
    impl AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0
                .lock()
                .expect("audit recorder")
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

    fn user() -> temps_entities::users::Model {
        temps_entities::users::Model {
            id: 1,
            name: "Admin".to_string(),
            email: "admin@example.com".to_string(),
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

    fn session(role: Role) -> AuthContext {
        AuthContext::new_persisted_session(user(), role, 42)
    }

    /// May write settings, and is not an administrator.
    fn settings_key() -> AuthContext {
        AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::SettingsRead, Permission::SettingsWrite]),
            "ci".to_string(),
            7,
        )
    }

    fn noted() -> plugin_rules::Model {
        plugin_rules::Model {
            key: "work-hours".to_string(),
            label: "Deployments in work hours".to_string(),
            created_at: "2026-01-15T12:30:00Z".parse().expect("date"),
        }
    }

    async fn send(
        rows: Vec<plugin_rules::Model>,
        enforced: &[&str],
        method: &str,
        auth: Option<AuthContext>,
    ) -> (StatusCode, String, Vec<(String, String)>) {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([rows])
            .into_connection();
        let reported = EnforcedPluginRules::default();
        for key in enforced {
            reported.report(*key);
        }
        let audit = Arc::new(RecordingAudit::default());
        let app = configure_plugin_rules_routes().with_state(Arc::new(PluginRulesHandlerState {
            plugin_rules: Arc::new(PluginRulesService::new(Arc::new(db), Arc::new(reported))),
            audit_service: audit.clone(),
        }));
        let uri = match method {
            "GET" => "/settings/unenforced-rules",
            _ => "/settings/unenforced-rules/work-hours",
        };
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("request");
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        request.extensions_mut().insert(RequestMetadata {
            ip_address: "203.0.113.9".to_string(),
            user_agent: "rules-test".to_string(),
            headers: HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://cp.example.com".to_string(),
            scheme: "https".to_string(),
            host: "cp.example.com".to_string(),
            is_secure: true,
        });
        let answer = app.oneshot(request).await.expect("answer");
        let status = answer.status();
        let body = axum::body::to_bytes(answer.into_body(), 64 * 1024)
            .await
            .expect("body");
        let audited = audit.0.lock().expect("audit").clone();
        (status, String::from_utf8_lossy(&body).into_owned(), audited)
    }

    #[tokio::test]
    async fn both_routes_need_a_sign_in_and_the_right_role() {
        for (method, auth, expected) in [
            ("GET", None, StatusCode::UNAUTHORIZED),
            ("DELETE", None, StatusCode::UNAUTHORIZED),
            ("GET", Some(session(Role::User)), StatusCode::FORBIDDEN),
            ("DELETE", Some(session(Role::User)), StatusCode::FORBIDDEN),
            ("DELETE", Some(settings_key()), StatusCode::FORBIDDEN),
        ] {
            let (status, body, audited) = send(vec![noted()], &[], method, auth).await;
            assert_eq!(status, expected, "{method} {body}");
            assert!(audited.is_empty());
        }
    }

    #[tokio::test]
    async fn the_list_leaves_out_what_a_plugin_enforces() {
        let admin = || Some(session(Role::Admin));
        let (status, body, _) = send(vec![noted()], &[], "GET", admin()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).expect("json"),
            serde_json::json!({ "rules": [{
                "key": "work-hours",
                "label": "Deployments in work hours",
                "since": "2026-01-15T12:30:00Z",
            }]})
        );
        let (_, body, _) = send(vec![noted()], &["work-hours"], "GET", admin()).await;
        assert_eq!(body, r#"{"rules":[]}"#);
    }

    #[tokio::test]
    async fn dismissing_is_audited_and_refused_while_the_rule_is_enforced() {
        let admin = || Some(session(Role::Admin));
        let (status, _, audited) = send(vec![noted()], &[], "DELETE", admin()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(audited.len(), 1);
        assert_eq!(audited[0].0, "UNENFORCED_RULE_DISMISSED");
        assert!(audited[0].1.contains("Deployments in work hours"));

        let (status, body, audited) = send(vec![noted()], &["work-hours"], "DELETE", admin()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.contains("work-hours") && audited.is_empty(), "{body}");

        let (status, body, audited) = send(vec![], &[], "DELETE", admin()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("work-hours") && audited.is_empty(), "{body}");
    }
}
