// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Mutex;
use std::time::Duration;

use sea_orm::{ActiveModelTrait, MockDatabase, Set};
use temps_entities::{preset::Preset, projects};
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

use super::*;
use crate::EnvVarService;

const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OTHER_KEY: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

fn encryption(key: &str) -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(key).unwrap())
}

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<(String, Option<i32>, String)>>);

impl RecordingAudit {
    fn records(&self) -> Vec<(String, Option<i32>, String)> {
        self.0.lock().unwrap().clone()
    }
}

#[temps_core::async_trait::async_trait]
impl AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.0.lock().unwrap().push((
            operation.operation_type(),
            operation.user_id(),
            operation.serialize()?,
        ));
        Ok(())
    }
}

struct Fixture {
    database: TestDatabase,
    project_id: i32,
    audit: Arc<RecordingAudit>,
}

impl Fixture {
    /// A migrated database with one project and a server that has started, or
    /// `None` without Docker.
    async fn new() -> Option<Self> {
        let fixture = Self::before_its_first_start().await?;
        fixture.start(KEY).await;
        Some(fixture)
    }

    /// What a start does with its key before this job runs.
    async fn start(&self, key: &str) {
        let encryption = encryption(key);
        let provider = Arc::new(encryption.local_key_provider());
        temps_config::data_keys::DataKeys::new(
            self.database.connection_arc(),
            encryption,
            provider,
        )
        .ensure_derivation_key()
        .await
        .unwrap();
    }

