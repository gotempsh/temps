// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::sync::Arc;

use crate::data_keys::Unopened;
use crate::reencryption::{step, Step};
use temps_test_utils::TestDatabase;

const KEY: &str = "12345678901234567890123456789012";

async fn migrated() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            println!("Skipping: no database and no container runtime: {error:#}");
            None
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    }
}

async fn sql(db: &impl ConnectionTrait, text: &str) {
    db.execute_unprepared(text)
        .await
        .unwrap_or_else(|error| panic!("{text}: {error}"));
}

async fn text(db: &impl ConnectionTrait, query: &str) -> String {
    db.query_one(Statement::from_string(DatabaseBackend::Postgres, query))
        .await
        .unwrap_or_else(|error| panic!("{query}: {error}"))
        .expect("a row")
        .try_get("", "found")
        .expect("a text")
}

/// One server of an installation, with the keys that are stored.
struct Server {
    encryption: Arc<EncryptionService>,
    keys: DataKeys,
}

impl Server {
    async fn start(db: &Arc<DatabaseConnection>) -> Self {
        let encryption = Arc::new(EncryptionService::new(KEY).expect("a valid key"));
        let provider = Arc::new(encryption.local_key_provider());
        let keys = DataKeys::new(db.clone(), encryption.clone(), provider);
        keys.ensure_derivation_key().await.expect("it is recorded");
        keys.open(Unopened::Refuse).await.expect("the keys open");
        Self { encryption, keys }
    }

    async fn save(&self, db: &DatabaseConnection, day: &str, secret: &str) -> Result<(), String> {
        let sealed = self
            .encryption
            .encrypt_string_in("analytics_identity_salts.salt", secret)
            .map_err(|error| error.to_string())?;
        insert(db, day, &sealed).await
    }

    fn read(&self, sealed: &str) -> String {
        self.encryption
            .decrypt_string(sealed)
            .unwrap_or_else(|error| panic!("{sealed}: {error}"))
    }
}

async fn insert(db: &DatabaseConnection, day: &str, sealed: &str) -> Result<(), String> {
    db.execute_unprepared(&format!(
        "INSERT INTO analytics_identity_salts (day, salt) VALUES ('{day}', '{sealed}')"
    ))
    .await
    .map(|_| ())
    .map_err(|error| error.to_string())
}

async fn salt(db: &DatabaseConnection, day: &str) -> String {
    text(
        db,
        &format!("SELECT salt AS found FROM analytics_identity_salts WHERE day = '{day}'"),
    )
    .await
}

/// An installation from before data keys, with one stored secret; and what a
/// restore to that moment does to the tables.
async fn from_before(db: &Arc<DatabaseConnection>) -> impl Fn() -> String {
    let old = EncryptionService::new(KEY)
        .expect("a valid key")
        .encrypt_string("from before")
        .expect("it is sealed");
    insert(db, "2026-01-01", &old).await.expect("it is stored");
    move || {
        format!(
            "DELETE FROM encryption_data_keys WHERE purpose <> 'derivation';
             UPDATE encryption_installation SET sealing_from = NULL, sealing_began_at = NULL,
                    reencryption_pass = 0, reencrypted_at = NULL;
             DELETE FROM encryption_progress;
             DELETE FROM analytics_identity_salts;
             INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{old}')"
        )
    }
}

