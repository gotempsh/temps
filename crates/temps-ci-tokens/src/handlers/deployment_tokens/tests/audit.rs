// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Creating, updating and deleting a deployment token each leave a record of
//! who did it, to which token and what changed, and never the token itself.

use super::*;
use axum::body::Body;
use axum::http::Request;
use sea_orm::{ActiveModelTrait, DatabaseBackend, DatabaseConnection, MockDatabase, Set};
use std::sync::Mutex;
use temps_entities::deployment_tokens::Model as TokenRow;
use tower::ServiceExt;

const PROJECT: i32 = 5;
const TOKEN: i32 = 9;

struct Recorded {
    operation: String,
    user_id: Option<i32>,
    ip_address: Option<String>,
    payload: String,
}

impl Recorded {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.payload).expect("the record is JSON")
    }
}

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<Recorded>>);

#[async_trait::async_trait]
impl temps_core::AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.0.lock().unwrap().push(Recorded {
            operation: operation.operation_type(),
            user_id: operation.user_id(),
            ip_address: operation.ip_address(),
            payload: operation.serialize()?,
        });
        Ok(())
    }
}

impl RecordingAudit {
    fn only(&self) -> Recorded {
        let mut records = self.0.lock().unwrap();
        assert_eq!(records.len(), 1, "exactly one record");
        records.remove(0)
    }
}

struct FailingAudit;

#[async_trait::async_trait]
impl temps_core::AuditLogger for FailingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Err(temps_core::AuditError::write(
            operation.operation_type(),
            std::io::Error::other("audit store unavailable"),
        ))
    }
}

fn row() -> TokenRow {
    let now = chrono::Utc::now();
    TokenRow {
        id: TOKEN,
        project_id: PROJECT,
        environment_id: Some(3),
        deployment_id: None,
        name: "ci".to_string(),
        token_hash: "stored-token-hash".to_string(),
        token_prefix: "dt_prefi".to_string(),
        encrypted_token: Some("stored-encrypted-token".to_string()),
        permissions: Some(serde_json::json!(["analytics:read"])),
        is_active: true,
        expires_at: None,
        rotated_at: None,
        last_used_at: None,
        created_at: now,
        updated_at: now,
        created_by: Some(42),
        sandbox_id: None,
        auto_injected: false,
        managed_purpose: None,
    }
}

/// A signed-in browser session: deleting a token asks for one.
fn session(user_id: i32) -> AuthContext {
    let mut user = auth_with(Role::Admin).user.expect("a session has a user");
    user.id = user_id;
    AuthContext::new_persisted_session(user, Role::Admin, 1)
}

async fn send(
    db: DatabaseConnection,
    audit: Arc<dyn temps_core::AuditLogger>,
    method: &str,
    uri: &str,
    body: &str,
) -> (StatusCode, serde_json::Value) {
    send_as(session(42), Arc::new(db), audit, method, uri, body).await
}

