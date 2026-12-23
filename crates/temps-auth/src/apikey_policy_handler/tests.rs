// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::apikey_service::ApiKeyService;
use axum::body::Body;
use axum::http::Request;
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase, MockExecResult};
use std::sync::Mutex;
use temps_authz::{AuthContext, Permission, Role};
use tower::ServiceExt;

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<(String, String)>>);

#[async_trait::async_trait]
impl temps_core::AuditLogger for RecordingAudit {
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

fn key_with(permissions: Vec<Permission>) -> AuthContext {
    AuthContext::new_api_key(user(), None, Some(permissions), "narrow".to_string(), 7)
}

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "203.0.113.9".to_string(),
        user_agent: "policy-test".to_string(),
        headers: axum::http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://cp.example.com".to_string(),
        scheme: "https".to_string(),
        host: "cp.example.com".to_string(),
        is_secure: true,
    }
}

async fn send(
    db: DatabaseConnection,
    audit: Arc<RecordingAudit>,
    (method, uri): (&str, &str),
    body: serde_json::Value,
    auth: Option<AuthContext>,
) -> (StatusCode, serde_json::Value) {
    let app = configure_credential_policy_routes().with_state(Arc::new(ApiKeyState {
        api_key_service: Arc::new(ApiKeyService::new(Arc::new(db))),
        telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
        audit_service: audit,
        sensitive_action_authorizer: Arc::new(AllowAuthorizer),
        agent_key_listener: None,
    }));
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    request.extensions_mut().insert(metadata());
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

const GET: (&str, &str) = ("GET", "/api-keys/policy");
const PUT: (&str, &str) = ("PUT", "/api-keys/policy");
const REPORT: (&str, &str) = ("GET", "/api-keys/policy/report");

fn ninety_days() -> serde_json::Value {
    serde_json::json!({
        "max_lifetime_days": 90, "require_expiry": true, "unused_warning_days": 60
    })
}

fn empty_db() -> DatabaseConnection {
    MockDatabase::new(DatabaseBackend::Postgres).into_connection()
}

/// The database holds nothing, so a request that got past its guard would
/// fail with 500 instead.
#[tokio::test]
async fn every_endpoint_is_guarded_before_the_database_is_read() {
    let audit = Arc::new(RecordingAudit::default());
    for route in [GET, PUT, REPORT] {
        let (status, _) = send(empty_db(), audit.clone(), route, ninety_days(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{route:?}");
        let narrow = key_with(vec![Permission::ProjectsRead]);
        let (status, _) = send(
            empty_db(),
            audit.clone(),
            route,
            ninety_days(),
            Some(narrow),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{route:?}");
    }
    // A member who may use API keys neither changes the policy nor sees
    // everyone's credentials, nor does a key holding only the permissions.
    for auth in [
        session(Role::User),
        key_with(vec![Permission::ApiKeysRead, Permission::SettingsWrite]),
    ] {
        for route in [PUT, REPORT] {
            let (status, body) = send(
                empty_db(),
                audit.clone(),
                route,
                ninety_days(),
                Some(auth.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{route:?}: {body}");
            assert!(body.get("title").is_some(), "Problem Details: {body}");
        }
    }
    assert!(audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_member_can_read_the_limits_their_next_key_has_to_meet() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<temps_entities::settings::Model>::new()])
        .into_connection();
    let (status, body) = send(
        db,
        Arc::default(),
        GET,
        serde_json::Value::Null,
        Some(session(Role::User)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["max_lifetime_days"], serde_json::Value::Null);
    assert_eq!(body["require_expiry"], false);
    assert_eq!(body["unused_warning_days"], 90);
}

#[tokio::test]
async fn a_change_is_stored_and_audited_with_before_and_after() {
    let stored = temps_entities::settings::Model {
        id: 1,
        data: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![stored.clone()], vec![stored]])
        .append_exec_results([MockExecResult {
            last_insert_id: 1,
            rows_affected: 1,
        }])
        .into_connection();
    let audit = Arc::new(RecordingAudit::default());
    let (status, body) = send(
        db,
        audit.clone(),
        PUT,
        ninety_days(),
        Some(session(Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, ninety_days());
    let records = audit.0.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, "CREDENTIAL_POLICY_UPDATED");
    assert!(
        records[0].1.contains("\"max_lifetime_days\":null"),
        "{}",
        records[0].1
    );
    assert!(
        records[0].1.contains("\"max_lifetime_days\":90"),
        "{}",
        records[0].1
    );
}

/// An audit log that records only once it is let through.
struct GatedAudit {
    gate: tokio::sync::Notify,
    recorded: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl temps_core::AuditLogger for GatedAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.gate.notified().await;
        self.recorded
            .lock()
            .expect("audit recorder")
            .push(operation.operation_type());
        Ok(())
    }
}

/// A client that goes away after the policy was stored (its request future
/// is dropped) must not leave the change without its audit entry.
#[tokio::test]
async fn a_change_is_audited_after_its_caller_stops_waiting() {
    let stored = temps_entities::settings::Model {
        id: 1,
        data: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![stored.clone()], vec![stored]])
        .append_exec_results([MockExecResult {
            last_insert_id: 1,
            rows_affected: 1,
        }])
        .into_connection();
    let audit = Arc::new(GatedAudit {
        gate: tokio::sync::Notify::new(),
        recorded: Mutex::new(Vec::new()),
    });
    let caller = store_and_audit(
        Arc::new(ApiKeyService::new(Arc::new(db))),
        audit.clone(),
        AuditContext {
            user_id: 1,
            ip_address: None,
            user_agent: "policy-test".to_string(),
        },
        CredentialPolicy {
            max_lifetime_days: Some(90),
            ..CredentialPolicy::default()
        },
        None,
    );
    // The client disconnects while the audit entry is being written.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), caller)
            .await
            .is_err(),
        "the audit is still held back, so the caller cannot have finished"
    );
    assert!(audit.recorded.lock().unwrap().is_empty());

    audit.gate.notify_one();
    for _ in 0..200 {
        if !audit.recorded.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        *audit.recorded.lock().unwrap(),
        ["CREDENTIAL_POLICY_UPDATED"],
        "the change was stored, so it must be audited although nobody waits for it"
    );
}

#[tokio::test]
async fn a_limit_of_no_days_is_a_400_and_writes_nothing() {
    let audit = Arc::new(RecordingAudit::default());
    let (status, body) = send(
        empty_db(),
        audit.clone(),
        PUT,
        serde_json::json!({
            "max_lifetime_days": 0, "require_expiry": false, "unused_warning_days": null
        }),
        Some(session(Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("max_lifetime_days"),
        "{body}"
    );
    assert!(audit.0.lock().unwrap().is_empty());
}

/// Another administrator stored a 30-day limit after this one read "no
/// limit" and changed only the warning: writing would put "no limit" back.
#[tokio::test]
async fn a_change_made_from_an_old_read_is_a_409_and_writes_nothing() {
    let stored = temps_entities::settings::Model {
        id: 1,
        data: serde_json::json!({"credential_policy": {
            "max_lifetime_days": 30, "require_expiry": false, "unused_warning_days": 90
        }}),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![stored]])
        .into_connection();
    let audit = Arc::new(RecordingAudit::default());
    let (status, body) = send(
        db,
        audit.clone(),
        PUT,
        serde_json::json!({
            "max_lifetime_days": null, "require_expiry": false, "unused_warning_days": 30,
            "replaces": {
                "max_lifetime_days": null, "require_expiry": false, "unused_warning_days": 90
            }
        }),
        Some(session(Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["type"], "https://temps.sh/probs/credential-policy-changed",
        "{body}"
    );
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("max_lifetime_days 30"),
        "{body}"
    );
    assert!(audit.0.lock().unwrap().is_empty());
}

/// The same change made from what is stored goes through.
#[tokio::test]
async fn a_change_made_from_the_stored_limits_is_stored() {
    let stored = temps_entities::settings::Model {
        id: 1,
        data: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![stored.clone()], vec![stored]])
        .append_exec_results([MockExecResult {
            last_insert_id: 1,
            rows_affected: 1,
        }])
        .into_connection();
    let mut request = ninety_days();
    request["replaces"] = serde_json::json!({
        "max_lifetime_days": null, "require_expiry": false, "unused_warning_days": 90
    });
    let audit = Arc::new(RecordingAudit::default());
    let (status, body) = send(db, audit.clone(), PUT, request, Some(session(Role::Admin))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, ninety_days());
    assert_eq!(audit.0.lock().unwrap().len(), 1);
}

#[test]
fn the_request_schema_states_the_days_the_server_accepts() {
    let schema =
        serde_json::to_value(<UpdateCredentialPolicyRequest as utoipa::PartialSchema>::schema())
            .unwrap();
    for field in ["max_lifetime_days", "unused_warning_days"] {
        let days = &schema["properties"][field];
        assert_eq!(days["minimum"].as_f64(), Some(1.0), "{field}: {days}");
        assert_eq!(
            days["maximum"].as_f64(),
            Some(f64::from(
                temps_config::credential_policy::CREDENTIAL_POLICY_MAX_DAYS
            )),
            "{field}: {days}"
        );
    }
}
