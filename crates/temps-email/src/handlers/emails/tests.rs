// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests for the email sending handlers.

use super::*;
use crate::providers::ses_test_endpoint;
use temps_authz::Role;

#[test]
fn deployment_idempotency_key_is_required_and_bounded() {
    let mut headers = HeaderMap::new();
    assert!(deployment_idempotency_key(&headers).is_err());

    headers.insert(
        "idempotency-key",
        "notification:tenant.delivery".parse().unwrap(),
    );
    assert_eq!(
        deployment_idempotency_key(&headers).unwrap(),
        "notification:tenant.delivery"
    );

    headers.insert("idempotency-key", "contains spaces".parse().unwrap());
    assert!(deployment_idempotency_key(&headers).is_err());
    headers.insert("idempotency-key", "x".repeat(129).parse().unwrap());
    assert!(deployment_idempotency_key(&headers).is_err());
}

// ============================================
// HTTP-level regression tests
//
// These drive the real `send_email` handler (not `EmailService` directly)
// so a guard macro placed before the deployment-token branch — as
// `deny_deployment_token!` was — fails the test instead of only being
// caught by reading the code. A deployment token must be able to reach
// `send_for_project` through this route.
// ============================================

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::middleware;
use axum::Router;
use http_body_util::BodyExt;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DatabaseBackend, Statement};
use temps_authz::AuthContext;
use temps_core::{AuditLogger, AuditOperation, RequestMetadata};
use temps_entities::{deployment_tokens::DeploymentTokenPermission, email_domains, users};
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

#[test]
fn audit_fingerprint_is_independent_of_header_insertion_order() {
    let request_with_headers = |headers| SendEmailRequestBody {
        from: "sender@example.com".to_string(),
        from_name: Some("Sender".to_string()),
        to: vec!["recipient@example.com".to_string()],
        cc: None,
        bcc: None,
        reply_to: None,
        subject: "Canonical audit".to_string(),
        html: None,
        text: Some("body".to_string()),
        headers: Some(headers),
        in_reply_to: None,
        references: None,
        attachments: None,
        tags: Some(vec!["audit".to_string()]),
        track_opens: Some(false),
        track_clicks: Some(false),
    };
    let first = request_with_headers(std::collections::HashMap::from([
        ("X-Zeta".to_string(), "two".to_string()),
        ("X-Alpha".to_string(), "one".to_string()),
    ]));
    let second = request_with_headers(std::collections::HashMap::from([
        ("X-Alpha".to_string(), "one".to_string()),
        ("X-Zeta".to_string(), "two".to_string()),
    ]));

    assert_eq!(
        email_request_fingerprint(&first, &[]).unwrap(),
        email_request_fingerprint(&second, &[]).unwrap()
    );
}

/// The audit log tells two sends apart by this.
#[test]
fn audit_fingerprint_covers_the_reply_ids_and_the_files() {
    let plain = || SendEmailRequestBody {
        from: "sender@example.com".to_string(),
        from_name: None,
        to: vec!["recipient@example.com".to_string()],
        cc: None,
        bcc: None,
        reply_to: None,
        subject: "Reply".to_string(),
        html: None,
        text: Some("body".to_string()),
        headers: None,
        in_reply_to: None,
        references: None,
        attachments: None,
        tags: None,
        track_opens: None,
        track_clicks: None,
    };
    let id = || "<a@example.com>".to_string();
    let answering = SendEmailRequestBody {
        in_reply_to: Some(id()),
        ..plain()
    };
    let referencing = SendEmailRequestBody {
        references: Some(vec![id()]),
        ..plain()
    };
    let file = |name: &str, content: &'static str| {
        vec![EmailAttachment::new(1, name, "text/plain", None, content.into()).unwrap()]
    };
    let fingerprints: std::collections::BTreeSet<String> = [
        (plain(), vec![]),
        (answering, vec![]),
        (referencing, vec![]),
        (plain(), file("a.txt", "one")),
        (plain(), file("b.txt", "one")),
        (plain(), file("a.txt", "two")),
    ]
    .iter()
    .map(|(request, files)| email_request_fingerprint(request, files).unwrap())
    .collect();
    assert_eq!(fingerprints.len(), 6, "every one of them is another email");
}

struct MockAuditLogger;

