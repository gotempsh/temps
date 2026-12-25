// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Changing the default S3 destination, creating or deleting a schedule and
//! cancelling a backup or a run, through the real router: each leaves one
//! record of who did it, to what, and what changed, and no credential.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use sea_orm::{ActiveModelTrait, DatabaseBackend, DatabaseConnection, MockDatabase, Set};
use temps_auth::{AuthContext, Role};
use temps_core::secret_string::SecretString;
use temps_core::{AuditLogger, AuditOperation, RequestMetadata};
use tower::ServiceExt;

use super::backup_handler::{configure_routes, CreateS3SourceRequest};
use super::test_support::{test_state, RecordingAuditLogger};
use super::types::BackupAppState;

const ACCESS_KEY: &str = "example-access-key-id";
const SECRET_KEY: &str = "example-secret-key";

struct FailingAudit;

#[async_trait]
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

struct Fixture {
    _db: temps_test_utils::TestDatabase,
    db: Arc<DatabaseConnection>,
    state: Arc<BackupAppState>,
    audit: Arc<RecordingAuditLogger>,
    user: temps_entities::users::Model,
}

async fn fixture() -> Option<Fixture> {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker not available, skipping test: {error}");
            return None;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let user = temps_entities::users::ActiveModel {
        name: Set("Backup operator".to_string()),
        email: Set("backup-operator@example.com".to_string()),
        email_verified: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("the user is stored");
    let audit = Arc::new(RecordingAuditLogger::default());
    Some(Fixture {
        state: test_state(db.clone(), audit.clone(), None),
        _db: test_db,
        db,
        audit,
        user,
    })
}

impl Fixture {
    async fn source(&self, name: &str) -> temps_entities::s3_sources::Model {
        self.state
            .backup_service
            .persist_verified_s3_source(CreateS3SourceRequest {
                name: name.to_string(),
                bucket_name: format!("{name}-bucket"),
                bucket_path: "backups".to_string(),
                access_key_id: SecretString::new(ACCESS_KEY.to_string()),
                secret_key: SecretString::new(SECRET_KEY.to_string()),
                region: "us-east-1".to_string(),
                endpoint: Some("http://storage.example.test:9000".to_string()),
                use_tls: None,
                force_path_style: Some(true),
                is_default: None,
                backing_service_id: None,
                worker_credentials: None,
            })
            .await
            .expect("the source is stored")
    }

    async fn backup(
        &self,
        source_id: i32,
        schedule_run_id: Option<i64>,
        state: &str,
    ) -> temps_entities::backups::Model {
        let now = chrono::Utc::now();
        temps_entities::backups::ActiveModel {
            name: Set("nightly".to_string()),
            backup_id: Set(uuid::Uuid::new_v4().to_string()),
            schedule_run_id: Set(schedule_run_id),
            backup_type: Set("full".to_string()),
            state: Set(state.to_string()),
            started_at: Set(now),
            s3_source_id: Set(source_id),
            s3_location: Set(String::new()),
            metadata: Set("{}".to_string()),
            compression_type: Set("gzip".to_string()),
            created_by: Set(self.user.id),
            tags: Set("[]".to_string()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("the backup is stored")
    }

    async fn send(&self, method: &str, uri: &str, body: &str) -> (StatusCode, serde_json::Value) {
        send(self.state.clone(), self.user.clone(), method, uri, body).await
    }

    fn records(&self) -> Vec<(String, String)> {
        self.audit.operations.lock().unwrap().clone()
    }

    /// The only record, after checking its actor and that no credential of
    /// the destination is in it.
    fn only(&self, operation: &str) -> serde_json::Value {
        let records = self.records();
        assert_eq!(records.len(), 1, "exactly one record: {records:?}");
        assert_eq!(records[0].0, operation);
        for secret in [ACCESS_KEY, SECRET_KEY] {
            assert!(!records[0].1.contains(secret), "audited: {}", records[0].1);
        }
        let json: serde_json::Value =
            serde_json::from_str(&records[0].1).expect("the record is JSON");
        assert_eq!(json["context"]["user_id"], self.user.id);
        assert_eq!(json["context"]["ip_address"], "203.0.113.7");
        json
    }
}

async fn send(
    state: Arc<BackupAppState>,
    user: temps_entities::users::Model,
    method: &str,
    uri: &str,
    body: &str,
) -> (StatusCode, serde_json::Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(AuthContext::new_persisted_session(user, Role::Admin, 1))
        .extension(RequestMetadata {
            ip_address: "203.0.113.7".to_string(),
            user_agent: "test-agent".to_string(),
            headers: HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        })
        .body(Body::from(body.to_string()))
        .expect("the request builds");
    let response = configure_routes()
        .with_state(state)
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("the body");
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[tokio::test]
async fn changing_the_default_destination_records_the_old_and_the_new_one() {
    let Some(fx) = fixture().await else {
        return;
    };
    let first = fx.source("first").await;
    let second = fx.source("second").await;
    assert!(first.is_default, "the first source becomes the default");

    let uri = format!("/backups/s3-sources/{}/set-default", second.id);
    let (status, chosen) = fx.send("POST", &uri, "").await;
    assert_eq!(status, StatusCode::OK, "{chosen}");
    // The second time it already is the default, so nothing changes.
    let (status, again) = fx.send("POST", &uri, "").await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert!(chosen["updated_at"] != serde_json::Value::Null, "{chosen}");
    assert_eq!(again, chosen);

    let json = fx.only("S3_SOURCE_DEFAULT_CHANGED");
    assert_eq!(json["source_id"], second.id);
    assert_eq!(json["name"], "second");
    assert_eq!(json["bucket_name"], "second-bucket");
    assert_eq!(json["previous_source_id"], first.id);
    assert_eq!(json["previous_source_name"], "first");
}

#[tokio::test]
async fn an_unknown_default_destination_is_a_404_and_is_not_recorded() {
    let Some(fx) = fixture().await else {
        return;
    };
    let (status, _) = fx
        .send("POST", "/backups/s3-sources/4242/set-default", "")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(fx.records().is_empty());
}

fn schedule_body(source_id: i32) -> String {
    serde_json::json!({
        "name": "nightly",
        "backup_type": "full",
        "retention_period": 7,
        "s3_source_id": source_id,
        "schedule_expression": "0 0 3 * * *",
        "enabled": true,
        "tags": [],
    })
    .to_string()
}

#[tokio::test]
async fn creating_and_deleting_a_schedule_records_what_it_covers() {
    let Some(fx) = fixture().await else {
        return;
    };
    let source = fx.source("nightly-target").await;
    let (status, neighbour) = fx
        .send("POST", "/backups/schedules", &schedule_body(source.id))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{neighbour}");
    fx.audit.operations.lock().unwrap().clear();
    let (status, created) = fx
        .send("POST", "/backups/schedules", &schedule_body(source.id))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    let assert_describes_schedule = |json: &serde_json::Value| {
        assert_eq!(json["schedule_id"], created["id"]);
        assert_eq!(json["schedule_name"], "nightly");
        assert_eq!(json["s3_source_id"], source.id);
        assert_eq!(json["schedule_expression"], "0 0 3 * * *");
        assert_eq!(json["retention_period"], 7);
        assert_eq!(json["enabled"], true);
        assert_eq!(json["target_all_services"], true);
        assert_eq!(json["include_control_plane"], true);
    };
    let json = fx.only("BACKUP_SCHEDULE_CREATED");
    assert_describes_schedule(&json);
    assert_eq!(json["service_ids"], serde_json::json!([]));

    fx.audit.operations.lock().unwrap().clear();
    let uri = format!("/backups/schedules/{}", created["id"]);
    let (status, body) = fx.send("DELETE", &uri, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_describes_schedule(&fx.only("BACKUP_SCHEDULE_DELETED"));

    // A second delete finds nothing, and records nothing.
    let (status, _) = fx.send("DELETE", &uri, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(fx.records().len(), 1);

    let uri = format!("/backups/schedules/{}", neighbour["id"]);
    let (status, kept) = fx.send("GET", &uri, "").await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(kept["name"], neighbour["name"]);
}

#[tokio::test]
async fn cancelling_a_live_backup_is_recorded_once() {
    let Some(fx) = fixture().await else {
        return;
    };
    let source = fx.source("cancelled-target").await;
    let backup = fx.backup(source.id, None, "running").await;
    let uri = format!("/backups/{}/cancel", backup.id);

    let (status, body) = fx.send("POST", &uri, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 1);
    assert_eq!(fx.only("BACKUP_CANCELLED")["backup_id"], backup.id);

    // It had already ended: nothing is cancelled, and nothing is recorded.
    let (status, body) = fx.send("POST", &uri, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 0);
    assert_eq!(fx.records().len(), 1);
}

#[tokio::test]
async fn cancelling_a_schedule_run_records_how_many_backups_it_stopped() {
    let Some(fx) = fixture().await else {
        return;
    };
    let source = fx.source("run-target").await;
    let (status, schedule) = fx
        .send("POST", "/backups/schedules", &schedule_body(source.id))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{schedule}");
    let schedule_id = schedule["id"].as_i64().expect("the schedule's ID") as i32;
    fx.audit.operations.lock().unwrap().clear();
    let run = temps_entities::schedule_runs::ActiveModel {
        schedule_id: Set(schedule_id),
        started_at: Set(chrono::Utc::now()),
        triggered_by: Set("manual".to_string()),
        ..Default::default()
    }
    .insert(fx.db.as_ref())
    .await
    .expect("the run is stored");
    for state in ["running", "pending", "completed"] {
        fx.backup(source.id, Some(run.id), state).await;
    }

    let (status, body) = fx
        .send(
            "POST",
            &format!("/backups/schedule-runs/{}/cancel", run.id),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json = fx.only("BACKUP_SCHEDULE_RUN_CANCELLED");
    assert_eq!(json["schedule_id"], schedule_id);
    assert_eq!(json["schedule_run_id"], run.id);
    assert_eq!(json["cancelled_backups"], 2);
    assert_eq!(json["run_closed"], true);
}

/// A run cancelled before it started a backup: it is closed, which is a change.
#[tokio::test]
async fn cancelling_a_run_that_started_no_backup_is_recorded_once() {
    let Some(fx) = fixture().await else {
        return;
    };
    let source = fx.source("empty-run-target").await;
    let (status, schedule) = fx
        .send("POST", "/backups/schedules", &schedule_body(source.id))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{schedule}");
    fx.audit.operations.lock().unwrap().clear();
    let run = temps_entities::schedule_runs::ActiveModel {
        schedule_id: Set(schedule["id"].as_i64().expect("the schedule's ID") as i32),
        started_at: Set(chrono::Utc::now()),
        triggered_by: Set("manual".to_string()),
        ..Default::default()
    }
    .insert(fx.db.as_ref())
    .await
    .expect("the run is stored");
    let uri = format!("/backups/schedule-runs/{}/cancel", run.id);
    for _ in 0..2 {
        let (status, body) = fx.send("POST", &uri, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["cancelled"], 0);
        let json = fx.only("BACKUP_SCHEDULE_RUN_CANCELLED");
        assert_eq!(json["schedule_run_id"], run.id);
        assert_eq!(json["cancelled_backups"], 0);
    }
}

/// The backup is cancelled but its run cannot be closed, so the record says the
/// run is open. Asking again cancels nothing and closes the run: that is
/// recorded too, once.
#[tokio::test]
async fn a_run_closed_by_a_repeated_cancellation_is_recorded() {
    use sea_orm::ConnectionTrait;
    let Some(fx) = fixture().await else {
        return;
    };
    let source = fx.source("stuck-run-target").await;
    let (status, schedule) = fx
        .send("POST", "/backups/schedules", &schedule_body(source.id))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{schedule}");
    fx.audit.operations.lock().unwrap().clear();
    let run = temps_entities::schedule_runs::ActiveModel {
        schedule_id: Set(schedule["id"].as_i64().expect("the schedule's ID") as i32),
        started_at: Set(chrono::Utc::now()),
        triggered_by: Set("manual".to_string()),
        ..Default::default()
    }
    .insert(fx.db.as_ref())
    .await
    .expect("the run is stored");
    let backup = fx.backup(source.id, Some(run.id), "running").await;
    fx.db
        .execute_unprepared(
            "CREATE FUNCTION refuse_close() RETURNS trigger LANGUAGE plpgsql AS
                $$ BEGIN RAISE EXCEPTION 'the run cannot be closed'; END $$;
             CREATE TRIGGER refuse_close BEFORE UPDATE ON schedule_runs
                FOR EACH ROW EXECUTE FUNCTION refuse_close();",
        )
        .await
        .expect("the trigger is created");
    let uri = format!("/backups/{}/cancel", backup.id);

    let (status, body) = fx.send("POST", &uri, "").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let json = fx.only("BACKUP_CANCELLED");
    assert_eq!(json["backup_id"], backup.id);
    assert_eq!(json["schedule_run_id"], run.id);
    assert_eq!(json["run_closed"], false);

    fx.db
        .execute_unprepared("DROP TRIGGER refuse_close ON schedule_runs")
        .await
        .expect("the trigger is dropped");
    fx.audit.operations.lock().unwrap().clear();
    for _ in 0..2 {
        let (status, body) = fx.send("POST", &uri, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["cancelled"], 0);
        let json = fx.only("BACKUP_SCHEDULE_RUN_CANCELLED");
        assert_eq!(json["schedule_id"], schedule["id"]);
        assert_eq!(json["schedule_run_id"], run.id);
        assert_eq!(json["cancelled_backups"], 0);
        assert_eq!(json["run_closed"], true);
    }
}

/// The run was deleted, with its schedule, after the backup was read: the
/// backup still names it. It is cancelled, and the record names no run.
#[tokio::test]
async fn a_backup_whose_run_was_just_deleted_can_be_cancelled() {
    use sea_orm::ConnectionTrait;
    let Some(fx) = fixture().await else {
        return;
    };
    let source = fx.source("deleted-run-target").await;
    // Without the foreign key, a backup can name a run that is gone.
    fx.db
        .execute_unprepared(
            "DO $$ DECLARE fk text; BEGIN
                FOR fk IN SELECT conname FROM pg_constraint
                    WHERE conrelid = 'backups'::regclass
                      AND confrelid = 'schedule_runs'::regclass
                LOOP EXECUTE format('ALTER TABLE backups DROP CONSTRAINT %I', fk); END LOOP;
             END $$",
        )
        .await
        .expect("the foreign key is dropped");
    let backup = fx.backup(source.id, Some(4242), "running").await;

    let uri = format!("/backups/{}/cancel", backup.id);
    let (status, body) = fx.send("POST", &uri, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 1);
    let json = fx.only("BACKUP_CANCELLED");
    assert_eq!(json["backup_id"], backup.id);
    assert_eq!(json["schedule_run_id"], serde_json::Value::Null);
    assert_eq!(json["run_closed"], false);
}

/// The run is only read for the record, so a backup whose run cannot be read is
/// cancelled all the same, and the record still names the run.
#[tokio::test]
async fn a_backup_is_cancelled_when_its_run_cannot_be_read() {
    use sea_orm::ConnectionTrait;
    let Some(fx) = fixture().await else {
        return;
    };
    let source = fx.source("unreadable-run-target").await;
    let (status, schedule) = fx
        .send("POST", "/backups/schedules", &schedule_body(source.id))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{schedule}");
    fx.audit.operations.lock().unwrap().clear();
    let run = temps_entities::schedule_runs::ActiveModel {
        schedule_id: Set(schedule["id"].as_i64().expect("the schedule's ID") as i32),
        started_at: Set(chrono::Utc::now()),
        triggered_by: Set("manual".to_string()),
        ..Default::default()
    }
    .insert(fx.db.as_ref())
    .await
    .expect("the run is stored");
    let backup = fx.backup(source.id, Some(run.id), "running").await;
    // Reading a run fails; closing one does not touch this column.
    fx.db
        .execute_unprepared("ALTER TABLE schedule_runs RENAME COLUMN triggered_by TO renamed")
        .await
        .expect("the column is renamed");

    let uri = format!("/backups/{}/cancel", backup.id);
    let (status, body) = fx.send("POST", &uri, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 1);
    let json = fx.only("BACKUP_CANCELLED");
    assert_eq!(json["schedule_run_id"], run.id);
    assert_eq!(json["run_closed"], true);
}

/// Runs without a database server: the delete succeeds although the record
/// cannot be written.
#[tokio::test]
async fn a_failed_record_does_not_fail_the_deletion() {
    let now = chrono::Utc::now();
    let schedule = temps_entities::backup_schedules::Model {
        id: 3,
        name: "nightly".to_string(),
        backup_type: "full".to_string(),
        retention_period: 7,
        s3_source_id: 1,
        schedule_expression: "0 0 3 * * *".to_string(),
        enabled: true,
        last_run: None,
        next_run: None,
        created_at: now,
        updated_at: now,
        description: None,
        tags: "[]".to_string(),
        max_runtime_secs: None,
        target_all_services: true,
        include_control_plane: true,
        generated_kind: None,
    };
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        // Read to authorize the request, then locked and deleted.
        .append_query_results([vec![schedule.clone()], vec![schedule]])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();
    let user = temps_entities::users::Model {
        id: 1,
        name: "Backup operator".to_string(),
        email: "backup-operator@example.com".to_string(),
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
    };
    let (status, body) = send(
        test_state(Arc::new(db), Arc::new(FailingAudit), None),
        user,
        "DELETE",
        "/backups/schedules/3",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}