    async fn before_its_first_start() -> Option<Self> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable, skipping encryption backfill test: {error:#}");
                return None;
            }
            Err(error) => panic!("encryption backfill test database setup failed: {error:#}"),
        };
        let project_id = projects::ActiveModel {
            name: Set("Shop".to_string()),
            slug: Set("shop".to_string()),
            repo_name: Set("shop".to_string()),
            repo_owner: Set("operator".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::Nixpacks),
            ..Default::default()
        }
        .insert(database.connection())
        .await
        .unwrap()
        .id;
        Some(Self {
            database,
            project_id,
            audit: Arc::default(),
        })
    }

    fn backfill(&self, key: &str) -> EnvVarEncryptionBackfill {
        EnvVarEncryptionBackfill::new(
            self.database.connection_arc(),
            encryption(key),
            self.audit.clone(),
        )
    }

    async fn run(&self) -> EnvVarEncryptionSummary {
        self.backfill(KEY).run_until(&|| false).await.unwrap()
    }

    async fn execute(&self, sql: &str) {
        self.database
            .connection()
            .execute_unprepared(sql)
            .await
            .unwrap();
    }

    /// A row as a release without encryption left it, last edited long ago.
    async fn legacy(&self, key: &str, value: &str) -> i32 {
        self.insert(key, value, false).await
    }

    async fn insert(&self, key: &str, value: &str, is_encrypted: bool) -> i32 {
        self.database
            .connection()
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO env_vars(project_id, key, value, is_encrypted, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, '2026-01-02T03:04:05Z', '2026-01-03T03:04:05Z') RETURNING id",
                [
                    self.project_id.into(),
                    key.into(),
                    value.into(),
                    is_encrypted.into(),
                ],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "id")
            .unwrap()
    }

    /// A credential check that already ran and is next due tomorrow, and the
    /// marker that credential detection has seen the variable.
    async fn checked(&self, env_var_id: i32) {
        self.execute(&format!(
            "INSERT INTO http_checks(project_id, env_var_id, name, encrypted_spec, last_result, \
                 last_checked_at, next_check_at, consecutive_unknowns) \
             VALUES ({}, {env_var_id}, 'check', 'spec', '{{\"status\":\"ok\"}}', NOW(), \
                 NOW() + INTERVAL '1 day', 2); \
             INSERT INTO env_check_detection(env_var_id, observed_updated_at) \
             VALUES ({env_var_id}, NOW()) ON CONFLICT DO NOTHING",
            self.project_id
        ))
        .await;
    }

    async fn row(&self, id: i32) -> env_vars::Model {
        env_vars::Entity::find_by_id(id)
            .one(self.database.connection())
            .await
            .unwrap()
            .unwrap()
    }

    async fn json(&self, sql: &str) -> serde_json::Value {
        self.database
            .connection()
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!("SELECT COALESCE(jsonb_agg(to_jsonb(r)), '[]') AS rows FROM ({sql}) r"),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "rows")
            .unwrap()
    }

    /// Everything the backfill must not touch: every other column of the
    /// variables, and what the triggers write.
    async fn surroundings(&self) -> serde_json::Value {
        serde_json::json!([
            self.json(
                "SELECT to_jsonb(e) - 'value' - 'is_encrypted' AS v FROM env_vars e ORDER BY id"
            )
            .await,
            self.json("SELECT * FROM env_var_environments ORDER BY id")
                .await,
            self.json("SELECT * FROM env_var_history ORDER BY id").await,
            self.json("SELECT * FROM env_check_detection ORDER BY env_var_id")
                .await,
            self.json("SELECT * FROM http_checks ORDER BY id").await,
        ])
    }

    async fn value_changes(&self, env_var_id: i32) -> usize {
        self.json(&format!(
            "SELECT id FROM env_var_history WHERE env_var_id = {env_var_id} AND kind = 'value_changed'"
        ))
        .await
        .as_array()
        .unwrap()
        .len()
    }

    async fn due_checks(&self, env_var_id: i32) -> usize {
        self.json(&format!(
            "SELECT id FROM http_checks WHERE env_var_id = {env_var_id} \
             AND next_check_at <= NOW() AND last_result IS NULL"
        ))
        .await
        .as_array()
        .unwrap()
        .len()
    }

    async fn plain_text_count(&self) -> usize {
        self.json("SELECT id FROM env_vars WHERE NOT is_encrypted")
            .await
            .as_array()
            .unwrap()
            .len()
    }

    /// Block until some backend of this database waits for a row lock.
    async fn wait_for_blocked_row(&self) {
        for _ in 0..200 {
            let waiting = self
                .json(
                    "SELECT pid FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                     AND datname = current_database() AND query LIKE '%env_vars%NO KEY UPDATE%'",
                )
                .await;
            if waiting.as_array().is_some_and(|rows| !rows.is_empty()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the backfill never waited for the row being edited");
    }
}

fn encrypted(count: u64) -> EnvVarEncryptionSummary {
    EnvVarEncryptionSummary {
        encrypted: count,
        ..Default::default()
    }
}

#[tokio::test]
async fn plain_text_rows_are_encrypted_and_nothing_else_about_them_changes() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let values = [
        "sk_test_regular",
        "",
        "-----BEGIN KEY-----\r\nline one\nline two\n\n",
        "contraseña-пароль-密码-🔐",
        "  surrounding spaces\t",
        // Looks like something this server encrypted, but is the value.
        "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
    ];
    let mut ids = Vec::new();
    for (index, value) in values.iter().enumerate() {
        ids.push(fixture.legacy(&format!("LEGACY_{index}"), value).await);
    }
    // Each kind of metadata at a value other than its default.
    fixture
        .execute(&format!(
            "SET session_replication_role = replica; \
             UPDATE env_vars SET is_secret = TRUE WHERE id = {}; \
             UPDATE env_vars SET include_in_preview = TRUE, \
                 secret_suggestion_dismissed_at = '2026-02-01T00:00:00Z' WHERE id = {}; \
             SET session_replication_role = origin",
            ids[2], ids[3]
        ))
        .await;
    fixture
        .execute(&format!(
            "WITH e AS (INSERT INTO environments(project_id, name, slug, subdomain, host, upstreams, \
                 created_at, updated_at) \
             VALUES ({}, 'staging', 'staging', 'staging', '', '[]', NOW(), NOW()) RETURNING id) \
             INSERT INTO env_var_environments(env_var_id, environment_id, created_at) \
             SELECT {}, id, NOW() FROM e",
            fixture.project_id, ids[0]
        ))
        .await;
    let ciphertext = encryption(KEY).encrypt_string("saved lately").unwrap();
    let already = fixture.insert("ALREADY", &ciphertext, true).await;
    let before = fixture.surroundings().await;

    assert_eq!(fixture.run().await, encrypted(values.len() as u64));

    for (id, value) in ids.iter().zip(values) {
        let row = fixture.row(*id).await;
        assert!(row.is_encrypted, "{} is marked encrypted", row.key);
        assert_ne!(row.value, value, "{} is not stored as it was", row.key);
        assert_eq!(
            encryption(KEY).decrypt_string(&row.value).unwrap(),
            value,
            "{} decrypts to the same bytes",
            row.key
        );
    }
    assert_eq!(
        fixture.row(already).await.value,
        ciphertext,
        "an encrypted row is not encrypted again"
    );
    assert_eq!(
        fixture.surroundings().await,
        before,
        "no other column, link, history entry or check changed"
    );
    assert_eq!(
        fixture.audit.records(),
        [(
            "LEGACY_ENVIRONMENT_VARIABLES_ENCRYPTED".to_string(),
            None,
            r#"{"encrypted":6,"skipped":0,"failed":0}"#.to_string()
        )]
    );

    // The next start finds nothing to do.
    let stored = fixture.json("SELECT * FROM env_vars ORDER BY id").await;
    assert_eq!(fixture.run().await, encrypted(0));
    assert_eq!(
        fixture.json("SELECT * FROM env_vars ORDER BY id").await,
        stored
    );
    assert_eq!(fixture.audit.records().len(), 1, "and records nothing");
}