#[tokio::test]
async fn every_table_with_secrets_is_guarded_once_and_can_still_be_changed() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    // Whatever made it, only the columns it has are guarded.
    sql(
        db.as_ref(),
        "DROP TRIGGER IF EXISTS sealed_value_has_its_key ON webhooks",
    )
    .await;
    guard_tables(&db).await.expect("they are guarded");
    assert_eq!(guard_tables(&db).await.expect("they are"), 0);
    let guarded = existing(db.as_ref()).await.expect("they are read");
    for column in temps_core::stored_encryption::ENCRYPTED_COLUMNS {
        assert_eq!(
            guarded[column.table].get(&guarded_name(column)),
            Some(&sealed_in(column)),
            "{}.{}",
            column.table,
            column.column
        );
    }
    // One that was switched off, or knows less, is made again.
    sql(
        db.as_ref(),
        "ALTER TABLE webhooks DISABLE TRIGGER sealed_value_has_its_key;
         DROP TRIGGER sealed_value_has_its_key ON projects;
         CREATE TRIGGER sealed_value_has_its_key BEFORE INSERT OR UPDATE ON projects
             FOR EACH ROW EXECUTE FUNCTION sealed_value_has_its_key('of_another_program', 'x')",
    )
    .await;
    assert_eq!(guard_tables(&db).await.expect("they are guarded"), 2);
    let guarded = existing(db.as_ref()).await.expect("they are read");
    assert!(guarded["webhooks"].contains_key("secret"));
    assert!(guarded["projects"].contains_key("of_another_program"));
    assert!(guarded["projects"].contains_key("gitlab_webhook_signing_token"));

    // A later release changes and drops columns, and what is left goes on.
    let server = Server::start(&db).await;
    server.save(&db, "2026-01-01", "a").await.expect("stored");
    sql(
        db.as_ref(),
        "ALTER TABLE analytics_identity_salts ALTER COLUMN salt TYPE varchar(4000);
         UPDATE analytics_identity_salts SET salt = salt || '';
         ALTER TABLE analytics_identity_salts DROP COLUMN salt CASCADE;
         INSERT INTO analytics_identity_salts (day) VALUES ('2026-01-02')",
    )
    .await;
}

#[tokio::test]
async fn the_database_refuses_a_secret_whose_key_it_does_not_have() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let _restore = from_before(&db).await;
    let server = Server::start(&db).await;
    server
        .keys
        .start_sealing(Duration::ZERO)
        .await
        .expect("it starts, and guards the tables first");
    server.keys.open(Unopened::Refuse).await.expect("open");
    server.save(&db, "2026-01-02", "kept").await.expect("saved");

    // The key cannot go while something it sealed is being stored.
    let saving = db.begin().await.expect("a transaction");
    let sealed = server
        .encryption
        .encrypt_string_in("analytics_identity_salts.salt", "at the same time")
        .expect("it is sealed");
    sql(
        &saving,
        &format!(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-03', '{sealed}')"
        ),
    )
    .await;
    let deleting = db.begin().await.expect("a transaction");
    let error = deleting
        .execute_unprepared("SET LOCAL lock_timeout = '300ms'; DELETE FROM encryption_data_keys")
        .await
        .expect_err("it waits");
    assert!(error.to_string().contains("lock timeout"), "{error}");
    deleting.rollback().await.expect("it is undone");
    saving.commit().await.expect("it is stored");

    sql(
        db.as_ref(),
        "DELETE FROM encryption_data_keys WHERE purpose <> 'derivation'",
    )
    .await;
    let refused = server
        .save(&db, "2026-01-04", "lost")
        .await
        .expect_err("its key is gone");
    assert!(
        refused.contains("nothing was saved") && refused.contains("analytics_identity_salts.salt"),
        "{refused}"
    );
    // What is there can be edited, whatever its value is, and an ordinary text is
    // one also when it looks like a sealed value at first.
    sql(
        db.as_ref(),
        "UPDATE analytics_identity_salts SET day = day + 100 WHERE day = '2026-01-02'",
    )
    .await;
    for ordinary in ["tk1:", "tk1:k1:", "tk1:k1:a note"] {
        insert(&db, "2026-02-01", ordinary).await.expect("a text");
        sql(
            db.as_ref(),
            "DELETE FROM analytics_identity_salts WHERE day = '2026-02-01'",
        )
        .await;
    }
    // PostgreSQL's tools put a backup back in the order they like.
    for (name, passes) in [("psql", true), ("pg_restore", true), ("something", false)] {
        let restoring = db.begin().await.expect("a transaction");
        sql(
            &restoring,
            &format!("SET LOCAL application_name = '{name}'"),
        )
        .await;
        let stored = restoring
            .execute_unprepared(&format!(
                "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-02-02', '{sealed}')"
            ))
            .await;
        assert_eq!(stored.is_ok(), passes, "{name}");
    }
}

