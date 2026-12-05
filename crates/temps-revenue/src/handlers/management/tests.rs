// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use temps_authz::{AuthContext, Role};
use temps_entities::users;

fn test_user(id: i32) -> users::Model {
    let now = Utc::now();
    users::Model {
        id,
        name: "Test User".to_string(),
        email: format!("user{}@example.com", id),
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
        created_at: now,
        updated_at: now,
    }
}

#[test]
fn global_revenue_gate_allows_instance_admin() {
    let auth = AuthContext::new_session(test_user(1), Role::Admin);
    assert!(require_instance_admin_for_global_revenue(&auth, "global MRR").is_ok());
}

#[test]
fn global_revenue_gate_rejects_regular_user_with_403() {
    let auth = AuthContext::new_session(test_user(2), Role::User);
    // The user role holds ProjectsRead, which is exactly why the old
    // guard alone let it read install-wide financials.
    assert!(auth.has_permission(&temps_authz::Permission::ProjectsRead));
    let problem = require_instance_admin_for_global_revenue(&auth, "global MRR")
        .expect_err("a regular user must not read install-wide revenue");
    assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
}

// ---- integration writes, through the router

use std::sync::Mutex;

use axum::body::Body;
use axum::http::Request;
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};
use temps_entities::deployment_tokens::DeploymentTokenPermission;
use temps_entities::revenue_integrations;
use tower::ServiceExt;

use crate::providers::ProviderRegistry;

const PROJECT: i32 = 42;
const SECRET: &str = "whsec_handler_test_secret";

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<(String, String)>>);

#[async_trait::async_trait]
impl AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::audit::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        let body = operation.serialize()?;
        self.0
            .lock()
            .unwrap()
            .push((operation.operation_type(), body));
        Ok(())
    }
}

/// Answers "no access" for every user.
struct DenyAll;

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for DenyAll {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(false)
    }
}

fn encryption() -> Arc<temps_core::EncryptionService> {
    Arc::new(
        temps_core::EncryptionService::new(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap(),
    )
}

fn row(id: i32, ciphertext: &str) -> revenue_integrations::Model {
    revenue_integrations::Model {
        id,
        project_id: PROJECT,
        provider: "stripe".to_string(),
        webhook_path_token: "token".to_string(),
        webhook_signing_secret_encrypted: ciphertext.to_string(),
        status: "pending".to_string(),
        last_event_at: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        config: None,
    }
}

fn empty_db() -> DatabaseConnection {
    MockDatabase::new(DatabaseBackend::Postgres).into_connection()
}

fn app(
    db: DatabaseConnection,
    audit: Arc<RecordingAudit>,
    checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
) -> Router {
    let db = Arc::new(db);
    let integrations = Arc::new(RevenueIntegrationService::new(
        db.clone(),
        encryption(),
        ProviderRegistry::default_registry(),
    ));
    configure_management_routes().with_state(Arc::new(ManagementState::new(
        integrations.clone(),
        Arc::new(RevenueAnalyticsService::new(db.clone())),
        Arc::new(RevenueImportService::new(db, integrations)),
        audit,
        checker,
    )))
}

async fn send(
    app: Router,
    uri: &str,
    body: &str,
    auth: Option<AuthContext>,
) -> (StatusCode, String, serde_json::Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    request.extensions_mut().insert(RequestMetadata {
        ip_address: "203.0.113.9".to_string(),
        user_agent: "test".to_string(),
        headers: http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://cp.example.com".to_string(),
        scheme: "https".to_string(),
        host: "cp.example.com".to_string(),
        is_secure: true,
    });
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, content_type, json)
}

fn create_uri() -> String {
    format!("/projects/{PROJECT}/revenue/integrations")
}

fn secret_uri(id: i32) -> String {
    format!("/projects/{PROJECT}/revenue/integrations/{id}/update-secret")
}