#[async_trait::async_trait]
impl AuditLogger for MockAuditLogger {
    async fn create_audit_log(
        &self,
        _operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

struct FailingAuditLogger;

#[async_trait::async_trait]
impl AuditLogger for FailingAuditLogger {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        return Err(temps_core::AuditError::write(
            operation.operation_type(),
            "intentional audit storage failure",
        ));
    }
}

fn create_test_encryption_service() -> Arc<temps_core::EncryptionService> {
    let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    Arc::new(temps_core::EncryptionService::new(key).unwrap())
}

pub(in crate::handlers) fn test_request_metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "test-agent".to_string(),
        headers: axum::http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost:3000".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

pub(in crate::handlers) fn test_user() -> users::Model {
    users::Model {
        id: 1,
        name: "Test User".to_string(),
        email: "test@example.com".to_string(),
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

async fn setup_test_env_with_audit(
    audit_service: Arc<dyn AuditLogger>,
) -> Option<(TestDatabase, Arc<AppState>)> {
    setup_test_env_with(audit_service, None).await
}

async fn setup_test_env_with(
    audit_service: Arc<dyn AuditLogger>,
    project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
) -> Option<(TestDatabase, Arc<AppState>)> {
    let db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) => {
            if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) {
                eprintln!("Skipping Docker-dependent email handler test: {error}");
                return None;
            }
            panic!("Email handler test database or migrations failed: {error}");
        }
    };
    let encryption_service = create_test_encryption_service();
    let provider_service = Arc::new(crate::services::ProviderService::new(
        db.db.clone(),
        encryption_service,
    ));
    let domain_service = Arc::new(crate::services::DomainService::new(
        db.db.clone(),
        provider_service.clone(),
    ));
    let server_config = Arc::new(temps_config::ServerConfig {
        address: "0.0.0.0:3000".to_string(),
        database_url: "postgres://localhost/test".to_string(),
        tls_address: None,
        console_address: "0.0.0.0:3001".to_string(),
        console_admin_address: None,
        console_ingress_address: None,
        admin_allowed_ips: Vec::new(),
        admin_allowed_hosts: Vec::new(),
        admin_trust_forwarded_for: false,
        data_dir: std::path::PathBuf::from("/tmp/temps-test"),
        auth_secret: "test-secret".to_string(),
        encryption_key: "test-encryption-key-32bytes!!!!!".to_string(),
        api_base_url: "http://localhost:3000".to_string(),
        postgres_max_connections: None,
        postgres_min_connections: None,
        postgres_connect_timeout_secs: None,
        postgres_acquire_timeout_secs: None,
        postgres_idle_timeout_secs: None,
        postgres_max_lifetime_secs: None,
        clickhouse_url: None,
        clickhouse_database: None,
        clickhouse_user: None,
        clickhouse_password: None,
        docker_extra_networks: Vec::new(),
    });
    let config_service = Arc::new(temps_config::ConfigService::new(
        server_config,
        db.db.clone(),
    ));
    let tracking_setup_service = Arc::new(crate::services::TrackingSetupService::new(
        provider_service.clone(),
        db.db.clone(),
    ));
    let tracking_service = Arc::new(crate::services::TrackingService::with_base_url(
        db.db.clone(),
        config_service.clone(),
        "http://localhost:3000".to_string(),
    ));
    let suppression_service = Arc::new(crate::services::SuppressionService::new(db.db.clone()));
    let email_service = Arc::new(crate::services::EmailService::new(
        db.db.clone(),
        provider_service.clone(),
        domain_service.clone(),
        tracking_service.clone(),
        suppression_service,
    ));
    let validation_service = Arc::new(crate::services::ValidationService::new(
        crate::services::ValidationConfig::default(),
    ));

    let app_state = Arc::new(AppState {
        provider_service,
        domain_service,
        email_service,
        validation_service,
        tracking_service,
        audit_service,
        project_access_checker,
        dns_provider_service: None,
        telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
        tracking_setup_service,
        config_service,
    });

    Some((db, app_state))
}

pub(in crate::handlers) async fn setup_test_env() -> Option<(TestDatabase, Arc<AppState>)> {
    setup_test_env_with_audit(Arc::new(MockAuditLogger)).await
}

async fn create_test_provider(
    service: &crate::services::ProviderService,
) -> temps_entities::email_providers::Model {
    use crate::providers::{EmailProviderType, SesCredentials};
    use crate::services::{CreateProviderRequest, ProviderCredentials};

    let request = CreateProviderRequest {
        name: format!("Test Provider {}", uuid::Uuid::new_v4()),
        provider_type: EmailProviderType::Ses,
        region: "us-east-1".to_string(),
        credentials: ProviderCredentials::Ses(SesCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            endpoint_url: Some(ses_test_endpoint()),
        }),
    };
    service.create(request).await.unwrap()
}

async fn create_test_domain(
    db: &Arc<sea_orm::DatabaseConnection>,
    provider_id: i32,
    domain_name: &str,
) -> email_domains::Model {
    let domain = email_domains::ActiveModel {
        provider_id: Set(provider_id),
        domain: Set(domain_name.to_string()),
        status: Set("pending".to_string()),
        spf_record_name: Set(Some(domain_name.to_string())),
        spf_record_value: Set(Some("v=spf1 include:mock.example.com ~all".to_string())),
        dkim_selector: Set(Some("mock".to_string())),
        dkim_record_name: Set(Some(format!("mock._domainkey.{}", domain_name))),
        dkim_record_value: Set(Some("v=DKIM1; k=rsa; p=MOCKPUBLICKEY".to_string())),
        mx_record_name: Set(Some(domain_name.to_string())),
        mx_record_value: Set(Some("feedback-smtp.mock.example.com".to_string())),
        mx_record_priority: Set(Some(10)),
        provider_identity_id: Set(Some(format!("mock-identity-{}", domain_name))),
        ..Default::default()
    };

    domain.insert(db.as_ref()).await.unwrap()
}

pub(in crate::handlers) async fn create_test_project(db: &Arc<sea_orm::DatabaseConnection>) -> i32 {
    let slug = format!("email-handler-test-{}", uuid::Uuid::new_v4());
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "INSERT INTO projects \
                 (name,repo_name,repo_owner,directory,main_branch,preset,created_at,updated_at,slug) \
                 VALUES ('Email Handler Test','email-handler-test','tests','.','main','python',now(),now(),'{slug}') \
                 RETURNING id"
            ),
        ))
        .await
        .unwrap()
        .unwrap();
    row.try_get("", "id").unwrap()
}

/// Build the `/emails` route with a deployment-token auth context injected,
/// mirroring how the real auth middleware would populate it for a
/// deployment-token-authenticated request.
fn build_deployment_token_app(state: Arc<AppState>, project_id: i32) -> Router {
    let auth_middleware = middleware::from_fn(
        move |mut req: Request<Body>, next: axum::middleware::Next| async move {
            let auth_context = AuthContext::new_deployment_token(
                project_id,
                None,
                None,
                1,
                "test-deployment-token".to_string(),
                vec![DeploymentTokenPermission::EmailsSend],
            );
            req.extensions_mut().insert(auth_context);
            req.extensions_mut().insert(test_request_metadata());
            next.run(req).await
        },
    );

    routes().layer(auth_middleware).with_state(state)
}

