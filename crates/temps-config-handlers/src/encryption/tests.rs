// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use sea_orm::{DatabaseBackend, DatabaseConnection, DbErr, MockDatabase};
use temps_config::data_keys::backup::{BackupPlan, DatabaseBackup, MadeBackup};
use temps_core::{
    EncryptionService, SensitiveActionAuthorizationError, SensitiveActionDecision,
    SensitiveActionPrincipal,
};
use tower::ServiceExt;

const STATUS: &str = "/settings/encryption";
const CHECK: &str = "/settings/encryption/check";
const START: &str = "/settings/encryption/data-keys";
const GIVE_UP: &str = "/settings/encryption/unreadable";

/// Allows the action, or asks for a second factor.
struct Policy(bool);

#[async_trait::async_trait]
impl SensitiveActionAuthorizer for Policy {
    async fn authorize(
        &self,
        action: &SensitiveAction,
        _: &SensitiveActionPrincipal,
    ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
        assert!(matches!(
            action,
            SensitiveAction::UseDataKeys | SensitiveAction::GiveUpUnreadableSecrets
        ));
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

/// A backup with this plan. Its file is made as an empty one.
#[derive(Clone)]
struct Dump {
    plan: Result<BackupPlan, BackupError>,
    directory: std::path::PathBuf,
}

impl Dump {
    fn impossible() -> Self {
        Self {
            plan: Err(BackupError::NotPossible {
                reason: "this server keeps nothing on its disk".to_string(),
            }),
            directory: std::path::PathBuf::new(),
        }
    }

    fn into(directory: &std::path::Path, needed: u64) -> Self {
        Self {
            plan: Ok(BackupPlan {
                directory: directory.display().to_string(),
                needed,
                free: Some(5_000_000),
            }),
            directory: directory.to_path_buf(),
        }
    }
}

#[async_trait::async_trait]
impl DatabaseBackup for Dump {
    async fn plan(&self) -> Result<BackupPlan, BackupError> {
        self.plan.clone()
    }

    fn path(&self, name: &str) -> String {
        self.directory.join(name).display().to_string()
    }

    async fn make(&self, name: &str) -> Result<MadeBackup, BackupError> {
        let path = self.path(name);
        std::fs::write(&path, "").expect("it is written");
        Ok(MadeBackup {
            path,
            size: 10,
            tables: 3,
            rows: 7,
            sealed_values: 1,
        })
    }

    async fn remove_leftovers(&self) {}

    async fn delete(&self, _: &str) -> std::io::Result<()> {
        Ok(())
    }
}

fn app(db: Arc<DatabaseConnection>, allowed: bool) -> Router {
    app_with(db, allowed, Dump::impossible())
}

fn app_with(db: Arc<DatabaseConnection>, allowed: bool, dump: Dump) -> Router {
    let encryption =
        Arc::new(EncryptionService::new("12345678901234567890123456789012").expect("a key"));
    let provider = Arc::new(encryption.local_key_provider());
    let data_keys = Arc::new(DataKeys::new(db.clone(), encryption, provider));
    configure_encryption_routes().with_state(Arc::new(EncryptionHandlerState {
        audit_service: audit_over(db.clone()),
        start: Arc::new(GuardedStart::new(
            db.clone(),
            data_keys.clone(),
            Arc::new(dump),
        )),
        data_keys,
        db,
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

/// The data of the entries of one kind.
async fn audited(db: &DatabaseConnection, operation: &str) -> Vec<serde_json::Value> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    temps_entities::audit_logs::Entity::find()
        .filter(temps_entities::audit_logs::Column::OperationType.eq(operation))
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

/// One check of the stored secrets runs at a time in a process, and the tests
/// share one.
async fn send_body(
    app: Router,
    method: &str,
    uri: &str,
    auth: Option<temps_auth::AuthContext>,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    loop {
        let answer = send_once(app.clone(), method, uri, auth.clone(), body.clone()).await;
        if answer.1["title"] != "Check Already Running" {
            return answer;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn send_once(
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
    let give_up =
        || Some(serde_json::json!({"table": "secrets", "column": "value", "action": "accept"}));
    for (method, uri) in [
        ("GET", STATUS),
        ("GET", CHECK),
        ("POST", START),
        ("POST", GIVE_UP),
    ] {
        let body = (uri == GIVE_UP).then(give_up).flatten();
        let (status, _) = send_body(app(no_database(), true), method, uri, None, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
    for (method, uri, permission) in [
        ("GET", STATUS, temps_auth::Permission::ProjectsRead),
        ("GET", CHECK, temps_auth::Permission::SettingsRead),
        ("POST", START, temps_auth::Permission::SettingsRead),
        ("POST", GIVE_UP, temps_auth::Permission::SettingsRead),
    ] {
        let auth = Some(with_only(permission));
        let body = (uri == GIVE_UP).then(give_up).flatten();
        let (status, body) = send_body(app(no_database(), true), method, uri, auth, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert!(body.get("title").is_some(), "Problem Details: {body}");
    }
}

#[tokio::test]
async fn starting_needs_a_recent_second_factor() {
    // The database is not asked: it would fail on the first query.
    let give_up = serde_json::json!({"table": "secrets", "column": "value", "action": "delete"});
    for (uri, body) in [(START, None), (GIVE_UP, Some(give_up))] {
        let app = app(no_database(), false);
        let (status, body) = send_body(app, "POST", uri, Some(admin()), body).await;
        assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
        assert_eq!(body["error_code"], "STEP_UP_REQUIRED");
    }
}

/// What the database said is for the log.
#[tokio::test]
async fn an_answer_does_not_repeat_what_the_database_said() {
    for (method, uri, body) in [
        ("GET", STATUS, None),
        ("GET", CHECK, None),
        (
            "POST",
            START,
            Some(serde_json::json!({"backup_taken": true})),
        ),
        (
            "POST",
            GIVE_UP,
            Some(serde_json::json!({"table": "secrets", "column": "value", "action": "accept"})),
        ),
    ] {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors((0..9).map(|_| DbErr::Custom("relation \"private\"".into())))
            .into_connection();
        let app = app(Arc::new(db), true);
        let (status, body) = send_body(app, method, uri, Some(admin()), body).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{uri}: {body}");
        assert_eq!(body["detail"], SEE_THE_LOG, "{uri}");
        assert!(!body.to_string().contains("private"), "{body}");
    }
}

async fn database() -> Option<temps_test_utils::TestDatabase> {
    let database = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            println!("Skipping: no database and no container runtime: {error:#}");
            return None;
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    };
    // Whoever does something is named in the audit log.
    database
        .execute_sql("INSERT INTO users (id, name, email) VALUES (1, 'Admin', 'admin@example.com')")
        .await
        .expect("it is stored");
    Some(database)
}

/// An installation from before data keys: a salt, and the key that opens it on
/// record.
async fn from_before(database: &temps_test_utils::TestDatabase) {
    let encryption =
        Arc::new(EncryptionService::new("12345678901234567890123456789012").expect("a key"));
    let salt = encryption.encrypt_string("salt").expect("it is sealed");
    database
        .execute_sql(&format!(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{salt}')"
        ))
        .await
        .expect("it is stored");
    let provider = Arc::new(encryption.local_key_provider());
    DataKeys::new(database.connection_arc(), encryption, provider)
        .ensure_derivation_key()
        .await
        .expect("the key is recorded");
}

/// Where Temps cannot make a backup, an administrator confirms one.
#[tokio::test]
async fn starting_stores_the_keys_once_and_is_audited_once() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let app = || app(db.clone(), true);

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
    from_before(&database).await;

    let (status, body) = send(app(), "GET", STATUS, Some(admin())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["key_provider"], "local");
    assert_eq!(body["state"], "encryption_key");
    assert_eq!(body["reencryption"], serde_json::Value::Null);

    // Nothing is stored while something is not confirmed.
    let (status, body) = start(serde_json::json!({"accept_other_connections": true})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["title"], "Own Backup Needed");
    assert!(body["detail"].as_str().unwrap().contains("`backup_taken`"));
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
    assert_eq!(body["backup"]["automatic"], false);
    assert_eq!(body["unreadable"][0]["deletable"], "of past days");
    assert_eq!(body["unreadable"][0]["row_ids"][0], "2026-01-02");
    assert!(!body["other_connections"].as_array().unwrap().is_empty());
    let (_, body) = send(app(), "GET", STATUS, Some(admin())).await;
    assert_eq!(body["state"], "encryption_key");
    assert!(audited(&db, DATA_KEYS_STARTED).await.is_empty());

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
    let records = audited(&db, DATA_KEYS_STARTED).await;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(record["context"]["user_id"], 1);
    assert!(record["key_ref"].as_str().unwrap().starts_with("local:"));
    assert_eq!(record["backup_confirmed"], true);
    assert_eq!(record["backup_path"], serde_json::Value::Null);
    assert_eq!(
        record["accepted_unreadable"],
        serde_json::json!(["analytics_identity_salts.salt (row 2026-01-02)"])
    );
    assert!(!record["accepted_connections"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn temps_makes_the_backup_and_starts_when_it_is_done() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    from_before(&database).await;
    let directory = tempfile::tempdir().expect("a directory");
    let directory = directory.path();
    let app = |needed| app_with(db.clone(), true, Dump::into(directory, needed));
    let start = |needed, body| send_body(app(needed), "POST", START, Some(admin()), Some(body));
    // Other tests may use the same server.
    let plain = || serde_json::json!({"accept_other_connections": true});

    let (status, body) = start(9_000_000, plain()).await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{body}");
    let detail = body["detail"].as_str().unwrap();
    assert!(
        detail.contains("about 9 MB") && detail.contains("5 MB are free"),
        "{detail}"
    );
    let (_, body) = send(app(9_000_000), "GET", CHECK, Some(admin())).await;
    assert_eq!(body["backup"]["automatic"], true);
    assert_eq!(body["backup"]["fits"], false);
    assert_eq!(body["backup"]["needed_bytes"], 9_000_000);

    let own = serde_json::json!({"accept_other_connections": true, "backup_taken": true});
    let (status, body) = start(1, own).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["title"], "Temps Makes the Backup");
    assert!(audited(&db, "DATA_KEYS_BACKUP_REQUESTED").await.is_empty());

    let (status, mut body) = start(1, plain()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for _ in 0..600 {
        if body["state"] != "backing_up" {
            break;
        }
        assert_eq!(body["sealing_from"], serde_json::Value::Null);
        assert_eq!(body["backup"]["state"], "running");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        (_, body) = send(app(1), "GET", STATUS, Some(admin())).await;
    }
    assert_eq!(body["state"], "starting", "{body}");
    assert_eq!(body["backup"]["state"], "kept");
    assert_eq!(body["backup"]["encrypted_values"], 1);
    assert_eq!(body["backup"]["deleted_after"], serde_json::Value::Null);
    let path = body["backup"]["path"].as_str().unwrap().to_string();
    assert!(path.starts_with(&directory.display().to_string()), "{path}");

    let asked = audited(&db, "DATA_KEYS_BACKUP_REQUESTED").await;
    assert_eq!((asked.len(), &asked[0]["path"]), (1, &path.clone().into()));
    let started = audited(&db, DATA_KEYS_STARTED).await;
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["backup_path"], path);
    assert_eq!(started[0]["backup_confirmed"], false);
    assert_eq!(started[0]["context"]["user_id"], 1);

    // It says when the file goes, once the work is finished.
    database
        .execute_sql(
            "UPDATE encryption_installation SET reencrypted_at = now(), reencryption_pass = 2",
        )
        .await
        .expect("it is changed");
    let (_, body) = send(app(1), "GET", STATUS, Some(admin())).await;
    assert!(body["backup"]["deleted_after"].is_string(), "{body}");
}

#[tokio::test]
async fn lost_values_are_accepted_or_deleted_by_name_and_audited() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    from_before(&database).await;
    database
        .execute_sql(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-02', 'broken'), \
             ('2026-01-03', 'broken'), ((now() AT TIME ZONE 'UTC')::date, 'broken')",
        )
        .await
        .expect("it is stored");
    let give_up = |table: &str, column: &str, action: &str| {
        let body = serde_json::json!({"table": table, "column": column, "action": action});
        send_body(
            app(db.clone(), true),
            "POST",
            GIVE_UP,
            Some(admin()),
            Some(body),
        )
    };
    for (table, column, action, expected) in [
        ("users", "email", "delete", StatusCode::BAD_REQUEST),
        (
            "deployment_jobs",
            "job_config",
            "delete",
            StatusCode::BAD_REQUEST,
        ),
        ("secrets", "value", "accept", StatusCode::NOT_FOUND),
        (
            "secrets",
            "value",
            "erase",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, body) = give_up(table, column, action).await;
        assert_eq!(status, expected, "{table}.{column} {action}: {body}");
    }
    let salts = ("analytics_identity_salts", "salt");
    let (status, body) = give_up(salts.0, salts.1, "delete").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["values"]["row_ids"],
        serde_json::json!(["2026-01-02", "2026-01-03"])
    );
    assert_eq!(body["left"], 1);
    let deleted = audited(&db, "UNREADABLE_SECRETS_DELETED").await;
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0]["rows"], 2);
    assert_eq!(deleted[0]["row_ids"], body["values"]["row_ids"]);
    assert_eq!(deleted[0]["context"]["user_id"], 1);

    let (status, body) = give_up(salts.0, salts.1, "accept").await;
    assert_eq!(
        (status, &body["left"]),
        (StatusCode::OK, &0.into()),
        "{body}"
    );
    assert_eq!(audited(&db, "UNREADABLE_SECRETS_ACCEPTED").await.len(), 1);
    let (_, body) = send(app(db.clone(), true), "GET", CHECK, Some(admin())).await;
    assert_eq!(
        (&body["accepted"], &body["every_value_opens"]),
        (&1.into(), &true.into())
    );
}

/// The database was restored to a time before the keys while the server runs.
#[tokio::test]
async fn while_the_keys_are_gone_every_failed_save_says_so_and_nothing_starts() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption =
        Arc::new(EncryptionService::new("12345678901234567890123456789012").expect("a key"));
    let provider = Arc::new(encryption.local_key_provider());
    let data_keys = Arc::new(DataKeys::new(db.clone(), encryption.clone(), provider));
    // A new installation seals with data keys from its first start.
    data_keys
        .ensure_derivation_key()
        .await
        .expect("it is recorded");
    let fails = || async { StatusCode::INTERNAL_SERVER_ERROR };
    let routes = configure_encryption_routes()
        .with_state(Arc::new(EncryptionHandlerState {
            audit_service: audit_over(db.clone()),
            start: Arc::new(GuardedStart::new(
                db.clone(),
                data_keys.clone(),
                Arc::new(Dump::impossible()),
            )),
            data_keys: data_keys.clone(),
            db: db.clone(),
            sensitive_action_authorizer: Arc::new(Policy(true)),
        }))
        .route("/secrets", post(fails).get(fails))
        .route("/fine", post(|| async { StatusCode::CREATED }))
        .route("/invalid", post(|| async { StatusCode::BAD_REQUEST }));
    let keys = data_keys.clone();
    let app = routes.layer(axum::middleware::from_fn(move |request, next| {
        explain_refused_saves(keys.clone(), request, next)
    }));
    let (status, _) = send(app.clone(), "POST", "/secrets", Some(admin())).await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "the keys are there"
    );
    assert!(data_keys.missing().is_none());

    // Only the wrapped forms: the server must not be restarted, and goes on when
    // they are back.
    for statement in [
        "CREATE TABLE wraps AS SELECT * FROM encryption_data_key_wraps",
        "DELETE FROM encryption_data_key_wraps",
    ] {
        database.execute_sql(statement).await.expect("changed");
    }
    let (status, answer) = send(app.clone(), "POST", "/secrets", Some(admin())).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let detail = answer["detail"].as_str().expect("a reason");
    assert!(detail.contains("Do not restart Temps"), "{detail}");
    let (_, answer) = send(app.clone(), "GET", "/settings/encryption", Some(admin())).await;
    assert_eq!(answer["state"], "keys_damaged");
    database
        .execute_sql("INSERT INTO encryption_data_key_wraps SELECT * FROM wraps")
        .await
        .expect("they are back");
    assert!(data_keys.look_for_keys().await.expect("it looks"));

    for statement in [
        "DELETE FROM encryption_data_keys WHERE purpose <> 'derivation'",
        "UPDATE encryption_installation SET sealing_from = NULL, sealing_began_at = NULL",
    ] {
        database.execute_sql(statement).await.expect("changed");
    }
    let (status, answer) = send(app.clone(), "POST", "/secrets", Some(admin())).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer["title"], "Secrets Cannot Be Saved");
    let detail = answer["detail"].as_str().expect("a reason");
    assert!(detail.contains("restored to an earlier time"), "{detail}");
    assert!(data_keys.missing().is_some() && encryption.encrypt_string("x").is_err());
    for (method, uri, expected) in [
        ("GET", "/secrets", StatusCode::INTERNAL_SERVER_ERROR),
        ("POST", "/fine", StatusCode::CREATED),
        ("POST", "/invalid", StatusCode::BAD_REQUEST),
    ] {
        let (status, _) = send(app.clone(), method, uri, Some(admin())).await;
        assert_eq!(status, expected, "{method} {uri}");
    }

    let (status, answer) = send(app.clone(), "GET", "/settings/encryption", Some(admin())).await;
    assert_eq!(
        (status, &answer["state"]),
        (StatusCode::OK, &"keys_gone".into())
    );
    let (status, answer) = send_body(
        app,
        "POST",
        "/settings/encryption/data-keys",
        Some(admin()),
        Some(serde_json::json!({ "accept_other_connections": true })),
    )
    .await;
    assert_eq!(
        (status, &answer["title"]),
        (StatusCode::CONFLICT, &"Data Keys Gone".into())
    );
}

/// A program outside core registered a column its table does not have: whoever runs
/// it can update it, and is told so.
#[test]
fn registered_columns_that_do_not_fit_are_named() {
    let problem = start_problem(StartError::Check(StoredValuesCheckError::Misfit {
        columns: vec!["outside.token is registered and does not exist".to_string()],
    }));
    assert_eq!(problem.status_code, StatusCode::CONFLICT);
    assert!(format!("{problem:?}").contains("outside.token is registered"));
}

#[test]
fn the_state_follows_the_start_and_the_job() {
    let now = chrono::Utc::now();
    let progress = |columns_done, resealed, unreadable: i64, finished: bool| Progress {
        pass: 2,
        finished_at: finished.then_some(now),
        columns: 2,
        columns_done,
        total: 5,
        looked_at: 5,
        resealed,
        accepted: 0,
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
    // While data keys are started, no backup is being made any more.
    for (started, backing_up, state) in [
        (false, false, StoredSecretsState::EncryptionKey),
        (false, true, StoredSecretsState::BackingUp),
        (true, true, StoredSecretsState::Starting),
    ] {
        assert_eq!(
            stored_secrets_state(started, false, backing_up, None),
            state
        );
    }
    for (progress, state) in [
        (None, StoredSecretsState::Reencrypting),
        (
            Some(progress(1, 0, 1, false)),
            StoredSecretsState::Reencrypting,
        ),
        // Another pass follows.
        (
            Some(progress(2, 3, 1, false)),
            StoredSecretsState::Reencrypting,
        ),
        (
            Some(progress(2, 0, 1, false)),
            StoredSecretsState::Incomplete,
        ),
        (Some(progress(2, 0, 0, true)), StoredSecretsState::DataKeys),
    ] {
        assert_eq!(
            stored_secrets_state(true, true, false, progress.as_ref()),
            state
        );
    }
}
