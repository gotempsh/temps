// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::sync::Arc;

use crate::data_keys::{DataKeys, Unopened};
use temps_core::stored_encryption::JsonField;
use temps_test_utils::TestDatabase;

const KEY: &str = "12345678901234567890123456789012";

/// A migrated database, or `None` when there is none to use here.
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

fn service() -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(KEY).expect("a valid key"))
}

fn keys(db: &Arc<DatabaseConnection>, encryption: &Arc<EncryptionService>) -> DataKeys {
    let provider = Arc::new(encryption.local_key_provider());
    DataKeys::new(db.clone(), encryption.clone(), provider)
}

async fn sql(db: &impl ConnectionTrait, text: &str) {
    db.execute_unprepared(text)
        .await
        .unwrap_or_else(|error| panic!("{text}: {error}"));
}

/// An installation from before data keys: `rows` registry logins, a JSON
/// document with a sealed value, and a project's wrapped key.
struct Before {
    encryption: Arc<EncryptionService>,
    project_key: String,
}

const DOCUMENT: &str = r#"{"zeta": 1.10, "agent_sandbox": {"api_key_encrypted": "SEALED"}, "big": 123456789012345678901234567890}"#;

async fn before(db: &Arc<DatabaseConnection>, rows: usize) -> Before {
    // Only what the job reads: the test does not depend on what else a login
    // or a project needs.
    sql(
        db.as_ref(),
        "DROP TABLE registry_logins CASCADE;
         CREATE TABLE registry_logins (id integer PRIMARY KEY, password_encrypted text NOT NULL);
         DROP TABLE workflow_project_keys CASCADE;
         CREATE TABLE workflow_project_keys (id uuid PRIMARY KEY, project_id integer NOT NULL,
                                             wrapped_key text);
         DELETE FROM settings;",
    )
    .await;
    let encryption = service();
    for id in 0..rows {
        insert_login(
            db.as_ref(),
            id,
            &encryption.encrypt_string(&secret(id)).unwrap(),
        )
        .await;
    }
    let document = DOCUMENT.replace(
        "SEALED",
        &encryption.encrypt_string("in a document").unwrap(),
    );
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO settings (id, data, created_at, updated_at) \
         VALUES (1, $1::text::jsonb, now(), now())",
        [document.into()],
    ))
    .await
    .expect("the settings are stored");
    let id = uuid::Uuid::new_v4().to_string();
    let project_key = encryption.create_project_data_key(7, &id).unwrap();
    sql(
        db.as_ref(),
        &format!("INSERT INTO workflow_project_keys VALUES ('{id}', 7, '{project_key}')"),
    )
    .await;
    Before {
        encryption,
        project_key,
    }
}

fn secret(id: usize) -> String {
    format!("secret of login {id}")
}

async fn insert_login(db: &impl ConnectionTrait, id: usize, value: &str) {
    sql(
        db,
        &format!("INSERT INTO registry_logins VALUES ({id}, '{value}')"),
    )
    .await;
}

async fn logins(db: &impl ConnectionTrait) -> Vec<(i32, String)> {
    db.query_all(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT id, password_encrypted FROM registry_logins ORDER BY id",
    ))
    .await
    .expect("the logins are read")
    .into_iter()
    .map(|row| {
        (
            row.try_get("", "id").unwrap(),
            row.try_get("", "password_encrypted").unwrap(),
        )
    })
    .collect()
}

/// Every login opens to its own secret, whichever key sealed it.
async fn every_login_opens(db: &impl ConnectionTrait, encryption: &EncryptionService) {
    for (id, value) in logins(db).await {
        assert_eq!(
            encryption.decrypt_string(&value).expect("it opens"),
            secret(id as usize)
        );
    }
}

/// Seal with data keys from now on, in `encryption`.
async fn sealing(db: &Arc<DatabaseConnection>, encryption: &Arc<EncryptionService>) {
    let keys = keys(db, encryption);
    keys.ensure_derivation_key()
        .await
        .expect("the key is recorded");
    keys.start_sealing(Duration::ZERO)
        .await
        .expect("the keys are stored");
    keys.open(Unopened::Refuse).await.expect("the keys open");
}

/// Work until a pass ends or everything is done, at most `limit` steps.
async fn work(db: &DatabaseConnection, encryption: &EncryptionService, limit: usize) -> Step {
    for _ in 0..limit {
        match step(db, encryption).await.expect("the step succeeds") {
            Step::Worked => {}
            other => return other,
        }
    }
    Step::Worked
}

/// As if the pause between two passes was over.
async fn rested(db: &impl ConnectionTrait) {
    sql(
        db,
        "UPDATE encryption_progress SET finished_at = finished_at - interval '1 hour'",
    )
    .await;
}