/// Build the `/emails` route with a regular session auth context, for
/// comparison against the deployment-token path.
fn build_session_app(state: Arc<AppState>) -> Router {
    build_session_app_as(state, Role::Admin)
}

fn build_session_app_as(state: Arc<AppState>, role: Role) -> Router {
    let auth_middleware = middleware::from_fn(
        move |mut req: Request<Body>, next: axum::middleware::Next| {
            let role = role.clone();
            async move {
                let auth_context = AuthContext::new_session(test_user(), role);
                req.extensions_mut().insert(auth_context);
                req.extensions_mut().insert(test_request_metadata());
                next.run(req).await
            }
        },
    );

    routes().layer(auth_middleware).with_state(state)
}

/// The email-domain routes behind the same session middleware.
fn build_domain_app_as(state: Arc<AppState>, role: Role) -> Router {
    let auth_middleware = middleware::from_fn(
        move |mut req: Request<Body>, next: axum::middleware::Next| {
            let role = role.clone();
            async move {
                req.extensions_mut()
                    .insert(AuthContext::new_session(test_user(), role));
                req.extensions_mut().insert(test_request_metadata());
                next.run(req).await
            }
        },
    );
    crate::handlers::domains::routes()
        .layer(auth_middleware)
        .with_state(state)
}

/// A provider or domain id that does not exist is the caller's mistake: a
/// 404 naming the id, not a 500 logged as a server error.
#[tokio::test]
async fn a_missing_provider_or_domain_answers_404() {
    let Some((_db, state)) = setup_test_env().await else {
        return;
    };
    let app = build_domain_app_as(state, Role::Admin);

    let create = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/email-domains")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"domain": "mail.example.org", "provider_id": 999999})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create.status(), StatusCode::NOT_FOUND);
    let body = json_body(create).await;
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("999999"),
        "the 404 must name the provider id, got {body}"
    );

    let verify = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/email-domains/999999/verify")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(verify.status(), StatusCode::NOT_FOUND);
    let body = json_body(verify).await;
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("999999"),
        "the 404 must name the domain id, got {body}"
    );
}

fn send_request(domain: &str, idempotency_key: Option<&str>) -> Request<Body> {
    let body = serde_json::json!({
        "from": format!("sender@{domain}"),
        "to": ["recipient@test.com"],
        "subject": "Test",
        "html": "<p>Test</p>",
    });
    let mut builder = Request::builder()
        .method("POST")
        .uri("/emails")
        .header("content-type", "application/json");
    if let Some(key) = idempotency_key {
        builder = builder.header("idempotency-key", key);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

#[tokio::test]
async fn deployment_token_reaches_project_scoped_send_not_a_blanket_403() {
    let Some((db, state)) = setup_test_env().await else {
        return;
    };
    let provider = create_test_provider(&state.provider_service).await;
    let domain = create_test_domain(&db.db, provider.id, "handler-test.example.com").await;
    let project_id = create_test_project(&db.db).await;
    state
        .domain_service
        .authorize_project(domain.id, project_id)
        .await
        .unwrap();

    let app = build_deployment_token_app(state, project_id);
    let response = app
        .oneshot(send_request(
            "handler-test.example.com",
            Some("handler-test-1"),
        ))
        .await
        .unwrap();

    // Must not be the blanket 403 `deny_deployment_token!` used to
    // return — the request has to actually reach `send_for_project` and
    // either succeed or fail on domain/provider state, never on "deployment
    // tokens are not permitted".
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "captured"); // no verified provider identity in this test setup
}

#[tokio::test]
async fn deployment_token_send_requires_idempotency_key() {
    let Some((db, state)) = setup_test_env().await else {
        return;
    };
    let provider = create_test_provider(&state.provider_service).await;
    let domain = create_test_domain(&db.db, provider.id, "no-key-test.example.com").await;
    let project_id = create_test_project(&db.db).await;
    state
        .domain_service
        .authorize_project(domain.id, project_id)
        .await
        .unwrap();

    let app = build_deployment_token_app(state, project_id);
    let response = app
        .oneshot(send_request("no-key-test.example.com", None))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn audit_failure_prevents_provider_delivery_and_email_persistence() {
    let Some((db, state)) = setup_test_env_with_audit(Arc::new(FailingAuditLogger)).await else {
        return;
    };
    let provider = create_test_provider(&state.provider_service).await;
    create_test_domain(&db.db, provider.id, "audit-failure.example.com").await;

    let app = build_session_app(state);
    let response = app
        .oneshot(send_request("audit-failure.example.com", None))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["title"], "Audit Log Unavailable");
    assert_eq!(
        body["detail"],
        "The email was not sent because its audit record could not be stored"
    );
    assert!(!body
        .to_string()
        .contains("intentional audit storage failure"));
    let persisted = db
        .db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT count(*) AS count FROM emails".to_string(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<i64>("", "count")
        .unwrap();
    assert_eq!(persisted, 0, "unaudited sends must not reach persistence");
}

#[tokio::test]
async fn audit_failure_prevents_resend_with_a_stable_problem() {
    let Some((db, state)) = setup_test_env().await else {
        return;
    };
    let project_id = create_test_project(&db.db).await;
    let email_id = capture_project_email(&state, project_id, "audit-failure-resend").await;
    let state = with_access(&state, Arc::new(FailingAuditLogger), None);

    let response = build_session_app(state)
        .oneshot(resend(email_id))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["title"], "Audit Log Unavailable");
    assert_eq!(
        body["detail"],
        "The email was not resent because its audit record could not be stored"
    );
    assert!(!body
        .to_string()
        .contains("intentional audit storage failure"));
}