/// Two servers go on after their database was restored to a time before the start.
#[tokio::test]
async fn no_secret_is_lost_when_the_database_is_restored_under_running_servers() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let restore = from_before(&db).await;
    let first = Server::start(&db).await;
    first
        .keys
        .start_sealing(Duration::ZERO)
        .await
        .expect("it starts");
    first.keys.open(Unopened::Refuse).await.expect("open");
    let second = Server::start(&db).await;
    for server in [&first, &second] {
        assert!(server.keys.look_for_keys().await.expect("they are there"));
    }
    assert_eq!(
        step(&db, &first.encryption, 0).await.expect("a step"),
        Step::Worked
    );

    sql(db.as_ref(), &restore()).await;
    // Before either server has looked: neither a save nor the job stores anything.
    second
        .save(&db, "2026-01-02", "too late")
        .await
        .expect_err("the database refuses it");
    assert_eq!(
        step(&db, &first.encryption, 0).await.expect("it begins"),
        Step::Worked
    );
    assert!(matches!(
        step(&db, &first.encryption, 0).await,
        Err(ReencryptionError::KeysGone)
    ));
    assert!(first.keys.missing().is_some() && second.keys.missing().is_none());
    assert_eq!(
        step(&db, &first.encryption, 0).await.expect("no more"),
        Step::NotStarted
    );
    // From the next look on, nothing is sealed.
    assert!(!second.keys.look_for_keys().await.expect("it looks"));
    for server in [&first, &second] {
        let refused = server
            .save(&db, "2026-01-02", "too late")
            .await
            .expect_err("nothing is sealed");
        assert!(refused.starts_with("Nothing was saved"), "{refused}");
        assert!(matches!(
            server.keys.start_sealing(Duration::ZERO).await,
            Err(DataKeyError::KeysGone)
        ));
        assert_eq!(
            server.read(&salt(&db, "2026-01-01").await),
            "from before",
            "what is there still opens"
        );
    }

    // After a restart it is the installation it was.
    let restarted = Server::start(&db).await;
    assert_eq!(restarted.keys.sealing_from().await.expect("read"), None);
    assert_eq!(
        restarted.read(&salt(&db, "2026-01-01").await),
        "from before"
    );
    restarted
        .save(&db, "2026-01-02", "again")
        .await
        .expect("it is saved");
    assert!(!salt(&db, "2026-01-02").await.contains(':'));
    // A server that was not restarted yet does not mind the new one.
    assert!(!first.keys.look_for_keys().await.expect("it looks"));
}

/// A restore makes the triggers last. What is saved until then names a key nobody
/// stored, and the server that has it puts the value right.
#[tokio::test]
async fn a_secret_saved_during_the_restore_is_put_back_under_the_installation_key() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let restore = from_before(&db).await;
    let server = Server::start(&db).await;
    server
        .keys
        .start_sealing(Duration::ZERO)
        .await
        .expect("it starts");
    server.keys.open(Unopened::Refuse).await.expect("open");
    let sealed = |place: &str, secret: &str| {
        server
            .encryption
            .encrypt_string_in(place, secret)
            .expect("it is sealed")
    };
    let slipped = sealed("analytics_identity_salts.salt", "slipped in");
    let license = sealed("settings.data/geo", "a license");
    let key_id = "0a5dd1f2-1b7c-4b43-8d4f-6d3fb3f7a001";
    let project_key = server
        .encryption
        .create_project_data_key(7, key_id)
        .expect("it is sealed");
    assert_eq!(put_back(&db, &server.encryption).await.expect("no"), 0);

    sql(db.as_ref(), &restore()).await;
    sql(
        db.as_ref(),
        &format!(
            "DROP FUNCTION sealed_value_has_its_key() CASCADE;
             DROP TABLE workflow_project_keys CASCADE;
             CREATE TABLE workflow_project_keys (id uuid PRIMARY KEY, project_id integer NOT NULL,
                                                 wrapped_key text);
             INSERT INTO workflow_project_keys VALUES ('{key_id}', 7, '{project_key}');
             INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-02', '{slipped}');
             DELETE FROM settings;
             INSERT INTO settings (id, data, created_at, updated_at) VALUES (1,
                 '{{\"geo\": {{\"maxmind_license_key_encrypted\": \"{license}\"}}, \"port\": 1.50}}',
                 now(), now())"
        ),
    )
    .await;
    assert!(!server.keys.look_for_keys().await.expect("it looks"));

    // Not while the restore is still writing the rows of the keys.
    sql(
        db.as_ref(),
        "CREATE TABLE later AS SELECT * FROM encryption_installation;
         DELETE FROM encryption_installation",
    )
    .await;
    assert_eq!(put_back(&db, &server.encryption).await.expect("no"), 0);
    sql(
        db.as_ref(),
        "INSERT INTO encryption_installation SELECT * FROM later",
    )
    .await;

    assert_eq!(put_back(&db, &server.encryption).await.expect("yes"), 3);
    assert_eq!(put_back(&db, &server.encryption).await.expect("no"), 0);
    // A server that knows the installation key only.
    let restarted = Server::start(&db).await;
    assert_eq!(restarted.keys.sealing_from().await.expect("read"), None);
    assert_eq!(restarted.read(&salt(&db, "2026-01-02").await), "slipped in");
    let license = text(
        db.as_ref(),
        "SELECT data #>> '{geo,maxmind_license_key_encrypted}' AS found FROM settings",
    )
    .await;
    assert_eq!(restarted.read(&license), "a license");
    let wrapped = text(
        db.as_ref(),
        "SELECT wrapped_key AS found FROM workflow_project_keys",
    )
    .await;
    assert!(!wrapped.contains(':'));
    restarted
        .encryption
        .decrypt_with_aad(&wrapped, &project_key_binding(7, key_id))
        .expect("it is bound as before");
}