fn is_sealed_with_a_data_key(value: &str) -> bool {
    value.starts_with(DATA_KEY_PREFIX)
}

#[tokio::test]
async fn every_value_is_sealed_again_and_opens_to_the_same_secret() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before {
        encryption,
        project_key,
    } = before(&db, 45).await;
    // Nothing happens before an administrator asks.
    assert_eq!(step(&db, &encryption).await.unwrap(), Step::NotStarted);
    assert_eq!(progress(db.as_ref()).await.unwrap(), None);
    sealing(&db, &encryption).await;

    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    let state = progress(db.as_ref()).await.unwrap().expect("it started");
    assert_eq!(state.columns, state.columns_done);
    assert_eq!((state.resealed, state.looked_at), (47, 47));
    assert!(state.unreadable.is_empty(), "{state:?}");
    assert_eq!(state.finished_at, None, "another pass has to confirm it");

    every_login_opens(db.as_ref(), &encryption).await;
    assert!(logins(db.as_ref())
        .await
        .iter()
        .all(|(_, value)| is_sealed_with_a_data_key(value)));

    // Nothing else in the document changed, numbers included.
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT data::text AS data, data #>> '{agent_sandbox,api_key_encrypted}' AS sealed, \
             jsonb_set(data::jsonb, '{agent_sandbox,api_key_encrypted}', '\"SEALED\"')::text AS rest, \
             $$DOCUMENT$$::jsonb::text AS expected FROM settings"
                .replace("DOCUMENT", DOCUMENT),
        ))
        .await
        .unwrap()
        .expect("the settings");
    let text = |name: &str| row.try_get::<String>("", name).unwrap();
    assert!(is_sealed_with_a_data_key(&text("sealed")));
    assert_eq!(
        encryption.decrypt_string(&text("sealed")).unwrap(),
        "in a document"
    );
    assert_eq!(text("rest"), text("expected"));

    // The project's key is another ciphertext of the same key.
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT id::text AS id, wrapped_key FROM workflow_project_keys",
        ))
        .await
        .unwrap()
        .expect("the project key");
    let (id, wrapped): (String, String) = (
        row.try_get("", "id").unwrap(),
        row.try_get("", "wrapped_key").unwrap(),
    );
    assert!(is_sealed_with_a_data_key(&wrapped));
    let payload = encryption
        .encrypt_with_project_key(7, &id, &project_key, b"payload", b"run")
        .unwrap();
    assert_eq!(
        encryption
            .decrypt_with_project_key(7, &id, &wrapped, &payload, b"run")
            .unwrap(),
        b"payload"
    );

    // The confirming pass finds nothing, and then it stays finished.
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Finished);
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert_eq!((state.pass, state.resealed), (2, 0));
    assert!(state.finished_at.is_some());
}

/// Stop after every number of steps there is, start again as a new process, and
/// check that nothing was lost and the rest gets done.
#[tokio::test]
async fn an_interruption_at_any_step_loses_nothing_and_the_work_goes_on() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let before = before(&db, 45).await;
    sealing(&db, &before.encryption).await;
    let mut steps = 0;
    loop {
        // A new process each time: nothing is remembered but the database.
        let encryption = service();
        keys(&db, &encryption).open(Unopened::Refuse).await.unwrap();
        let step = step(&db, &encryption).await.unwrap();
        every_login_opens(db.as_ref(), &encryption).await;
        steps += 1;
        assert!(steps < 500, "it does not end");
        if step == Step::PassEnded {
            break;
        }
    }
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert_eq!((state.looked_at, state.resealed), (47, 47));
}

/// A batch whose transaction never commits leaves no trace.
#[tokio::test]
async fn a_batch_that_does_not_commit_changes_nothing() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 5).await;
    sealing(&db, &encryption).await;
    begin_pass(&db, 0).await.unwrap();
    let values = logins(db.as_ref()).await;
    let column = ENCRYPTED_COLUMNS
        .iter()
        .find(|column| column.table == "registry_logins")
        .unwrap();
    let progress = encryption_progress::Entity::find_by_id((
        column.table.to_string(),
        column.column.to_string(),
    ))
    .one(db.as_ref())
    .await
    .unwrap()
    .unwrap();
    let transaction = db.begin().await.unwrap();
    let done = batch(&transaction, &encryption, column, &progress)
        .await
        .unwrap();
    assert_eq!(done.resealed, 5);
    drop(transaction);
    assert_eq!(logins(db.as_ref()).await, values);
}