#[tokio::test]
async fn deployment_token_send_denied_for_unauthorized_domain() {
    let Some((db, state)) = setup_test_env().await else {
        return;
    };
    let provider = create_test_provider(&state.provider_service).await;
    create_test_domain(&db.db, provider.id, "unauthorized.example.com").await;
    let project_id = create_test_project(&db.db).await;
    // Note: no `authorize_project` call — this project has no grant.

    let app = build_deployment_token_app(state, project_id);
    let response = app
        .oneshot(send_request(
            "unauthorized.example.com",
            Some("unauthorized-1"),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn session_auth_still_uses_the_non_project_scoped_send_path() {
    let Some((db, state)) = setup_test_env().await else {
        return;
    };
    let provider = create_test_provider(&state.provider_service).await;
    create_test_domain(&db.db, provider.id, "session-test.example.com").await;

    let app = build_session_app(state);
    // No idempotency-key header — the project-scoped path would reject
    // this, but session auth never takes that path.
    let response = app
        .oneshot(send_request("session-test.example.com", None))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
}

/// Hides one project from every user it is asked about.
pub(in crate::handlers) struct HidesProject(pub(in crate::handlers) i32);

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for HidesProject {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(project_id != self.0)
    }

    async fn hidden_project_ids(
        &self,
        _user_id: i32,
    ) -> Result<Option<Vec<i32>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Some(vec![self.0]))
    }
}