#[tokio::test]
async fn only_a_real_edit_enters_the_history_and_reruns_checks() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let edited = fixture.legacy("EDITED", "before").await;
    let backfilled = fixture.legacy("BACKFILLED", "unchanged").await;
    fixture.checked(edited).await;
    fixture.checked(backfilled).await;

    // An edit of a row that is still plain text flips the same two columns.
    let service = EnvVarService::new(fixture.database.connection_arc(), encryption(KEY));
    let edit = |id: i32, key: &'static str| {
        service.update_environment_variable(
            fixture.project_id,
            id,
            key.to_string(),
            Some("after".to_string()),
            vec![],
            false,
            None,
        )
    };
    edit(edited, "EDITED").await.unwrap();
    assert_eq!(fixture.value_changes(edited).await, 1);
    assert_eq!(fixture.due_checks(edited).await, 1);

    let before = fixture.surroundings().await;
    assert_eq!(fixture.run().await, encrypted(1));
    assert_eq!(fixture.surroundings().await, before);
    assert_eq!(fixture.value_changes(backfilled).await, 0);
    assert_eq!(fixture.due_checks(backfilled).await, 0);

    // The marker ended with the backfill's transactions: on the pooled
    // connections it used, an edit counts again.
    edit(backfilled, "BACKFILLED").await.unwrap();
    assert_eq!(fixture.value_changes(backfilled).await, 1);
    assert_eq!(fixture.due_checks(backfilled).await, 1);
}