/// The restore was of a newer backup: for a while there were no keys.
#[tokio::test]
async fn a_server_goes_on_when_its_keys_come_back() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let server = Server::start(&db).await;
    assert_eq!(
        server.encryption.data_keys().active_ids().count(),
        temps_core::data_keys::KeyPurpose::ALL.len() - 1,
        "a new installation seals with them at once"
    );
    sql(
        db.as_ref(),
        "ALTER TABLE encryption_data_keys RENAME TO away",
    )
    .await;
    assert!(!server.keys.look_for_keys().await.expect("it looks"));
    server.save(&db, "2026-01-01", "x").await.expect_err("no");
    sql(
        db.as_ref(),
        "ALTER TABLE away RENAME TO encryption_data_keys",
    )
    .await;
    assert!(server.keys.look_for_keys().await.expect("it looks"));
    server.save(&db, "2026-01-01", "x").await.expect("yes");
}

/// A restore can leave the open connections unable to read anything. Without new
/// ones the server would never see that its keys are gone.
#[tokio::test]
async fn connections_that_cannot_read_any_more_are_replaced() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let server = Server::start(&db).await;
    let pool = db.get_postgres_connection_pool();
    let mut held = Vec::new();
    for _ in 0..3 {
        let mut connection = pool.acquire().await.expect("a connection");
        // That role can read no table of ours.
        sqlx::Executor::execute(&mut *connection, "SET ROLE pg_monitor")
            .await
            .expect("it is set");
        held.push(connection);
    }
    // Those not taken have the rights to read, and are closed for the test.
    while let Some(idle) = pool.try_acquire() {
        idle.close().await.expect("it is closed");
    }
    drop(held);
    // Connections go back to the pool in the background.
    while pool.num_idle() < 3 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server
        .keys
        .look_for_keys()
        .await
        .expect_err("no connection can read");
    assert!(
        server.keys.missing().is_none(),
        "that says nothing about the keys"
    );

    replace_broken_connections(&db).await;
    assert!(server.keys.look_for_keys().await.expect("a new one reads"));
    let connections = pool.size();
    replace_broken_connections(&db).await;
    assert_eq!(pool.size(), connections, "those that work stay");
}

