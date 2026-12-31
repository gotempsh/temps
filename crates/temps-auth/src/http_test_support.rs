// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Test-only harness for driving the auth routes end to end: the real
//! `configure_routes()` behind the production `AuthMiddleware`, backed by a
//! migrated test database.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::connect_info::MockConnectInfo,
    http::{Request, StatusCode},
    middleware::Next,
    response::Response,
};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, DatabaseConnection};
use temps_core::plugin::TempsMiddleware;
use temps_core::RequestMetadata;
use temps_entities::users;
use tower::ServiceExt;

use crate::state::AuthState;

pub(crate) struct NoopAudit;

#[async_trait::async_trait]
impl temps_core::AuditLogger for NoopAudit {
    async fn create_audit_log(
        &self,
        _operation: &dyn temps_core::audit::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

/// One audit record as [`RecordingAudit`] saw it.
#[derive(Debug, Clone)]
pub(crate) struct RecordedAudit {
    pub operation_type: String,
    pub user_id: Option<i32>,
    pub data: serde_json::Value,
}

/// Keeps every audit record written through it, for tests that assert what
/// a handler audits.
#[derive(Default)]
pub(crate) struct RecordingAudit {
    events: std::sync::Mutex<Vec<RecordedAudit>>,
}

impl RecordingAudit {
    pub(crate) fn events(&self) -> Vec<RecordedAudit> {
        self.events
            .lock()
            .expect("recorded audit mutex is not poisoned")
            .clone()
    }

    /// Each recorded operation type with its serialized payload, in order.
    pub(crate) fn payloads(&self) -> Vec<(String, serde_json::Value)> {
        let events = self.events().into_iter();
        events
            .map(|event| (event.operation_type, event.data))
            .collect()
    }
}

#[async_trait::async_trait]
impl temps_core::AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::audit::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        let data = serde_json::from_str(&operation.serialize()?)
            .expect("audit operation serializes to valid JSON");
        self.events
            .lock()
            .expect("recorded audit mutex is not poisoned")
            .push(RecordedAudit {
                operation_type: operation.operation_type(),
                user_id: operation.user_id(),
                data,
            });
        Ok(())
    }
}

pub(crate) struct NoopNotifications;

#[async_trait::async_trait]
impl temps_core::notifications::NotificationService for NoopNotifications {
    async fn send_email(
        &self,
        _message: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }

    async fn send_notification(
        &self,
        _notification: temps_core::notifications::NotificationData,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(false)
    }
}

/// A notification service that sends nothing.
pub(crate) fn notifications() -> temps_core::notifications::DynNotificationService {
    Arc::new(NoopNotifications)
}

/// An email provider that keeps what it was given to send.
#[derive(Default)]
pub(crate) struct RecordingEmails {
    sent: std::sync::Mutex<Vec<temps_core::notifications::EmailMessage>>,
}

impl RecordingEmails {
    pub(crate) fn sent(&self) -> Vec<temps_core::notifications::EmailMessage> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl temps_core::notifications::NotificationService for RecordingEmails {
    async fn send_email(
        &self,
        message: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        self.sent.lock().unwrap().push(message);
        Ok(())
    }

    async fn send_transactional_email(
        &self,
        message: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        self.send_email(message).await
    }

    async fn send_notification(
        &self,
        _notification: temps_core::notifications::NotificationData,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(true)
    }

    async fn is_email_provider_configured(
        &self,
    ) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(true)
    }
}

/// Auth state over `db` with no-op audit, notification and telemetry sinks.
pub(crate) fn auth_state(db: Arc<DatabaseConnection>) -> Arc<AuthState> {
    auth_state_with_audit(db, Arc::new(NoopAudit))
}

/// [`auth_state`] that sends mail through `notifications`.
pub(crate) fn auth_state_with_notifications(
    db: Arc<DatabaseConnection>,
    notifications: temps_core::notifications::DynNotificationService,
) -> Arc<AuthState> {
    auth_state_with(db, Arc::new(NoopAudit), notifications)
}