/// A trigger, a rule or a column that cuts text off would otherwise lose the
/// value.
#[tokio::test]
async fn a_database_that_stores_something_else_keeps_the_value_it_had() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 5).await;
    sealing(&db, &encryption).await;
    database
        .execute_sql(
            "CREATE FUNCTION cut_off() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN NEW.password_encrypted := left(NEW.password_encrypted, 40); \
             RETURN NEW; END $$",
        )
        .await
        .unwrap();
    database
        .execute_sql(
            "CREATE TRIGGER cut_off BEFORE UPDATE ON registry_logins \
             FOR EACH ROW EXECUTE FUNCTION cut_off()",
        )
        .await
        .unwrap();
    let values = logins(db.as_ref()).await;
    let error = loop {
        match step(db.as_ref(), &encryption).await {
            Ok(Step::Worked) => {}
            Ok(other) => panic!("the damage was not noticed: {other:?}"),
            Err(error) => break error,
        }
    };
    assert!(
        matches!(
            &error,
            ReencryptionError::NotStored {
                table: "registry_logins",
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(logins(db.as_ref()).await, values);
    every_login_opens(db.as_ref(), &encryption).await;
}

#[tokio::test]
async fn a_value_changed_at_the_same_time_wins() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 1).await;
    sealing(&db, &encryption).await;
    let column = ENCRYPTED_COLUMNS
        .iter()
        .find(|column| column.table == "registry_logins")
        .unwrap();
    let key = primary_key(db.as_ref(), column.table).await.unwrap();
    let read = logins(db.as_ref()).await[0].1.clone();
    // Somebody stores a new password after the job read the old one.
    let newer = encryption.encrypt_string("newer").unwrap();
    sql(
        db.as_ref(),
        &format!("UPDATE registry_logins SET password_encrypted = '{newer}'"),
    )
    .await;
    let Resealed::Value(replacement) = resealed(&encryption, column, &read, Some(&[])).unwrap()
    else {
        panic!("the value is sealed the old way");
    };
    let transaction = db.begin().await.unwrap();
    let row = ["0".to_string()];
    let replaced = replace(
        &transaction,
        column,
        &key,
        &row,
        "text",
        &read,
        &replacement,
    )
    .await
    .unwrap();
    transaction.commit().await.unwrap();
    assert!(!replaced);
    assert_eq!(logins(db.as_ref()).await[0].1, newer);
}

#[tokio::test]
async fn two_processes_share_the_work_while_values_are_written() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 200).await;
    // A process that has not noticed the new keys, and writes the old way.
    let behind = service();
    sealing(&db, &encryption).await;
    let other = service();
    keys(&db, &other).open(Unopened::Refuse).await.unwrap();

    let worker = |encryption: Arc<EncryptionService>| {
        let db = db.clone();
        async move {
            for _ in 0..500 {
                match step(&db, &encryption).await.expect("the step succeeds") {
                    Step::PassEnded | Step::Finished => return,
                    Step::Busy => tokio::time::sleep(Duration::from_millis(5)).await,
                    Step::Worked | Step::NotStarted => {}
                }
            }
            panic!("it does not end");
        }
    };
    let writer = async {
        for id in 0..100 {
            let value = behind.encrypt_string(&secret(id * 2)).unwrap();
            sql(
                db.as_ref(),
                &format!(
                    "UPDATE registry_logins SET password_encrypted = '{value}' WHERE id = {}",
                    id * 2
                ),
            )
            .await;
        }
    };
    tokio::join!(worker(encryption.clone()), worker(other), writer);
    every_login_opens(db.as_ref(), &encryption).await;

    // What the writer left behind the job is found by a later pass.
    for _ in 0..5 {
        rested(db.as_ref()).await;
        if work(&db, &encryption, 500).await == Step::Finished {
            break;
        }
    }
    let values = logins(db.as_ref()).await;
    assert_eq!(values.len(), 200);
    assert!(values
        .iter()
        .all(|(_, value)| is_sealed_with_a_data_key(value)));
    every_login_opens(db.as_ref(), &encryption).await;
    assert!(progress(db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .finished_at
        .is_some());
}

#[tokio::test]
async fn a_value_no_key_opens_stays_as_it_is_and_is_reported() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 2).await;
    let foreign = EncryptionService::new("abcdefghijklmnopqrstuvwxyz012345")
        .unwrap()
        .encrypt_string("sealed elsewhere")
        .unwrap();
    insert_login(db.as_ref(), 2, &foreign).await;
    insert_login(db.as_ref(), 3, "not even base64!").await;
    sealing(&db, &encryption).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Finished);
    let values = logins(db.as_ref()).await;
    assert_eq!(values[2].1, foreign);
    assert_eq!(values[3].1, "not even base64!");
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert_eq!(
        state.unreadable,
        [UnreadableValues {
            table: "registry_logins".to_string(),
            column: "password_encrypted".to_string(),
            rows: 2,
        }]
    );
}