/// Only the wrapped forms are deleted: everything still opens here, and nothing
/// would after the next start. Putting the rows back is all it takes.
#[tokio::test]
async fn nothing_is_saved_while_the_wrapped_keys_are_gone() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let first = Server::start(&db).await;
    let second = Server::start(&db).await;
    first.save(&db, "2026-01-01", "a").await.expect("saved");
    assert_eq!(
        step(&db, &first.encryption, 0).await.expect("it begins"),
        Step::Worked
    );
    sql(
        db.as_ref(),
        "CREATE TABLE backup AS SELECT * FROM encryption_data_key_wraps;
         DELETE FROM encryption_data_key_wraps",
    )
    .await;

    // Before anybody has looked, the database refuses, and so does the job.
    let refused = first
        .save(&db, "2026-01-02", "b")
        .await
        .expect_err("no start could open it");
    assert!(refused.contains("nothing was saved"), "{refused}");
    assert!(matches!(
        step(&db, &first.encryption, 0).await,
        Err(ReencryptionError::KeysGone)
    ));
    assert!(!second.keys.look_for_keys().await.expect("it looks"));
    for server in [&first, &second] {
        let missing = server.keys.missing().expect("something is");
        assert!(matches!(missing, DataKeyError::KeysDamaged));
        assert!(missing.to_string().contains("Do not restart"), "{missing}");
        let refused = server
            .save(&db, "2026-01-02", "b")
            .await
            .expect_err("nothing is sealed");
        assert!(refused.starts_with("Nothing was saved"), "{refused}");
        assert_eq!(server.read(&salt(&db, "2026-01-01").await), "a");
        // It does not put anything under the installation key either.
        assert_eq!(put_back(&db, &server.encryption).await.expect("no"), 0);
    }
    let encryption = Arc::new(EncryptionService::new(KEY).expect("a valid key"));
    let provider = Arc::new(encryption.local_key_provider());
    let error = DataKeys::new(db.clone(), encryption, provider)
        .open(Unopened::Refuse)
        .await
        .expect_err("a start needs them");
    assert!(
        error.to_string().contains("restore it from a backup"),
        "{error}"
    );

    // One of them alone is not enough, whichever it is.
    sql(
        db.as_ref(),
        "INSERT INTO encryption_data_key_wraps SELECT b.* FROM backup b
         JOIN encryption_data_keys k ON k.id = b.data_key_id WHERE k.purpose <> 'derivation'",
    )
    .await;
    assert!(!first.keys.look_for_keys().await.expect("it looks"));
    sql(
        db.as_ref(),
        "INSERT INTO encryption_data_key_wraps SELECT * FROM backup ON CONFLICT DO NOTHING",
    )
    .await;
    for (server, day) in [(&first, "2026-01-02"), (&second, "2026-01-03")] {
        assert!(server.keys.look_for_keys().await.expect("it looks"));
        assert!(server.keys.missing().is_none());
        server.save(&db, day, "b").await.expect("it goes on");
    }
    assert_eq!(
        step(&db, &first.encryption, 0).await.expect("it goes on"),
        Step::Worked
    );
    let restarted = Server::start(&db).await;
    assert_eq!(restarted.read(&salt(&db, "2026-01-03").await), "b");
}

/// The keys, their wrapped forms and the row that says that they are in use are
/// all gone. That looks like a database from before data keys, but every start
/// needs the row, so nobody is told to restart.
#[tokio::test]
async fn a_restart_is_not_advised_when_the_installation_is_gone_too() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let server = Server::start(&db).await;
    server.save(&db, "2026-01-01", "a").await.expect("saved");
    let tables = [
        "encryption_installation",
        "encryption_data_keys",
        "encryption_data_key_wraps",
    ];
    for table in tables {
        sql(
            db.as_ref(),
            &format!("CREATE TABLE backup_{table} AS SELECT * FROM {table}"),
        )
        .await;
    }
    for table in tables {
        sql(db.as_ref(), &format!("DELETE FROM {table}")).await;
    }

    assert!(!server.keys.look_for_keys().await.expect("it looks"));
    let missing = server.keys.missing().expect("something is");
    assert!(matches!(missing, DataKeyError::KeysDamaged), "{missing}");
    let refused = server
        .save(&db, "2026-01-02", "b")
        .await
        .expect_err("nothing is sealed");
    for text in [missing.to_string(), refused] {
        assert!(text.contains("encryption_installation"), "{text}");
        assert!(text.contains("o not restart Temps before that"), "{text}");
        assert!(!text.contains("then restart"), "{text}");
    }
    // What the advice is about: no start would succeed.
    let encryption = Arc::new(EncryptionService::new(KEY).expect("a valid key"));
    let provider = Arc::new(encryption.local_key_provider());
    let start = DataKeys::new(db.clone(), encryption.clone(), provider);
    let error = start
        .ensure_derivation_key()
        .await
        .expect_err("a start needs the row");
    assert!(
        error.to_string().contains("Restore its row from a backup"),
        "{error}"
    );

    // The rows are all it takes.
    for table in tables {
        sql(
            db.as_ref(),
            &format!("INSERT INTO {table} SELECT * FROM backup_{table}"),
        )
        .await;
    }
    assert!(server.keys.look_for_keys().await.expect("it looks"));
    server
        .save(&db, "2026-01-02", "b")
        .await
        .expect("it goes on");
    assert_eq!(server.read(&salt(&db, "2026-01-01").await), "a");
}