#[tokio::test]
async fn an_edit_under_way_wins_over_the_backfill() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let id = fixture.legacy("EDITED", "old").await;
    let still_plain = fixture.legacy("STILL_PLAIN", "old").await;
    let newer = encryption(KEY).encrypt_string("new").unwrap();

    let edit = fixture.database.connection().begin().await.unwrap();
    edit.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE env_vars SET value = $1, is_encrypted = TRUE, updated_at = NOW() WHERE id = $2",
        [newer.clone().into(), id.into()],
    ))
    .await
    .unwrap();
    // A server from before encryption, still running beside this one.
    edit.execute_unprepared(&format!(
        "UPDATE env_vars SET value = 'new', updated_at = NOW() WHERE id = {still_plain}"
    ))
    .await
    .unwrap();

    let backfill = fixture.backfill(KEY);
    let run = tokio::spawn(async move { backfill.run_until(&|| false).await });
    fixture.wait_for_blocked_row().await;
    edit.commit().await.unwrap();

    assert_eq!(
        run.await.unwrap().unwrap(),
        EnvVarEncryptionSummary {
            encrypted: 1,
            skipped: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        fixture.row(id).await.value,
        newer,
        "the edit's value is kept as it was written"
    );
    let row = fixture.row(still_plain).await;
    assert!(row.is_encrypted);
    assert_eq!(
        encryption(KEY).decrypt_string(&row.value).unwrap(),
        "new",
        "the latest value is the one encrypted"
    );
}

/// The wrong key file, and then the right one back: nothing is lost, whatever
/// it is that shows the key does not fit.
#[tokio::test]
async fn a_key_that_does_not_open_the_stored_values_changes_nothing() {
    let sealed = encryption(KEY).encrypt_string("saved").unwrap();
    for witness in [
        format!(
            "INSERT INTO env_vars(project_id, key, value, is_encrypted, created_at, updated_at) \
             SELECT id, 'SAVED', '{sealed}', TRUE, NOW(), NOW() FROM projects"
        ),
        format!(
            "INSERT INTO secrets(project_id, key, value, created_at, updated_at) \
             SELECT id, 'SAVED', '{sealed}', NOW(), NOW() FROM projects"
        ),
        format!(
            "INSERT INTO settings(id, data, created_at, updated_at) VALUES \
             (1, '{{\"multi_node\":{{\"cluster_ca_key_encrypted\":\"{sealed}\"}}}}', NOW(), NOW()) \
             ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data"
        ),
        // Not a value of an environment at all.
        format!(
            "INSERT INTO s3_sources (name, bucket_name, access_key_id, secret_key, region, \
             bucket_path, created_at, updated_at) \
             VALUES ('s', 'b', '{sealed}', '{sealed}', 'r', '/', NOW(), NOW())"
        ),
    ] {
        let Some(fixture) = Fixture::before_its_first_start().await else {
            return;
        };
        fixture.legacy("LEGACY", "still readable").await;
        fixture.execute(&witness).await;
        let before = fixture.json("SELECT * FROM env_vars ORDER BY id").await;

        for _ in 0..2 {
            fixture.start(OTHER_KEY).await;
            let error = fixture
                .backfill(OTHER_KEY)
                .run_until(&|| false)
                .await
                .expect_err(&witness);
            assert!(
                matches!(error, EnvVarEncryptionBackfillError::KeyNotRecorded),
                "{witness}: {error}"
            );
            assert_eq!(
                fixture.json("SELECT * FROM env_vars ORDER BY id").await,
                before,
                "{witness}: no row changed"
            );
        }
        assert!(fixture.audit.records().is_empty());

        fixture.start(KEY).await;
        assert_eq!(fixture.run().await, encrypted(1), "{witness}");
    }
}

#[tokio::test]
async fn a_stopping_server_leaves_the_rest_for_the_next_start() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    for n in 0..3 {
        fixture.legacy(&format!("KEY_{n}"), "value").await;
    }
    // Before the batch and before the first row it may go on; then it stops.
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let stopping = || asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 2;

    let summary = fixture.backfill(KEY).run_until(&stopping).await.unwrap();

    assert_eq!(
        summary,
        EnvVarEncryptionSummary {
            encrypted: 1,
            stopped: true,
            ..Default::default()
        }
    );
    assert_eq!(fixture.plain_text_count().await, 2);
    assert_eq!(fixture.run().await, encrypted(2));
}