fn secret_body() -> String {
    format!(r#"{{"signing_secret":"{SECRET}"}}"#)
}

fn admin() -> AuthContext {
    AuthContext::new_session(test_user(1), Role::Admin)
}

#[tokio::test]
async fn integration_writes_require_authentication() {
    for (uri, body) in [
        (create_uri(), r#"{"provider":"stripe"}"#.to_string()),
        (secret_uri(1), secret_body()),
    ] {
        let (status, _, _) = send(app(empty_db(), Arc::default(), None), &uri, &body, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
    }
}

#[tokio::test]
async fn integration_writes_are_confined_to_the_callers_permission_and_project() {
    // A reader, a user without access to the project, and a full-access
    // deployment token of another project.
    let reader = AuthContext::new_session(test_user(2), Role::Reader);
    let outsider = AuthContext::new_session(test_user(3), Role::User);
    let other_project_token = AuthContext::new_deployment_token(
        PROJECT + 1,
        None,
        None,
        1,
        "deploy".to_string(),
        vec![DeploymentTokenPermission::FullAccess],
    );
    for auth in [reader, outsider, other_project_token] {
        for (uri, body) in [
            (create_uri(), r#"{"provider":"stripe"}"#.to_string()),
            (secret_uri(1), secret_body()),
            (
                format!("/projects/{PROJECT}/revenue/integrations/1/rotate-token"),
                String::new(),
            ),
        ] {
            let audit = Arc::<RecordingAudit>::default();
            let (status, _, _) = send(
                app(empty_db(), audit.clone(), Some(Arc::new(DenyAll))),
                &uri,
                &body,
                Some(auth.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri} as {:?}", auth.source);
            assert!(audit.0.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn creating_without_a_secret_answers_the_url_and_audits_it_as_waiting() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<revenue_integrations::Model>::new()])
        .append_query_results(vec![vec![row(5, "")]])
        .into_connection();
    let audit = Arc::<RecordingAudit>::default();
    let (status, _, json) = send(
        app(db, audit.clone(), None),
        &create_uri(),
        r#"{"provider":"stripe"}"#,
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json["status"], "awaiting_secret");
    assert_eq!(json["has_secret"], false);
    assert_eq!(json["webhook_path"], "/webhooks/revenue/stripe/token");
    let records = audit.0.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, "REVENUE_INTEGRATION_CREATED");
    assert!(
        records[0].1.contains(r#""has_secret":false"#),
        "{}",
        records[0].1
    );
}

#[tokio::test]
async fn repeating_a_create_without_a_secret_resumes_with_200_and_no_audit() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![row(5, "")]])
        .into_connection();
    let audit = Arc::<RecordingAudit>::default();
    let (status, _, json) = send(
        app(db, audit.clone(), None),
        &create_uri(),
        r#"{"provider":"stripe","signing_secret":null}"#,
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["id"], 5);
    assert!(audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_one_shot_create_still_works_and_never_echoes_the_secret() {
    let ciphertext = encryption().encrypt_string(SECRET).unwrap();
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<revenue_integrations::Model>::new()])
        .append_query_results(vec![vec![row(5, &ciphertext)]])
        .into_connection();
    let audit = Arc::<RecordingAudit>::default();
    let (status, _, json) = send(
        app(db, audit.clone(), None),
        &create_uri(),
        &format!(r#"{{"provider":"stripe","signing_secret":"{SECRET}"}}"#),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json["status"], "pending");
    assert_eq!(json["has_secret"], true);
    let records = audit.0.lock().unwrap();
    for text in [json.to_string(), records[0].1.clone()] {
        assert!(!text.contains(SECRET), "{text}");
        assert!(!text.contains(&ciphertext), "{text}");
    }
}

#[tokio::test]
async fn setting_the_first_secret_is_audited_without_it() {
    let ciphertext = encryption().encrypt_string(SECRET).unwrap();
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![row(5, "")]])
        .append_query_results(vec![vec![row(5, &ciphertext)]])
        .into_connection();
    let audit = Arc::<RecordingAudit>::default();
    let (status, _, json) = send(
        app(db, audit.clone(), None),
        &secret_uri(5),
        &secret_body(),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["status"], "pending");
    assert_eq!(json["has_secret"], true);
    let records = audit.0.lock().unwrap();
    assert_eq!(records[0].0, "REVENUE_INTEGRATION_SECRET_ROTATED");
    assert!(
        records[0].1.contains(r#""first_secret":true"#),
        "{}",
        records[0].1
    );
    assert!(!records[0].1.contains(SECRET));
    assert!(!json.to_string().contains(SECRET));
}

#[tokio::test]
async fn errors_are_problem_details() {
    // Blank secret on create and on update, duplicate, and not found.
    let blank = r#"{"provider":"stripe","signing_secret":"  "}"#;
    let (status, content_type, json) = send(
        app(empty_db(), Arc::default(), None),
        &create_uri(),
        blank,
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(content_type.contains("problem+json"), "{content_type}");
    assert_eq!(json["title"], "Validation Error");

    let (status, _, _) = send(
        app(empty_db(), Arc::default(), None),
        &secret_uri(5),
        r#"{"signing_secret":"\n"}"#,
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let waiting = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![row(5, "")]])
        .into_connection();
    let (status, _, json) = send(
        app(waiting, Arc::default(), None),
        &create_uri(),
        &format!(r#"{{"provider":"stripe","signing_secret":"{SECRET}"}}"#),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let detail = json["detail"].as_str().unwrap();
    assert!(
        detail.contains("id 5") && detail.contains("waiting"),
        "{detail}"
    );

    let missing = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<revenue_integrations::Model>::new()])
        .into_connection();
    let (status, _, json) = send(
        app(missing, Arc::default(), None),
        &secret_uri(99),
        &secret_body(),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(json["detail"].as_str().unwrap().contains("99"));
}
