// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use sea_orm::{DatabaseBackend, DatabaseConnection, DbErr, MockDatabase};
use temps_core::{
    EncryptionService, SensitiveActionAuthorizationError, SensitiveActionDecision,
    SensitiveActionPrincipal,
};
use tower::ServiceExt;

const STATUS: &str = "/settings/encryption";
const CHECK: &str = "/settings/encryption/check";
const START: &str = "/settings/encryption/data-keys";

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

fn app(db: Arc<DatabaseConnection>, allowed: bool) -> Router {
    let encryption =
        Arc::new(EncryptionService::new("12345678901234567890123456789012").expect("a key"));
    let provider = Arc::new(encryption.local_key_provider());
    configure_encryption_routes().with_state(Arc::new(EncryptionHandlerState {
        db: db.clone(),
        audit_service: audit_over(db.clone()),
        data_keys: Arc::new(DataKeys::new(db, encryption, provider)),
        sensitive_action_authorizer: Arc::new(Policy(allowed)),
    }))
}

fn audit_over(db: Arc<DatabaseConnection>) -> Arc<temps_audit::AuditService> {
    let geoip = Arc::new(temps_geo::geoip_service::GeoIpService::Mock(
        temps_geo::geoip_service::MockGeoIpService::new(),
    ));
    let addresses = Arc::new(temps_geo::IpAddressService::new(no_database(), geoip));
    Arc::new(temps_audit::AuditService::new(db, addresses))
}

/// The entries about data keys, as `(what, who, data)`.
async fn audited(db: &DatabaseConnection) -> Vec<serde_json::Value> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    temps_entities::audit_logs::Entity::find()
        .filter(temps_entities::audit_logs::Column::OperationType.eq(DATA_KEYS_STARTED))
        .all(db)
        .await
        .expect("the entries are read")
        .iter()
        .map(|row| serde_json::from_str(&row.data).expect("JSON"))
        .collect()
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
    send_body(app, method, uri, auth, None).await
}