async fn send_as(
    auth: AuthContext,
    db: Arc<DatabaseConnection>,
    audit: Arc<dyn temps_core::AuditLogger>,
    method: &str,
    uri: &str,
    body: &str,
) -> (StatusCode, serde_json::Value) {
    let state = Arc::new(DeploymentTokenAppState {
        deployment_token_service: Arc::new(DeploymentTokenService::new(
            db,
            Arc::new(temps_core::EncryptionService::new_from_password(
                "test-only-key",
            )),
        )),
        audit_service: audit,
        project_access_checker: None,
        sensitive_action_authorizer: Arc::new(AllowAll),
    });
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .extension(auth)
        .extension(RequestMetadata {
            ip_address: "203.0.113.7".to_string(),
            user_agent: "test-agent".to_string(),
            headers: Default::default(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        })
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = configure_routes()
        .with_state(state)
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn assert_no_stored_secret(payload: &str) {
    for secret in ["stored-token-hash", "stored-encrypted-token", "dt_prefi"] {
        assert!(!payload.contains(secret), "{secret} was audited: {payload}");
    }
}

#[tokio::test]
async fn creating_a_token_is_recorded_without_the_token() {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker not available, skipping test: {error}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let user = users::ActiveModel {
        name: Set("Test User".to_string()),
        email: Set("user@example.com".to_string()),
        email_verified: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("the user is stored");
    let project = temps_entities::projects::ActiveModel {
        name: Set("app".to_string()),
        slug: Set("app".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("the project is stored");

    let audit = Arc::new(RecordingAudit::default());
    let (status, body) = send_as(
        session(user.id),
        db,
        audit.clone(),
        "POST",
        &format!("/projects/{}/deployment-tokens", project.id),
        r#"{"name":"ci","permissions":["analytics:read"],"expires_at":"2999-01-01T00:00:00Z"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let recorded = audit.only();
    assert_eq!(recorded.operation, "DEPLOYMENT_TOKEN_CREATED");
    assert_eq!(recorded.user_id, Some(user.id));
    assert_eq!(recorded.ip_address.as_deref(), Some("203.0.113.7"));
    let json = recorded.json();
    assert_eq!(json["project_id"], project.id);
    assert_eq!(json["token_id"], body["id"]);
    assert_eq!(json["token_name"], "ci");
    assert_eq!(json["environment_id"], serde_json::Value::Null);
    assert_eq!(json["permissions"], serde_json::json!(["analytics:read"]));
    assert_eq!(json["expires_at"], "2999-01-01T00:00:00Z");
    let token = body["token"].as_str().expect("the token is returned once");
    let prefix = body["token_prefix"].as_str().expect("the token's prefix");
    assert!(!token.is_empty() && !prefix.is_empty());
    for secret in [token, prefix] {
        assert!(
            !recorded.payload.contains(secret),
            "the token was audited: {}",
            recorded.payload
        );
    }
}

#[tokio::test]
async fn updating_a_token_records_only_what_changed() {
    let audit = Arc::new(RecordingAudit::default());
    // Read twice: the token may do more afterwards, which is noticed under
    // the first read's lock and approved before the second.
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([
            vec![row()],
            vec![row()],
            vec![TokenRow {
                is_active: false,
                permissions: Some(serde_json::json!(["analytics:read", "kv:write"])),
                ..row()
            }],
        ])
        .into_connection();
    let (status, body) = send(
        db,
        audit.clone(),
        "PATCH",
        &format!("/projects/{PROJECT}/deployment-tokens/{TOKEN}"),
        r#"{"is_active":false,"permissions":["analytics:read","kv:write"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["is_active"], false,
        "the response is the updated token"
    );

    let recorded = audit.only();
    assert_eq!(recorded.operation, "DEPLOYMENT_TOKEN_UPDATED");
    assert_eq!(recorded.user_id, Some(42));
    let json = recorded.json();
    assert_eq!(json["project_id"], PROJECT);
    assert_eq!(json["token_id"], TOKEN);
    assert_eq!(json["token_name"], "ci");
    assert_eq!(
        json["is_active"],
        serde_json::json!({"from": true, "to": false})
    );
    assert_eq!(
        json["permissions"],
        serde_json::json!({
            "from": ["analytics:read"],
            "to": ["analytics:read", "kv:write"],
        })
    );
    for unchanged in ["name", "expires_at"] {
        assert!(json.get(unchanged).is_none(), "{unchanged}: {json}");
    }
    assert_no_stored_secret(&recorded.payload);
}

/// The console sends the whole form back: with the stored values, nothing
/// changed and nothing is recorded.
#[tokio::test]
async fn an_update_that_changes_nothing_is_not_recorded() {
    let audit = Arc::new(RecordingAudit::default());
    // Only the locked read is answered: a write would fail.
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![row()]])
        .into_connection();
    let (status, body) = send(
        db,
        audit.clone(),
        "PATCH",
        &format!("/projects/{PROJECT}/deployment-tokens/{TOKEN}"),
        r#"{"is_active":true,"permissions":["analytics:read"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn deleting_a_token_records_what_it_gave_access_to() {
    let audit = Arc::new(RecordingAudit::default());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![row()]])
        .into_connection();
    let (status, _) = send(
        db,
        audit.clone(),
        "DELETE",
        &format!("/projects/{PROJECT}/deployment-tokens/{TOKEN}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let recorded = audit.only();
    assert_eq!(recorded.operation, "DEPLOYMENT_TOKEN_DELETED");
    assert_eq!(recorded.user_id, Some(42));
    let json = recorded.json();
    assert_eq!(json["project_id"], PROJECT);
    assert_eq!(json["token_id"], TOKEN);
    assert_eq!(json["token_name"], "ci");
    assert_eq!(json["permissions"], serde_json::json!(["analytics:read"]));
    assert_eq!(json["was_active"], true);
    assert_no_stored_secret(&recorded.payload);
}

/// Two requests delete the same token: the one that removed nothing is a 404
/// and leaves no second record.
#[tokio::test]
async fn a_deletion_that_removed_nothing_is_not_recorded() {
    let audit = Arc::new(RecordingAudit::default());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<TokenRow>::new()])
        .into_connection();
    let (status, _) = send(
        db,
        audit.clone(),
        "DELETE",
        &format!("/projects/{PROJECT}/deployment-tokens/{TOKEN}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_record_does_not_fail_the_request() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([
            vec![row()],
            vec![TokenRow {
                is_active: false,
                ..row()
            }],
        ])
        .into_connection();
    let (status, body) = send(
        db,
        Arc::new(FailingAudit),
        "PATCH",
        &format!("/projects/{PROJECT}/deployment-tokens/{TOKEN}"),
        r#"{"is_active":false}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["is_active"], false);
}