/// [`auth_state`] whose audit records are kept in `audit`.
pub(crate) fn recording_auth_state(
    db: Arc<DatabaseConnection>,
    audit: Arc<RecordingAudit>,
) -> Arc<AuthState> {
    auth_state_with_audit(db, audit)
}

/// [`auth_state`] writing its audit rows to `audit`.
pub(crate) fn auth_state_with_audit(
    db: Arc<DatabaseConnection>,
    audit: Arc<dyn temps_core::AuditLogger>,
) -> Arc<AuthState> {
    auth_state_with(db, audit, Arc::new(NoopNotifications))
}

/// [`auth_state_with_audit`] sending its email through `notifications`.
pub(crate) fn auth_state_with(
    db: Arc<DatabaseConnection>,
    audit: Arc<dyn temps_core::AuditLogger>,
    notifications: temps_core::notifications::DynNotificationService,
) -> Arc<AuthState> {
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
        "auth-http-test",
    ));
    Arc::new(AuthState::new(
        db.clone(),
        audit,
        encryption.clone(),
        Arc::new(temps_core::CookieCrypto::from_bytes(&[9; 32])),
        notifications,
        Arc::new(temps_core::telemetry::NoopTelemetryReporter),
        oidc_service(db, encryption),
    ))
}

pub(crate) fn oidc_service(
    db: Arc<DatabaseConnection>,
    encryption: Arc<temps_core::EncryptionService>,
) -> Arc<crate::oidc_service::OidcService> {
    let users = Arc::new(crate::UserService::new(db.clone(), encryption.clone()));
    Arc::new(crate::oidc_service::OidcService::new(db, encryption, users))
}

/// A key an identity provider signs its tokens with.
pub(crate) fn rsa_key(kid: &str) -> openidconnect::core::CoreRsaPrivateSigningKey {
    use rsa::pkcs1::EncodeRsaPrivateKey;
    let private = rsa::PrivateKey::new(&mut rand::rng(), 2048).expect("rsa key");
    let pem = private
        .to_pkcs1_pem(rsa::pkcs1::LineEnding::LF)
        .expect("pem");
    openidconnect::core::CoreRsaPrivateSigningKey::from_pem(
        &pem,
        Some(openidconnect::JsonWebKeyId::new(kid.to_string())),
    )
    .expect("signing key")
}

/// `claims` as a token signed with `key`.
pub(crate) fn jwt(
    key: &openidconnect::core::CoreRsaPrivateSigningKey,
    header: serde_json::Value,
    claims: &serde_json::Value,
) -> String {
    use base64::Engine;
    use openidconnect::PrivateSigningKey;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let input = format!(
        "{}.{}",
        engine.encode(serde_json::to_vec(&header).unwrap()),
        engine.encode(serde_json::to_vec(claims).unwrap())
    );
    let signature = key
        .sign(
            &openidconnect::core::CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            input.as_bytes(),
        )
        .expect("sign");
    format!("{input}.{}", engine.encode(signature))
}

pub(crate) async fn insert_request_metadata(request: Request<Body>, next: Next) -> Response {
    with_metadata(false, request, next).await
}

/// [`insert_request_metadata`] for an https console, where cookies carry
/// `Secure` and so only the host-only cookie name authenticates.
pub(crate) async fn insert_secure_request_metadata(request: Request<Body>, next: Next) -> Response {
    with_metadata(true, request, next).await
}

async fn with_metadata(is_secure: bool, mut request: Request<Body>, next: Next) -> Response {
    let headers = request.headers().clone();
    let scheme = if is_secure { "https" } else { "http" };
    request.extensions_mut().insert(RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "temps-auth-test".to_string(),
        headers,
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: format!("{scheme}://temps.test"),
        scheme: scheme.to_string(),
        host: "temps.test".to_string(),
        is_secure,
    });
    next.run(request).await
}

