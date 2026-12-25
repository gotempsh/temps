// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Minting and revoking a node enrollment token each leave a record of who did
//! it and to which token, and never the token or its hash.

use super::*;
use axum::body::Body;
use axum::http::Request;
use sea_orm::{ActiveModelTrait, DatabaseBackend, MockDatabase, Set};
use temps_entities::node_enrollment_tokens::Model as TokenRow;
use tower::ServiceExt;

struct FailingAudit;

#[temps_core::async_trait::async_trait]
impl AuditLogger for FailingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Err(temps_core::AuditError::write(
            operation.operation_type(),
            std::io::Error::other("audit store unavailable"),
        ))
    }
}

async fn send(
    db: Arc<sea_orm::DatabaseConnection>,
    audit: Arc<dyn AuditLogger>,
    auth: temps_auth::AuthContext,
    method: &str,
    uri: &str,
    body: &str,
) -> (StatusCode, serde_json::Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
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
        .with_state(settings_test_state(db, audit))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn only(audit: &IdentityAudit) -> (String, String, serde_json::Value) {
    let records = audit.0.lock().unwrap();
    assert_eq!(records.len(), 1, "exactly one record: {records:?}");
    let (operation, payload) = records[0].clone();
    let json = serde_json::from_str(&payload).expect("the record is JSON");
    (operation, payload, json)
}

fn token_row() -> TokenRow {
    let now = chrono::Utc::now();
    TokenRow {
        id: 7,
        token_hash: "stored-token-hash".to_string(),
        max_uses: 5,
        used_count: 2,
        expires_at: now + chrono::Duration::hours(1),
        bound_node_name: Some("worker-7".to_string()),
        bound_labels: None,
        created_by_user_id: Some(1),
        revoked_at: None,
        ca_fingerprint: Some("stored-ca-fingerprint".to_string()),
        created_at: now,
        updated_at: now,
    }
}

/// The row a revoke reads, then the row it writes back.
fn revoke_db() -> Arc<sea_orm::DatabaseConnection> {
    Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                vec![token_row()],
                vec![TokenRow {
                    revoked_at: Some(chrono::Utc::now()),
                    ..token_row()
                }],
            ])
            .into_connection(),
    )
}

#[tokio::test]
async fn minting_an_enrollment_token_is_recorded_without_the_token() {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker not available, skipping test: {error}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let user = temps_entities::users::ActiveModel {
        name: Set("Test User".to_string()),
        email: Set("user@example.com".to_string()),
        email_verified: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("the user is stored");
    let audit = Arc::new(IdentityAudit::default());
    let (status, body) = send(
        db.clone(),
        audit.clone(),
        temps_auth::AuthContext::new_persisted_session(user.clone(), temps_auth::Role::Admin, 1),
        "POST",
        "/settings/enrollment-tokens",
        r#"{"max_uses":3,"ttl_secs":600,"bound_node_name":"worker-7"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (operation, payload, json) = only(&audit);
    assert_eq!(operation, "NODE_ENROLLMENT_TOKEN_MINTED");
    assert_eq!(json["context"]["user_id"], user.id);
    assert_eq!(json["context"]["ip_address"], "203.0.113.7");
    assert_eq!(json["token_id"], body["id"]);
    assert_eq!(json["max_uses"], 3);
    assert_eq!(json["bound_node_name"], "worker-7");
    assert!(json["expires_at"].is_string(), "{json}");
    let token = body["token"].as_str().expect("the token is returned once");
    assert!(!token.is_empty());
    for secret in [token.to_string(), sha256_hex(token)] {
        assert!(
            !payload.contains(&secret),
            "the token was audited: {payload}"
        );
    }
}

#[tokio::test]
async fn revoking_an_enrollment_token_is_recorded_without_its_hash() {
    let audit = Arc::new(IdentityAudit::default());
    let auth = guard_principal(temps_auth::Role::Admin);
    let actor = auth.user_id();
    let (status, body) = send(
        revoke_db(),
        audit.clone(),
        auth,
        "DELETE",
        "/settings/enrollment-tokens/7",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (operation, payload, json) = only(&audit);
    assert_eq!(operation, "NODE_ENROLLMENT_TOKEN_REVOKED");
    assert_eq!(json["context"]["user_id"], actor);
    assert_eq!(json["token_id"], 7);
    assert_eq!(json["used_count"], 2);
    assert_eq!(json["max_uses"], 5);
    assert_eq!(json["bound_node_name"], "worker-7");
    assert!(!payload.contains("stored-token-hash"), "{payload}");
}

/// The token was revoked before: asking again succeeds, and does not name
/// whoever asked as the one who revoked it.
#[tokio::test]
async fn revoking_a_revoked_enrollment_token_records_nothing() {
    let revoked = TokenRow {
        revoked_at: Some(chrono::Utc::now()),
        ..token_row()
    };
    let audit = Arc::new(IdentityAudit::default());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![revoked], vec![]])
        .into_connection();
    let (status, body) = send(
        Arc::new(db),
        audit.clone(),
        guard_principal(temps_auth::Role::Admin),
        "DELETE",
        "/settings/enrollment-tokens/7",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_unknown_enrollment_token_is_a_404_and_is_not_recorded() {
    let audit = Arc::new(IdentityAudit::default());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<TokenRow>::new()])
        .into_connection();
    let (status, _) = send(
        Arc::new(db),
        audit.clone(),
        guard_principal(temps_auth::Role::Admin),
        "DELETE",
        "/settings/enrollment-tokens/7",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_record_does_not_fail_the_revocation() {
    let (status, body) = send(
        revoke_db(),
        Arc::new(FailingAudit),
        guard_principal(temps_auth::Role::Admin),
        "DELETE",
        "/settings/enrollment-tokens/7",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