#[tokio::test]
async fn a_start_with_nothing_left_is_one_query() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
            ])
            .into_connection(),
    );
    let audit = Arc::new(RecordingAudit::default());
    let backfill = EnvVarEncryptionBackfill::new(db.clone(), encryption(KEY), audit.clone());

    assert_eq!(
        backfill.run_until(&|| false).await.unwrap(),
        EnvVarEncryptionSummary::default()
    );

    drop(backfill);
    assert_eq!(Arc::try_unwrap(db).unwrap().into_transaction_log().len(), 1);
    assert!(audit.records().is_empty());
}

#[tokio::test]
async fn a_failing_database_ends_the_run_with_the_operation() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("gone".to_string())])
            .into_connection(),
    );
    let backfill =
        EnvVarEncryptionBackfill::new(db, encryption(KEY), Arc::new(RecordingAudit::default()));

    let error = backfill.run_until(&|| false).await.unwrap_err();

    assert!(matches!(
        error,
        EnvVarEncryptionBackfillError::Database {
            operation: "listing rows",
            ..
        }
    ));
}

#[tokio::test]
async fn a_row_that_fails_is_passed_over_and_tried_again_on_the_next_start() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    // More than two batches.
    fixture
        .execute(&format!(
            "INSERT INTO env_vars(project_id, key, value, created_at, updated_at) \
             SELECT {}, 'KEY_' || n, 'value ' || n, NOW(), NOW() FROM generate_series(1, 230) n",
            fixture.project_id
        ))
        .await;
    fixture
        .execute(
            "CREATE FUNCTION refuse_one_row() RETURNS TRIGGER AS $$ BEGIN \
                 IF NEW.key IN ('KEY_1', 'KEY_100') THEN RAISE EXCEPTION 'refused'; END IF; \
                 RETURN NEW; END; $$ LANGUAGE plpgsql; \
             CREATE TRIGGER refuse_one_row BEFORE UPDATE ON env_vars \
                 FOR EACH ROW EXECUTE FUNCTION refuse_one_row()",
        )
        .await;

    let first = tokio::time::timeout(Duration::from_secs(60), fixture.run())
        .await
        .expect("a failing row does not keep the run going");
    assert_eq!(
        first,
        EnvVarEncryptionSummary {
            encrypted: 228,
            failed: 2,
            ..Default::default()
        }
    );
    assert_eq!(
        fixture
            .json("SELECT key, value FROM env_vars WHERE NOT is_encrypted ORDER BY id")
            .await,
        serde_json::json!([
            {"key": "KEY_1", "value": "value 1"},
            {"key": "KEY_100", "value": "value 100"}
        ])
    );

    fixture
        .execute("DROP TRIGGER refuse_one_row ON env_vars; DROP FUNCTION refuse_one_row()")
        .await;
    assert_eq!(fixture.run().await, encrypted(2));
    let service = encryption(KEY);
    for row in env_vars::Entity::find()
        .all(fixture.database.connection())
        .await
        .unwrap()
    {
        assert_eq!(
            service.decrypt_string(&row.value).unwrap(),
            row.key.replace("KEY_", "value ")
        );
    }
}

#[tokio::test]
async fn two_control_planes_starting_together_share_the_rows() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let mut ids = Vec::new();
    for n in 0..40 {
        ids.push(
            fixture
                .legacy(&format!("KEY_{n}"), &format!("value {n}"))
                .await,
        );
    }
    let before = fixture.surroundings().await;
    let (one, two) = (fixture.backfill(KEY), fixture.backfill(KEY));
    let (one, two) = tokio::join!(one.run_until(&|| false), two.run_until(&|| false));
    let (one, two) = (one.unwrap(), two.unwrap());

    assert_eq!(one.encrypted + two.encrypted, 40, "{one:?} {two:?}");
    assert_eq!(one.failed + two.failed, 0, "{one:?} {two:?}");
    assert_eq!(fixture.surroundings().await, before);
    for (n, id) in ids.into_iter().enumerate() {
        assert_eq!(
            encryption(KEY)
                .decrypt_string(&fixture.row(id).await.value)
                .unwrap(),
            format!("value {n}"),
            "encrypted once"
        );
    }
}