/// The auth routes behind the production session/API-key middleware, as a
/// plain-HTTP install serves them.
pub(crate) fn router(state: Arc<AuthState>, db: Arc<DatabaseConnection>) -> axum::Router {
    build_router(state, db, false)
}

/// [`router`] as an https install serves it.
pub(crate) fn secure_router(state: Arc<AuthState>, db: Arc<DatabaseConnection>) -> axum::Router {
    build_router(state, db, true)
}

fn build_router(
    state: Arc<AuthState>,
    db: Arc<DatabaseConnection>,
    is_secure: bool,
) -> axum::Router {
    behind_middleware(crate::handlers::configure_routes(), state, db, is_secure)
}

/// `routes` behind the production session/API-key middleware.
pub(crate) fn behind_middleware(
    routes: axum::Router<Arc<AuthState>>,
    state: Arc<AuthState>,
    db: Arc<DatabaseConnection>,
    is_secure: bool,
) -> axum::Router {
    let middleware = Arc::new(crate::temps_middleware::AuthMiddleware::new(
        state.api_key_service.clone(),
        state.auth_service.clone(),
        state.user_service.clone(),
        state.cookie_crypto.clone(),
        db,
        crate::permission_denial_recorder::PermissionDenialRecorder::new(Arc::new(NoopAudit)),
    ));
    let routes = routes.layer(axum::middleware::from_fn(
        move |request: Request<Body>, next: Next| {
            let middleware = middleware.clone();
            async move { middleware.execute(request, next).await }
        },
    ));
    let routes = if is_secure {
        routes.layer(axum::middleware::from_fn(insert_secure_request_metadata))
    } else {
        routes.layer(axum::middleware::from_fn(insert_request_metadata))
    };
    routes
        .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))))
        .with_state(state)
}

pub(crate) async fn insert_user(db: &DatabaseConnection, email: &str) -> users::Model {
    users::ActiveModel {
        email: Set(email.to_string()),
        name: Set(email.to_string()),
        email_verified: Set(true),
        mfa_enabled: Set(false),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert test user")
}

/// `Cookie` header value for a fresh, fully authenticated session, under the
/// unprefixed name a plain-HTTP install issues.
pub(crate) async fn session_cookie(state: &AuthState, user_id: i32) -> String {
    format!("session={}", sealed_session(state, user_id).await)
}

/// [`session_cookie`] under the host-only name an https install issues.
pub(crate) async fn host_session_cookie(state: &AuthState, user_id: i32) -> String {
    format!("__Host-session={}", sealed_session(state, user_id).await)
}

/// A fresh session token, sealed the way the cookie carries it.
pub(crate) async fn sealed_session(state: &AuthState, user_id: i32) -> String {
    let token = state
        .auth_service
        .create_session(user_id)
        .await
        .expect("create session");
    state.cookie_crypto.encrypt(&token).expect("encrypt")
}

/// `Cookie` header value for a pending sign-in challenge, as `/auth/login`
/// issues it once the password is accepted for an MFA account.
pub(crate) async fn mfa_challenge_cookie(state: &AuthState, user_id: i32) -> String {
    let token = state
        .auth_service
        .create_mfa_session(user_id, "password")
        .await
        .expect("create MFA challenge");
    let encrypted = state.cookie_crypto.encrypt(&token).expect("encrypt");
    format!("mfa_session={encrypted}")
}

/// Send one request; `auth` is a `(header, value)` pair such as
/// `("cookie", ...)` or `("authorization", "Bearer ...")`.
pub(crate) async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    auth: Option<(&str, &str)>,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    send_with_headers(router, method, uri, auth.as_slice(), body).await
}

/// [`send`] with any number of request headers.
pub(crate) async fn send_with_headers(
    router: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (header, value) in headers {
        builder = builder.header(*header, *value);
    }
    let request = match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => builder.body(Body::empty()),
    }
    .expect("build request");
    let response = router.clone().oneshot(request).await.expect("route");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("read body");
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}
