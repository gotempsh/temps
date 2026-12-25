// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /api-keys/limits`, and the handoff that puts a provider another
//! plugin registered behind it.

use super::*;
use crate::apikey_plugin::ApiKeyPlugin;
use axum::body::Body;
use axum::http::Request;
use axum::routing::get;
use axum::Router;
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};
use temps_authz::{AuthContext, Permission, Role};
use temps_core::plugin::{ServiceRegistrationContext, TempsPlugin};
use temps_core::{CredentialLimitsError, CredentialLimitsProvider, CredentialLimitsSlot};
use tower::ServiceExt;

struct Fixed(Result<CredentialLimits, CredentialLimitsError>);

#[async_trait::async_trait]
impl CredentialLimitsProvider for Fixed {
    async fn limits(&self) -> Result<CredentialLimits, CredentialLimitsError> {
        self.0.clone()
    }
}

struct AllowAuthorizer;

#[async_trait::async_trait]
impl temps_core::SensitiveActionAuthorizer for AllowAuthorizer {
    async fn authorize(
        &self,
        _action: &temps_core::SensitiveAction,
        _principal: &temps_core::SensitiveActionPrincipal,
    ) -> Result<temps_core::SensitiveActionDecision, temps_core::SensitiveActionAuthorizationError>
    {
        Ok(temps_core::SensitiveActionDecision::Allow)
    }
}

struct NoAudit;

#[async_trait::async_trait]
impl temps_core::AuditLogger for NoAudit {
    async fn create_audit_log(
        &self,
        _operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

fn user() -> temps_entities::users::Model {
    temps_entities::users::Model {
        id: 1,
        name: "Member".to_string(),
        email: "member@example.com".to_string(),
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

fn empty_db() -> Arc<DatabaseConnection> {
    Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection())
}

fn capped(days: u32) -> CredentialLimits {
    CredentialLimits {
        max_lifetime_days: Some(days),
        require_expiry: true,
        unused_warning_days: Some(60),
    }
}

/// The endpoint over a service that reads its limits from `provider`, or
/// from nothing when there is none.
async fn read_limits(
    provider: Option<Arc<dyn CredentialLimitsProvider>>,
    auth: Option<AuthContext>,
) -> (StatusCode, Option<String>, serde_json::Value) {
    let service = ApiKeyService::new(empty_db());
    let service = match provider {
        Some(provider) => service.with_credential_limits(provider),
        None => service,
    };
    let app = Router::new()
        .route("/api-keys/limits", get(get_credential_limits))
        .with_state(Arc::new(ApiKeyState {
            api_key_service: Arc::new(service),
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            audit_service: Arc::new(NoAudit),
            sensitive_action_authorizer: Arc::new(AllowAuthorizer),
            agent_key_listener: None,
        }));
    let mut request = Request::builder()
        .method("GET")
        .uri("/api-keys/limits")
        .body(Body::empty())
        .expect("request");
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        content_type,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

fn member() -> AuthContext {
    AuthContext::new_persisted_session(user(), Role::User, 42)
}

#[tokio::test]
async fn the_limits_need_a_signed_in_caller() {
    let (status, _, _) = read_limits(None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_key_that_cannot_read_api_keys_cannot_read_the_limits() {
    let narrow = AuthContext::new_api_key(
        user(),
        None,
        Some(vec![Permission::ProjectsRead]),
        "narrow".to_string(),
        7,
    );
    let (status, content_type, body) =
        read_limits(Some(Arc::new(Fixed(Ok(capped(30))))), Some(narrow)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        content_type
            .as_deref()
            .is_some_and(|value| value.starts_with("application/problem+json")),
        "{content_type:?}"
    );
    assert!(body.get("max_lifetime_days").is_none(), "{body}");
}

#[tokio::test]
async fn without_a_provider_the_limits_are_the_defaults() {
    let (status, _, body) = read_limits(None, Some(member())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        serde_json::json!({
            "max_lifetime_days": null,
            "require_expiry": false,
            "unused_warning_days": 90
        })
    );
}

/// Anyone who may list their keys may read the limits: the create form of an
/// ordinary member needs them too.
#[tokio::test]
async fn a_member_reads_what_the_provider_reports() {
    let (status, _, body) =
        read_limits(Some(Arc::new(Fixed(Ok(capped(30))))), Some(member())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        serde_json::json!({
            "max_lifetime_days": 30,
            "require_expiry": true,
            "unused_warning_days": 60
        })
    );
}

#[tokio::test]
async fn limits_that_cannot_be_read_are_a_problem_not_the_defaults() {
    let failing = Fixed(Err(CredentialLimitsError::new("the store is down")));
    let (status, content_type, body) = read_limits(Some(Arc::new(failing)), Some(member())).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        content_type
            .as_deref()
            .is_some_and(|value| value.starts_with("application/problem+json")),
        "{content_type:?}"
    );
    assert_eq!(
        body["type"],
        "https://temps.sh/probs/credential-limits-unavailable"
    );
    assert_eq!(body["title"], "Credential Limits Unavailable");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("the store is down")),
        "{body}"
    );
    assert!(body.get("max_lifetime_days").is_none(), "{body}");
}

/// Startup registers the slot, the plugin builds its service on it, and a
/// provider registered afterwards by another plugin is what that service
/// then answers with.
#[tokio::test]
async fn the_plugin_moves_a_registered_provider_behind_its_service() {
    let context = ServiceRegistrationContext::new();
    context.register_service(empty_db());
    let slot = Arc::new(CredentialLimitsSlot::new());
    context.register_service(slot.clone());
    let plugin = ApiKeyPlugin::new();
    plugin.register_services(&context).await.expect("register");
    let service = context.require_service::<ApiKeyService>();
    assert_eq!(
        service.credential_limits().await.unwrap(),
        CredentialLimits::default()
    );

    // Registered later than the service was built, as a plugin loaded after
    // this one does.
    context.register_service(Arc::new(Fixed(Ok(capped(30)))) as Arc<dyn CredentialLimitsProvider>);
    plugin
        .initialize_plugin_services(&context.create_plugin_context())
        .await
        .expect("initialize");

    assert!(slot.is_claimed());
    assert_eq!(service.credential_limits().await.unwrap(), capped(30));
}

#[tokio::test]
async fn without_a_registered_provider_the_plugin_leaves_the_defaults() {
    let context = ServiceRegistrationContext::new();
    context.register_service(empty_db());
    let slot = Arc::new(CredentialLimitsSlot::new());
    context.register_service(slot.clone());
    let plugin = ApiKeyPlugin::new();
    plugin.register_services(&context).await.expect("register");
    plugin
        .initialize_plugin_services(&context.create_plugin_context())
        .await
        .expect("initialize");

    assert!(!slot.is_claimed());
    assert_eq!(
        context
            .require_service::<ApiKeyService>()
            .credential_limits()
            .await
            .unwrap(),
        CredentialLimits::default()
    );
}
