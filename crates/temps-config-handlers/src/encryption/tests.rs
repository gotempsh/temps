// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};
use std::sync::Mutex;
use temps_core::{
    EncryptionService, SensitiveActionAuthorizationError, SensitiveActionDecision,
    SensitiveActionPrincipal,
};
use tower::ServiceExt;

const STATUS: &str = "/settings/encryption";
const START: &str = "/settings/encryption/data-keys";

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
            .unwrap()
            .push((operation.operation_type(), operation.serialize()?));
        Ok(())
    }
}

/// Allows the action, or asks for a second factor.
struct Policy(bool);

#[async_trait::async_trait]
impl SensitiveActionAuthorizer for Policy {
    async fn authorize(
        &self,
        action: &SensitiveAction,
        _: &SensitiveActionPrincipal,
    ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
        assert_eq!(action, &SensitiveAction::UseDataKeys);
        Ok(if self.0 {
            SensitiveActionDecision::Allow
        } else {
            SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false,
            }
        })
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
        mfa_enabled: true,
        mfa_recovery_codes: None,
        oidc_subject: None,
        oidc_provider_id: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn admin() -> temps_auth::AuthContext {
    temps_auth::AuthContext::new_persisted_session(user(), temps_auth::Role::Admin, 42)
}

fn with_only(permission: temps_auth::Permission) -> temps_auth::AuthContext {
    temps_auth::AuthContext::new_api_key(user(), None, Some(vec![permission]), "key".into(), 7)
}

fn app(db: Arc<DatabaseConnection>, audit: Arc<RecordingAudit>, allowed: bool) -> Router {
    let encryption =
        Arc::new(EncryptionService::new("12345678901234567890123456789012").expect("a key"));
    let provider = Arc::new(encryption.local_key_provider());
    configure_encryption_routes().with_state(Arc::new(EncryptionHandlerState {
        db: db.clone(),
        data_keys: Arc::new(DataKeys::new(db, encryption, provider)),
        audit_service: audit,
        sensitive_action_authorizer: Arc::new(Policy(allowed)),
    }))
}

fn no_database() -> Arc<DatabaseConnection> {
    Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection())
}

async fn send(
    app: Router,
    method: &str,
    uri: &str,
    auth: Option<temps_auth::AuthContext>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    request.extensions_mut().insert(RequestMetadata {
        ip_address: "203.0.113.9".to_string(),
        user_agent: "encryption-test".to_string(),
        headers: HeaderMap::new(),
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
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

#[tokio::test]
async fn nobody_reads_or_starts_anything_without_the_permission() {
    let audit = Arc::new(RecordingAudit::default());
    for (method, uri) in [("GET", STATUS), ("POST", START)] {
        let (status, _) = send(app(no_database(), audit.clone(), true), method, uri, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
    for (method, uri, permission) in [
        ("GET", STATUS, temps_auth::Permission::ProjectsRead),
        ("POST", START, temps_auth::Permission::SettingsRead),
    ] {
        let auth = Some(with_only(permission));
        let (status, body) = send(app(no_database(), audit.clone(), true), method, uri, auth).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert!(body.get("title").is_some(), "Problem Details: {body}");
    }
    assert!(audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn starting_needs_a_recent_second_factor() {
    let audit = Arc::new(RecordingAudit::default());
    // The database is not asked: it would fail on the first query.
    let app = app(no_database(), audit.clone(), false);
    let (status, body) = send(app, "POST", START, Some(admin())).await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
    assert_eq!(body["error_code"], "STEP_UP_REQUIRED");
    assert!(audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn starting_stores_the_keys_once_and_is_audited_once() {
    let database = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            println!("Skipping: no database and no container runtime: {error:#}");
            return;
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    };
    let db = database.connection_arc();
    let audit = Arc::new(RecordingAudit::default());
    let app = || app(db.clone(), audit.clone(), true);

    // Whether this server has the right key file is not known yet.
    let (status, body) = send(app(), "POST", START, Some(admin())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["title"], "Encryption Key Not Recorded");
    let encryption =
        Arc::new(EncryptionService::new("12345678901234567890123456789012").expect("a key"));
    // An installation from before data keys, so it does not start with them.
    let salt = encryption.encrypt_string("salt").expect("it is sealed");
    database
        .execute_sql(&format!(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{salt}')"
        ))
        .await
        .expect("it is stored");
    let provider = Arc::new(encryption.local_key_provider());
    DataKeys::new(db.clone(), encryption, provider)
        .ensure_derivation_key()
        .await
        .expect("the key is recorded");

    let (status, body) = send(app(), "GET", STATUS, Some(admin())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["key_provider"], "local");
    assert_eq!(body["state"], "encryption_key");
    assert_eq!(body["reencryption"], serde_json::Value::Null);

    for _ in 0..2 {
        let (status, body) = send(app(), "POST", START, Some(admin())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], "starting");
        assert!(body["sealing_from"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')));
    }
    let records = audit.0.lock().unwrap();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].0, "DATA_KEYS_STARTED");
    assert!(records[0].1.contains("local:"), "{records:?}");
}

#[test]
fn the_state_follows_the_clock_and_the_job() {
    let now = chrono::Utc::now();
    let minute = chrono::Duration::minutes(1);
    for (from, finished, state) in [
        (None, false, StoredSecretsState::EncryptionKey),
        (Some(now + minute), false, StoredSecretsState::Starting),
        (Some(now - minute), false, StoredSecretsState::Reencrypting),
        (Some(now - minute), true, StoredSecretsState::DataKeys),
    ] {
        assert_eq!(stored_secrets_state(from, finished, now), state);
    }
}