async fn send_body(
    app: Router,
    method: &str,
    uri: &str,
    auth: Option<temps_auth::AuthContext>,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let request = Request::builder().method(method).uri(uri);
    let mut request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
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
    for (method, uri) in [("GET", STATUS), ("GET", CHECK), ("POST", START)] {
        let (status, _) = send(app(no_database(), true), method, uri, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
    for (method, uri, permission) in [
        ("GET", STATUS, temps_auth::Permission::ProjectsRead),
        ("GET", CHECK, temps_auth::Permission::SettingsRead),
        ("POST", START, temps_auth::Permission::SettingsRead),
    ] {
        let auth = Some(with_only(permission));
        let (status, body) = send(app(no_database(), true), method, uri, auth).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert!(body.get("title").is_some(), "Problem Details: {body}");
    }
}

#[tokio::test]
async fn starting_needs_a_recent_second_factor() {
    // The database is not asked: it would fail on the first query.
    let app = app(no_database(), false);
    let (status, body) = send(app, "POST", START, Some(admin())).await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
    assert_eq!(body["error_code"], "STEP_UP_REQUIRED");
}

/// What the database said is for the log.
#[tokio::test]
async fn an_answer_does_not_repeat_what_the_database_said() {
    for (method, uri) in [("GET", STATUS), ("GET", CHECK), ("POST", START)] {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors((0..9).map(|_| DbErr::Custom("relation \"private\"".into())))
            .into_connection();
        let app = app(Arc::new(db), true);
        let confirmed = serde_json::json!({"backup_taken": true});
        let body = (method == "POST").then_some(confirmed);
        let (status, body) = send_body(app, method, uri, Some(admin()), body).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{uri}: {body}");
        assert_eq!(body["detail"], SEE_THE_LOG, "{uri}");
        assert!(!body.to_string().contains("private"), "{body}");
    }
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
    let app = || app(db.clone(), true);
    // Whoever starts it is named in the audit log.
    database
        .execute_sql("INSERT INTO users (id, name, email) VALUES (1, 'Admin', 'admin@example.com')")
        .await
        .expect("it is stored");

    // As an older release connects.
    let _other = sea_orm::Database::connect(&database.database_url)
        .await
        .expect("a connection");
    let confirmed = || serde_json::json!({"backup_taken": true, "accept_other_connections": true});
    let start =
        |body: serde_json::Value| send_body(app(), "POST", START, Some(admin()), Some(body));

    // Whether this server has the right key file is not known yet.
    let (status, body) = start(confirmed()).await;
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

    // Nothing is stored while something is not confirmed.
    let (status, body) = send(app(), "POST", START, Some(admin())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["title"], "Backup Not Confirmed");
    let (status, body) = start(serde_json::json!({"backup_taken": true})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["title"], "Other Database Connections");
    database
        .execute_sql(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-02', 'broken')",
        )
        .await
        .expect("it is stored");
    let (status, body) = start(confirmed()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["title"], "Stored Secrets Do Not Open");
    let detail = body["detail"].as_str().expect("a detail");
    assert!(
        detail.contains("analytics_identity_salts.salt (row 2026-01-02)"),
        "{detail}"
    );
    let (status, body) = send(app(), "GET", CHECK, Some(admin())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["every_value_opens"], false);
    assert_eq!(body["rows"], 2);
    assert_eq!(body["unreadable"][0]["row_ids"][0], "2026-01-02");
    assert!(!body["other_connections"].as_array().unwrap().is_empty());
    let (_, body) = send(app(), "GET", STATUS, Some(admin())).await;
    assert_eq!(body["state"], "encryption_key");
    assert!(audited(&db).await.is_empty());

    let mut accepting = confirmed();
    accepting["accept_unreadable"] = true.into();
    // A start that cannot be recorded is not one.
    let rename = |from, to| format!("ALTER TABLE {from} RENAME TO {to}");
    let sql = |statement: String| {
        let database = &database;
        async move {
            database
                .execute_sql(&statement)
                .await
                .expect("it is changed")
        }
    };
    sql(rename("audit_logs", "audit_logs_away")).await;
    let (status, body) = start(accepting.clone()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["title"], "Start Not Recorded");
    sql(rename("audit_logs_away", "audit_logs")).await;
    let (_, body) = send(app(), "GET", STATUS, Some(admin())).await;
    assert_eq!(body["state"], "encryption_key");
    for _ in 0..2 {
        let (status, body) = start(accepting.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], "starting");
        assert!(body["sealing_from"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')));
    }
    let records = audited(&db).await;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(record["context"]["user_id"], 1);
    assert!(record["key_ref"].as_str().unwrap().starts_with("local:"));
    assert_eq!(record["backup_confirmed"], true);
    assert_eq!(
        record["accepted_unreadable"],
        serde_json::json!(["analytics_identity_salts.salt (row 2026-01-02)"])
    );
    assert!(!record["accepted_connections"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn the_state_follows_the_clock_and_the_job() {
    let now = chrono::Utc::now();
    let minute = chrono::Duration::minutes(1);
    let progress = |columns_done, resealed, unreadable: i64, finished: bool| Progress {
        pass: 2,
        finished_at: finished.then_some(now),
        columns: 2,
        columns_done,
        total: 5,
        looked_at: 5,
        resealed,
        unregistered: Vec::new(),
        old_format_found: None,
        unreadable: (unreadable > 0)
            .then(|| UnreadableValues {
                table: "t".to_string(),
                column: "c".to_string(),
                rows: unreadable,
                row_ids: vec!["1".to_string()],
            })
            .into_iter()
            .collect(),
    };
    for (from, progress, state) in [
        (None, None, StoredSecretsState::EncryptionKey),
        (Some(now + minute), None, StoredSecretsState::Starting),
        (Some(now - minute), None, StoredSecretsState::Reencrypting),
        (
            Some(now - minute),
            Some(progress(1, 0, 1, false)),
            StoredSecretsState::Reencrypting,
        ),
        // Another pass follows.
        (
            Some(now - minute),
            Some(progress(2, 3, 1, false)),
            StoredSecretsState::Reencrypting,
        ),
        (
            Some(now - minute),
            Some(progress(2, 0, 1, false)),
            StoredSecretsState::Incomplete,
        ),
        (
            Some(now - minute),
            Some(progress(2, 0, 0, true)),
            StoredSecretsState::DataKeys,
        ),
    ] {
        assert_eq!(stored_secrets_state(from, progress.as_ref(), now), state);
    }
}