fn get(uri: &str) -> Request<Body> {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

async fn json_body(response: axum::response::Response) -> serde_json::Value {
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

fn resend(email_id: impl std::fmt::Display) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/emails/{email_id}/resend"))
        .body(Body::empty())
        .unwrap()
}

/// The same services as `base`, with another audit logger and project
/// access checker.
pub(in crate::handlers) fn with_access(
    base: &AppState,
    audit_service: Arc<dyn AuditLogger>,
    project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
) -> Arc<AppState> {
    Arc::new(AppState {
        provider_service: base.provider_service.clone(),
        domain_service: base.domain_service.clone(),
        email_service: base.email_service.clone(),
        validation_service: base.validation_service.clone(),
        tracking_service: base.tracking_service.clone(),
        audit_service,
        project_access_checker,
        dns_provider_service: None,
        telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
        tracking_setup_service: base.tracking_setup_service.clone(),
        config_service: base.config_service.clone(),
    })
}

/// Records the type of every audit entry written.
#[derive(Default)]
struct RecordingAuditLogger(std::sync::Mutex<Vec<String>>);

impl RecordingAuditLogger {
    fn recorded(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl AuditLogger for RecordingAuditLogger {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.0.lock().unwrap().push(operation.operation_type());
        Ok(())
    }
}

/// A deployment of `project_id` sends an email; with no provider
/// configured it is captured, ready to be resent.
async fn capture_project_email(state: &Arc<AppState>, project_id: i32, key: &str) -> Uuid {
    let response = build_deployment_token_app(state.clone(), project_id)
        .oneshot(send_request("not-set-up.example.com", Some(key)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let sent = json_body(response).await;
    assert_eq!(sent["status"], "captured");
    sent["id"].as_str().unwrap().parse().unwrap()
}

/// The delivery claim of a project email, which a resend takes over.
async fn delivery_claim(
    db: &Arc<sea_orm::DatabaseConnection>,
    email_id: Uuid,
) -> temps_entities::email_idempotency_keys::Model {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use temps_entities::email_idempotency_keys;
    email_idempotency_keys::Entity::find()
        .filter(email_idempotency_keys::Column::EmailId.eq(email_id))
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap()
}

/// With no email provider configured, a deployment's send is captured,
/// with no sender domain or grant to set up, and the project's emails are
/// readable through `GET /emails`. The deployment token itself cannot read
/// the email history.
#[tokio::test]
async fn without_a_provider_a_deployment_send_is_captured_and_listed() {
    let Some((db, state)) = setup_test_env().await else {
        return;
    };
    let project_id = create_test_project(&db.db).await;

    let response = build_deployment_token_app(state.clone(), project_id)
        .oneshot(send_request("not-set-up.example.com", Some("capture-1")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let sent = json_body(response).await;
    assert_eq!(sent["status"], "captured");

    let listed = build_session_app(state.clone())
        .oneshot(get(&format!("/emails?project_id={project_id}")))
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let listed = json_body(listed).await;
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["data"][0]["id"], sent["id"]);
    assert_eq!(listed["data"][0]["project_id"], project_id);
    assert_eq!(listed["data"][0]["status"], "captured");
    assert!(listed["data"][0]["error_message"]
        .as_str()
        .is_some_and(|message| message.contains("No email provider is configured")));

    let token_read = build_deployment_token_app(state, project_id)
        .oneshot(get("/emails"))
        .await
        .unwrap();
    assert_eq!(token_read.status(), StatusCode::FORBIDDEN);
}

/// One project's captured email is invisible to a user who cannot see
/// that project: missing from an unfiltered list, a 403 when asked for by
/// project and a 404 by ID. The other project's email stays readable.
#[tokio::test]
async fn a_user_cannot_read_the_emails_of_a_project_hidden_from_them() {
    let Some((db, admin_state)) = setup_test_env().await else {
        return;
    };
    let hidden_project = create_test_project(&db.db).await;
    let visible_project = create_test_project(&db.db).await;
    let mut ids = Vec::new();
    for (project_id, key) in [(hidden_project, "hidden-1"), (visible_project, "visible-1")] {
        let response = build_deployment_token_app(admin_state.clone(), project_id)
            .oneshot(send_request("not-set-up.example.com", Some(key)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        ids.push(
            json_body(response).await["id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }

    let state = with_access(
        &admin_state,
        admin_state.audit_service.clone(),
        Some(Arc::new(HidesProject(hidden_project))),
    );
    let app = build_session_app_as(state, Role::User);

    let listed = json_body(app.clone().oneshot(get("/emails")).await.unwrap()).await;
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["data"][0]["id"], ids[1].as_str());

    let filtered = app
        .clone()
        .oneshot(get(&format!("/emails?project_id={hidden_project}")))
        .await
        .unwrap();
    assert_eq!(filtered.status(), StatusCode::FORBIDDEN);

    let hidden = app
        .clone()
        .oneshot(get(&format!("/emails/{}", ids[0])))
        .await
        .unwrap();
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    let visible = app
        .oneshot(get(&format!("/emails/{}", ids[1])))
        .await
        .unwrap();
    assert_eq!(visible.status(), StatusCode::OK);
}

/// A user who cannot see an email's project gets the same 404 for
/// resending it as for an email that does not exist, and the email is
/// neither resent nor audited. An email in a project they can see is
/// still resent.
#[tokio::test]
async fn a_user_cannot_resend_an_email_of_a_project_hidden_from_them() {
    use sea_orm::EntityTrait;
    use temps_entities::emails;

    let Some((db, admin_state)) = setup_test_env().await else {
        return;
    };
    let hidden_project = create_test_project(&db.db).await;
    let visible_project = create_test_project(&db.db).await;
    let hidden = capture_project_email(&admin_state, hidden_project, "hidden-resend").await;
    let visible = capture_project_email(&admin_state, visible_project, "visible-resend").await;
    // Let both delivery claims lapse, so a resend that reached the
    // service would take the claim over and deliver.
    db.db
        .execute(Statement::from_string(
            DatabaseBackend::Postgres,
            "UPDATE email_idempotency_keys SET lease_expires_at = now() - interval '1 second'"
                .to_string(),
        ))
        .await
        .unwrap();
    let hidden_before = emails::Entity::find_by_id(hidden)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let hidden_claim_before = delivery_claim(&db.db, hidden).await;

    let audit = Arc::new(RecordingAuditLogger::default());
    let state = with_access(
        &admin_state,
        audit.clone(),
        Some(Arc::new(HidesProject(hidden_project))),
    );
    let app = build_session_app_as(state, Role::User);

    let missing_id = Uuid::new_v4();
    let missing = app.clone().oneshot(resend(missing_id)).await.unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let mut missing = json_body(missing).await;
    let refused = app.clone().oneshot(resend(hidden)).await.unwrap();
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    let mut refused = json_body(refused).await;
    // Indistinguishable from an email that does not exist (apart from
    // when each problem was generated).
    for body in [&mut missing, &mut refused] {
        body.as_object_mut().unwrap().remove("timestamp");
    }
    assert_eq!(
        refused.to_string(),
        missing
            .to_string()
            .replace(&missing_id.to_string(), &hidden.to_string())
    );
    assert!(
        !refused.to_string().contains("example.com"),
        "the refusal must not reveal stored data: {refused}"
    );
    assert!(
        audit.recorded().is_empty(),
        "a refused resend must not be audited, got {:?}",
        audit.recorded()
    );
    let hidden_after = emails::Entity::find_by_id(hidden)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hidden_after, hidden_before, "the hidden email was touched");
    assert_eq!(
        delivery_claim(&db.db, hidden).await,
        hidden_claim_before,
        "the hidden email's delivery claim was taken over"
    );

    let resent = app.oneshot(resend(visible)).await.unwrap();
    assert_eq!(resent.status(), StatusCode::OK);
    assert_eq!(json_body(resent).await["id"], visible.to_string());
    assert_eq!(
        audit.recorded().len(),
        2,
        "a resend is audited when requested and when completed"
    );
    assert!(
        delivery_claim(&db.db, visible).await.lease_expires_at > chrono::Utc::now(),
        "the visible email's resend took its delivery claim"
    );
}

/// Resending needs a signed-in caller holding `EmailsSend`; a role
/// without it is refused before the email is looked up.
#[tokio::test]
async fn resend_requires_authentication_and_the_send_permission() {
    let Some((db, state)) = setup_test_env().await else {
        return;
    };
    let project_id = create_test_project(&db.db).await;
    let email_id = capture_project_email(&state, project_id, "permission-resend").await;

    let metadata_only = middleware::from_fn(
        |mut req: Request<Body>, next: axum::middleware::Next| async move {
            req.extensions_mut().insert(test_request_metadata());
            next.run(req).await
        },
    );
    let anonymous = routes()
        .layer(metadata_only)
        .with_state(state.clone())
        .oneshot(resend(email_id))
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    assert!(!AuthContext::new_session(test_user(), Role::Reader)
        .has_permission(&temps_authz::Permission::EmailsSend));
    let reader = build_session_app_as(state, Role::Reader)
        .oneshot(resend(email_id))
        .await
        .unwrap();
    assert_eq!(reader.status(), StatusCode::FORBIDDEN);
}

/// When the email cannot be loaded, reading or resending it answers a 500
/// Problem, not the 404 of a missing email, and the body reveals neither the
/// stored email nor the database error. Nothing is audited for the resend.
#[tokio::test]
async fn a_failed_email_lookup_answers_500_without_revealing_the_email() {
    let Some((db, admin_state)) = setup_test_env().await else {
        return;
    };
    let project_id = create_test_project(&db.db).await;
    let email_id = capture_project_email(&admin_state, project_id, "lookup-failure").await;
    // Break the lookup in this test's own database only: every test runs in
    // a database (or schema) of its own, so this rename touches nothing else.
    db.db
        .execute(Statement::from_string(
            DatabaseBackend::Postgres,
            "ALTER TABLE emails RENAME TO emails_unavailable".to_string(),
        ))
        .await
        .unwrap();
    let audit = Arc::new(RecordingAuditLogger::default());
    let app = build_session_app(with_access(&admin_state, audit.clone(), None));

    for (operation, request) in [
        ("read", get(&format!("/emails/{email_id}"))),
        ("resend", resend(email_id)),
    ] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{operation}"
        );
        assert!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.contains("problem+json")),
            "{operation} must answer Problem Details"
        );
        let problem = json_body(response).await;
        assert_eq!(
            problem["type"], "https://temps.sh/probs/internal-server-error",
            "{operation}: {problem}"
        );
        assert_eq!(
            problem["error_code"], "INTERNAL_SERVER_ERROR",
            "{operation}"
        );
        assert_eq!(problem["title"], "Internal Server Error", "{operation}");
        assert_eq!(
            problem["detail"],
            format!("Could not load email {email_id}"),
            "{operation}"
        );
        let body = problem.to_string();
        for stored in [
            "recipient@test.com",
            "not-set-up.example.com",
            "<p>Test</p>",
        ] {
            assert!(
                !body.contains(stored),
                "{operation} revealed {stored}: {body}"
            );
        }
        assert!(
            !body.contains("emails"),
            "{operation} revealed the database error: {body}"
        );
    }
    assert!(
        audit.recorded().is_empty(),
        "a resend that could not load its email must not be audited, got {:?}",
        audit.recorded()
    );
}

fn build_mock_db_state(audit_service: Arc<dyn AuditLogger>) -> Arc<AppState> {
    build_state_on(
        sea_orm::MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        audit_service,
    )
}

fn build_state_on(
    db: sea_orm::DatabaseConnection,
    audit_service: Arc<dyn AuditLogger>,
) -> Arc<AppState> {
    let db = Arc::new(db);
    let encryption_service = create_test_encryption_service();
    let provider_service = Arc::new(crate::services::ProviderService::new(
        db.clone(),
        encryption_service,
    ));
    let domain_service = Arc::new(crate::services::DomainService::new(
        db.clone(),
        provider_service.clone(),
    ));
    let server_config = Arc::new(temps_config::ServerConfig {
        address: "0.0.0.0:3000".to_string(),
        database_url: "postgres://localhost/test".to_string(),
        tls_address: None,
        console_address: "0.0.0.0:3001".to_string(),
        console_admin_address: None,
        console_ingress_address: None,
        admin_allowed_ips: Vec::new(),
        admin_allowed_hosts: Vec::new(),
        admin_trust_forwarded_for: false,
        data_dir: std::path::PathBuf::from("/tmp/temps-test"),
        auth_secret: "test-secret".to_string(),
        encryption_key: "test-encryption-key-32bytes!!!!!".to_string(),
        api_base_url: "http://localhost:3000".to_string(),
        postgres_max_connections: None,
        postgres_min_connections: None,
        postgres_connect_timeout_secs: None,
        postgres_acquire_timeout_secs: None,
        postgres_idle_timeout_secs: None,
        postgres_max_lifetime_secs: None,
        clickhouse_url: None,
        clickhouse_database: None,
        clickhouse_user: None,
        clickhouse_password: None,
        docker_extra_networks: Vec::new(),
    });
    let config_service = Arc::new(temps_config::ConfigService::new(server_config, db.clone()));
    let tracking_setup_service = Arc::new(crate::services::TrackingSetupService::new(
        provider_service.clone(),
        db.clone(),
    ));
    let tracking_service = Arc::new(crate::services::TrackingService::with_base_url(
        db.clone(),
        config_service.clone(),
        "http://localhost:3000".to_string(),
    ));
    let suppression_service = Arc::new(crate::services::SuppressionService::new(db.clone()));
    let email_service = Arc::new(crate::services::EmailService::new(
        db,
        provider_service.clone(),
        domain_service.clone(),
        tracking_service.clone(),
        suppression_service,
    ));
    let validation_service = Arc::new(crate::services::ValidationService::new(
        crate::services::ValidationConfig::default(),
    ));

    Arc::new(AppState {
        provider_service,
        domain_service,
        email_service,
        validation_service,
        tracking_service,
        audit_service,
        project_access_checker: None,
        dns_provider_service: None,
        telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
        tracking_setup_service,
        config_service,
    })
}

#[tokio::test]
async fn send_email_rejects_malformed_recipients_with_400_before_audit_or_delivery() {
    // FailingAuditLogger ensures malformed requests are rejected with 400
    // before any audit write, DB storage, or provider delivery attempt.
    let state = build_mock_db_state(Arc::new(FailingAuditLogger));
    let app = build_session_app_as(state, Role::Admin);

    let cases = [
        (
            serde_json::json!({
                "from": "hi@mail.example.com",
                "to": ["nope"],
                "subject": "s",
                "text": "t"
            }),
            "to recipient address at position 1",
        ),
        (
            serde_json::json!({
                "from": "hi@mail.example.com",
                "to": ["valid@example.net", "@@"],
                "subject": "s",
                "text": "t"
            }),
            "to recipient address at position 2",
        ),
        (
            serde_json::json!({
                "from": "hi@mail.example.com",
                "to": [""],
                "subject": "s",
                "text": "t"
            }),
            "to",
        ),
        (
            serde_json::json!({
                "from": "hi@mail.example.com",
                "to": ["valid@example.net"],
                "cc": ["bad-cc"],
                "subject": "s",
                "text": "t"
            }),
            "cc recipient address at position 1",
        ),
        (
            serde_json::json!({
                "from": "hi@mail.example.com",
                "to": ["valid@example.net"],
                "bcc": ["bad-bcc@"],
                "subject": "s",
                "text": "t"
            }),
            "bcc recipient address at position 1",
        ),
        (
            serde_json::json!({
                "from": "hi@mail.example.com",
                "to": ["valid@example.net"],
                "reply_to": "not-an-email",
                "subject": "s",
                "text": "t"
            }),
            "reply_to",
        ),
        (
            serde_json::json!({
                "from": "hi@mail.example.com",
                "to": [" valid@example.net\n"],
                "subject": "s",
                "text": "t"
            }),
            "to",
        ),
        (
            serde_json::json!({
                "from": "hi@mail.example.com",
                "to": ["valid@example.net"],
                "in_reply_to": "<nope@example.net>\r\nBcc: other@example.net",
                "subject": "s",
                "text": "t"
            }),
            "in_reply_to",
        ),
        (
            serde_json::json!({
                "from": "hi@mail.example.com",
                "to": ["valid@example.net"],
                "references": ["<a@example.net>", "nope"],
                "subject": "s",
                "text": "t"
            }),
            "references entry 2",
        ),
    ];

    for (payload, expected_needle) in cases {
        let request = Request::builder()
            .method("POST")
            .uri("/emails")
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for payload {payload}"
        );
        let body = json_body(response).await;
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains(expected_needle),
            "expected problem detail to mention '{expected_needle}', got: {body}"
        );
        // The refused address itself is never repeated back.
        for refused in ["nope", "@@", "bad-cc", "bad-bcc@", "not-an-email"] {
            assert!(
                !detail.contains(refused),
                "detail repeats '{refused}': {body}"
            );
        }
    }
}

/// A valid send whose only file is `encoded`.
fn email_with_file(filename: &str, encoded: &str) -> String {
    serde_json::json!({
        "from": "hi@mail.example.com",
        "to": ["valid@example.net"],
        "subject": "s",
        "text": "t",
        "attachments": [
            { "filename": filename, "content_type": "text/plain", "content": encoded }
        ],
    })
    .to_string()
}

fn post_email(body: Body, content_length: Option<usize>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri("/emails")
        .header("content-type", "application/json");
    if let Some(length) = content_length {
        request = request.header("content-length", length);
    }
    request.body(body).unwrap()
}

/// `body` in pieces, as a client sends it that does not announce its size.
fn streamed(body: String) -> Body {
    let chunks: Vec<_> = body
        .into_bytes()
        .chunks(64 * 1024)
        .map(|chunk| Ok::<_, std::io::Error>(axum::body::Bytes::copy_from_slice(chunk)))
        .collect();
    Body::from_stream(futures::stream::iter(chunks))
}

#[tokio::test]
async fn an_email_over_the_size_limit_answers_413_whether_or_not_it_says_so() {
    let app = build_session_app_as(
        build_mock_db_state(Arc::new(FailingAuditLogger)),
        Role::Admin,
    );
    let body = email_with_file("a.txt", &"A".repeat(MAX_SEND_BODY_BYTES));
    let announced = post_email(Body::empty(), Some(body.len()));
    for request in [announced, post_email(streamed(body), None)] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let problem = json_body(response).await;
        assert_eq!(problem["title"], "Email Too Large");
        assert_eq!(problem["max_bytes"], MAX_SEND_BODY_BYTES);
    }
}

#[tokio::test]
async fn a_large_email_within_the_limit_is_read() {
    // The failing audit log is the first thing after the body was accepted.
    let app = build_session_app_as(
        build_mock_db_state(Arc::new(FailingAuditLogger)),
        Role::Admin,
    );
    let body = email_with_file("a.txt", &"A".repeat(8 * 1024 * 1024));
    let length = body.len();
    for request in [
        post_email(Body::from(body.clone()), Some(length)),
        post_email(streamed(body), None),
    ] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(json_body(response).await["title"], "Audit Log Unavailable");
    }
}