/// Every registered column can be filtered, counted, read and written: no name,
/// type or primary key in the real schema breaks the statements.
#[tokio::test]
async fn the_statements_fit_every_registered_column() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = service();
    assert!(!holds_encrypted_values(db.as_ref()).await.unwrap());
    sealing(&db, &encryption).await;
    let ring = encryption.data_keys();
    let active = |purpose| ring.active(purpose).cloned();
    for column in ENCRYPTED_COLUMNS {
        let name = format!("{}.{}", column.table, column.column);
        let key = primary_key(db.as_ref(), column.table).await.unwrap();
        assert!(!key.is_empty(), "{name}");
        let data_type = data_type(db.as_ref(), column).await.unwrap();
        let data_type = data_type.unwrap_or_else(|| panic!("{name} does not exist"));
        assert!(
            matches!(
                data_type.as_str(),
                "text" | "json" | "jsonb" | "character varying"
            ),
            "{name} is {data_type}: a value sealed again is longer and may not fit"
        );
        let filter = Filter::new(column, Some(&active)).unwrap();
        // The cursor's comparison and the replacement, on no row.
        let mut values = filter.values;
        let nothing = key.iter().map(|_| None::<String>);
        let places: Vec<String> = nothing
            .zip(&key)
            .map(|(value, column)| {
                values.push(value.into());
                format!("${}::text::{}", values.len(), column.data_type)
            })
            .collect();
        let names: Vec<String> = key.iter().map(|column| quoted(&column.name)).collect();
        let statement = format!(
            "UPDATE {} SET {} = 'null'::text::{data_type} WHERE ({}) AND ({}) > ({})",
            quoted(column.table),
            quoted(column.column),
            filter.sql,
            names.join(", "),
            places.join(", ")
        );
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            statement,
            values,
        ))
        .await
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    }
    // An empty installation is done after one pass.
    assert_eq!(work(&db, &encryption, 500).await, Step::Finished);
}

#[tokio::test]
async fn a_new_installation_seals_with_data_keys_and_an_existing_one_waits() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = service();
    keys(&db, &encryption)
        .ensure_derivation_key()
        .await
        .unwrap();
    assert!(is_sealed_with_a_data_key(
        &encryption.encrypt_string("first").unwrap()
    ));

    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 1).await;
    let keys = keys(&db, &encryption);
    keys.ensure_derivation_key().await.unwrap();
    keys.open(Unopened::Refuse).await.unwrap();
    assert!(!is_sealed_with_a_data_key(
        &encryption.encrypt_string("later").unwrap()
    ));

    // Stored now, used only when every process has had time to open the keys.
    assert!(keys.start_sealing(Duration::from_secs(600)).await.unwrap());
    assert!(!keys.start_sealing(Duration::ZERO).await.unwrap(), "once");
    let opened = keys.open(Unopened::Refuse).await.unwrap();
    assert_eq!(opened.opened, 5);
    assert!(!is_sealed_with_a_data_key(
        &encryption.encrypt_string("still").unwrap()
    ));
    sql(
        db.as_ref(),
        "UPDATE encryption_data_keys SET active_from = now() WHERE active_from IS NOT NULL",
    )
    .await;
    keys.open(Unopened::Refuse).await.unwrap();
    assert!(is_sealed_with_a_data_key(
        &encryption.encrypt_string("now").unwrap()
    ));
}

#[test]
fn a_document_field_that_may_be_plain_is_left_alone_when_it_is() {
    static COLUMN: EncryptedColumn = EncryptedColumn {
        table: "git_providers",
        column: "auth_config",
        placement: Placement::Json(&[JsonField {
            path: &["token"],
            form: Form::SealedOrPlain,
            purpose: None,
        }]),
        binding: Binding::KeyOnly,
        purpose: KeyPurpose::ProviderCredentials,
    };
    let encryption = service();
    let mut ring = temps_core::data_keys::KeyRing::default();
    let id = KeyId::parse("p1").unwrap();
    let key = temps_core::data_keys::DataKey::generate().unwrap();
    ring.insert(id.clone(), KeyPurpose::ProviderCredentials, key);
    ring.activate(KeyPurpose::ProviderCredentials, id);
    encryption.install_data_keys(ring);
    let plain = r#"{"token": "ghp_plain"}"#;
    assert_eq!(
        resealed(&encryption, &COLUMN, plain, Some(&[])).unwrap(),
        Resealed::Nothing
    );
    let done = format!(
        r#"{{"token": "{}"}}"#,
        encryption.encrypt_string("token").unwrap()
    );
    assert_eq!(
        resealed(&encryption, &COLUMN, &done, Some(&[])).unwrap(),
        Resealed::Nothing
    );
}