#[tokio::test]
async fn a_bad_attachment_answers_400_before_audit_or_delivery() {
    let app = build_session_app_as(
        build_mock_db_state(Arc::new(FailingAuditLogger)),
        Role::Admin,
    );
    for (filename, content, expected) in [
        (
            "a.txt\r\nBcc: x@example.net",
            "aA==",
            "filename of attachment 1",
        ),
        ("a.txt", "not base64", "content of attachment 1"),
    ] {
        let body = email_with_file(filename, content);
        let length = body.len();
        let response = app
            .clone()
            .oneshot(post_email(Body::from(body), Some(length)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let detail = json_body(response).await["detail"].to_string();
        assert!(detail.contains(expected), "{detail}");
    }
}

#[tokio::test]
async fn a_body_that_is_not_an_email_is_refused_as_before() {
    let app = build_session_app_as(
        build_mock_db_state(Arc::new(FailingAuditLogger)),
        Role::Admin,
    );
    for (body, status) in [
        ("{", StatusCode::BAD_REQUEST),
        ("{}", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let response = app
            .clone()
            .oneshot(post_email(Body::from(body), Some(body.len())))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
}

#[tokio::test]
async fn a_caller_who_may_not_send_is_refused_before_the_body_is_read() {
    let app = build_session_app_as(
        build_mock_db_state(Arc::new(FailingAuditLogger)),
        Role::Reader,
    );
    let unread = Body::from_stream(futures::stream::poll_fn(
        |_| -> std::task::Poll<Option<Result<axum::body::Bytes, std::io::Error>>> {
            panic!("the body was read")
        },
    ));
    let response = app.oneshot(post_email(unread, None)).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test(start_paused = true)]
async fn a_large_email_waits_for_its_turn_and_a_small_one_does_not() {
    let state = build_mock_db_state(Arc::new(FailingAuditLogger));
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(state.email_service.large_send_permit().await.unwrap());
    }
    let app = build_session_app_as(state, Role::Admin);
    let body = email_with_file("a.txt", "aA==");
    let length = body.len();

    let response = app
        .clone()
        .oneshot(post_email(streamed(body.clone()), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().contains_key("retry-after"));

    let small = post_email(Body::from(body.clone()), Some(length));
    let response = app.clone().oneshot(small).await.unwrap();
    assert_eq!(json_body(response).await["title"], "Audit Log Unavailable");

    held.pop();
    let response = app.oneshot(post_email(streamed(body), None)).await.unwrap();
    assert_eq!(json_body(response).await["title"], "Audit Log Unavailable");
}

/// The row [`EmailService::outline`] reads for `email`.
fn outline_row(
    email: &temps_entities::emails::Model,
) -> std::collections::BTreeMap<String, sea_orm::Value> {
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Iterable};
    let model = email.clone().into_active_model();
    temps_entities::emails::Column::iter()
        .map(|column| {
            let value = model.get(column).into_value().expect("set");
            (sea_orm::IdenStatic::as_str(&column).to_string(), value)
        })
        .chain([("content_bytes".to_string(), 1i64.into())])
        .collect()
}

/// Its files are read into memory again, so a resend takes a place too.
#[tokio::test(start_paused = true)]
async fn a_resend_with_files_waits_for_its_turn_and_one_without_does_not() {
    let stored = |attachments| temps_entities::emails::Model {
        id: uuid::Uuid::new_v4(),
        domain_id: None,
        project_id: None,
        from_address: "hi@mail.example.com".to_string(),
        from_name: None,
        to_addresses: serde_json::json!(["valid@example.net"]),
        cc_addresses: None,
        bcc_addresses: None,
        reply_to: None,
        subject: "s".to_string(),
        html_body: None,
        tracked_html_body: None,
        text_body: Some("t".to_string()),
        headers: None,
        in_reply_to: None,
        reference_ids: None,
        attachments,
        tags: None,
        status: "captured".to_string(),
        provider_message_id: None,
        error_message: None,
        sent_at: None,
        created_at: chrono::Utc::now(),
        provider_id: None,
        attempt_count: None,
        delivery_attempts: None,
        track_opens: false,
        track_clicks: false,
        open_count: 0,
        click_count: 0,
        first_opened_at: None,
        first_clicked_at: None,
    };
    let files = serde_json::json!([{
        "filename": "a.txt", "content_type": "text/plain", "size_bytes": 3, "sha256": "x"
    }]);
    for (attachments, status, expected) in [
        (
            Some(files.clone()),
            "captured",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        // Refused at once: waiting could not change the answer.
        (Some(files), "sent", StatusCode::CONFLICT),
        (None, "captured", StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let mut email = stored(attachments);
        email.status = status.to_string();
        // Only the email itself can be read; whatever comes after it fails.
        let db = sea_orm::MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[outline_row(&email)], [outline_row(&email)]])
            .append_query_results([[email.clone()]])
            .into_connection();
        let state = build_state_on(db, Arc::new(MockAuditLogger));
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(state.email_service.large_send_permit().await.unwrap());
        }
        let request = Request::builder()
            .method("POST")
            .uri(format!("/emails/{}/resend", email.id))
            .body(Body::empty())
            .unwrap();
        let response = build_session_app_as(state, Role::Admin)
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        assert_eq!(
            response.headers().contains_key("retry-after"),
            expected == StatusCode::SERVICE_UNAVAILABLE
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_body_that_stops_arriving_answers_408_and_gives_its_place_back() {
    let state = build_mock_db_state(Arc::new(FailingAuditLogger));
    let service = state.email_service.clone();
    let app = build_session_app_as(state, Role::Admin);
    let stalled = Body::from_stream(futures::stream::pending::<
        Result<axum::body::Bytes, std::io::Error>,
    >());
    let response = app.oneshot(post_email(stalled, None)).await.unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(json_body(response).await["title"], "Email Upload Too Slow");
    let mut places = Vec::new();
    for _ in 0..4 {
        places.push(service.large_send_permit().await.unwrap());
    }
}

#[tokio::test]
async fn the_sent_email_lists_the_names_and_sizes_of_its_files() {
    let Some((_db, state)) = setup_test_env_with_audit(Arc::new(MockAuditLogger)).await else {
        return;
    };
    let app = build_session_app(state);
    let body = email_with_file("notes.txt", "aGVsbG8=");
    let length = body.len();
    let response = app
        .clone()
        .oneshot(post_email(Body::from(body), Some(length)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let sent = json_body(response).await;
    let response = app
        .oneshot(get(&format!("/emails/{}", sent["id"].as_str().unwrap())))
        .await
        .unwrap();
    assert_eq!(
        json_body(response).await["attachments"],
        serde_json::json!([{
            "filename": "notes.txt",
            "content_type": "text/plain",
            "content_id": null,
            "size_bytes": 5,
        }])
    );
}
