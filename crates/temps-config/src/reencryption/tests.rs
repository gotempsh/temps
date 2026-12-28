// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::sync::Arc;

use crate::data_keys::{DataKeys, Unopened};
use temps_core::stored_encryption::ENCRYPTED_COLUMNS;
use temps_test_utils::TestDatabase;

const KEY: &str = "12345678901234567890123456789012";

/// A migrated database, or `None` when there is none to use here.
pub(super) async fn migrated() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            println!("Skipping: no database and no container runtime: {error:#}");
            None
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    }
}

pub(super) fn service() -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(KEY).expect("a valid key"))
}

pub(super) fn keys(db: &Arc<DatabaseConnection>, encryption: &Arc<EncryptionService>) -> DataKeys {
    let provider = Arc::new(encryption.local_key_provider());
    DataKeys::new(db.clone(), encryption.clone(), provider)
}

pub(super) async fn sql(db: &impl ConnectionTrait, text: &str) {
    db.execute_unprepared(text)
        .await
        .unwrap_or_else(|error| panic!("{text}: {error}"));
}

/// An installation from before data keys: `rows` registry logins, a JSON
/// document with a sealed value, and a project's wrapped key.
pub(super) struct Before {
    pub(super) encryption: Arc<EncryptionService>,
    project_key: String,
}

const DOCUMENT: &str = r#"{"zeta": 1.10, "agent_sandbox": {"api_key_encrypted": "SEALED"}, "big": 123456789012345678901234567890}"#;

pub(super) async fn before(db: &Arc<DatabaseConnection>, rows: usize) -> Before {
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

pub(super) fn secret(id: usize) -> String {
    format!("secret of login {id}")
}

pub(super) async fn insert_login(db: &impl ConnectionTrait, id: usize, value: &str) {
    sql(
        db,
        &format!("INSERT INTO registry_logins VALUES ({id}, '{value}')"),
    )
    .await;
}

pub(super) async fn logins(db: &impl ConnectionTrait) -> Vec<(i32, String)> {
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
pub(super) async fn every_login_opens(db: &impl ConnectionTrait, encryption: &EncryptionService) {
    for (id, value) in logins(db).await {
        assert_eq!(
            encryption.decrypt_string(&value).expect("it opens"),
            secret(id as usize)
        );
    }
}

/// Seal with data keys from now on, in `encryption`.
pub(super) async fn sealing(db: &Arc<DatabaseConnection>, encryption: &Arc<EncryptionService>) {
    let keys = keys(db, encryption);
    keys.ensure_derivation_key()
        .await
        .expect("the key is recorded");
    keys.start_sealing(Duration::ZERO)
        .await
        .expect("the keys are stored");
    keys.open(Unopened::Refuse).await.expect("the keys open");
}

/// The key is put on record while it opens everything, so that what does not open
/// later is no doubt about it.
async fn recorded(db: &Arc<DatabaseConnection>, encryption: &Arc<EncryptionService>) {
    keys(db, encryption)
        .ensure_derivation_key()
        .await
        .expect("the key is recorded");
}

/// Work until a pass ends or everything is done, at most `limit` steps.
pub(super) async fn work(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    limit: usize,
) -> Step {
    for _ in 0..limit {
        match step(db, encryption, 0).await.expect("the step succeeds") {
            Step::Worked => {}
            other => return other,
        }
    }
    Step::Worked
}

/// As if the pause between two passes was over.
pub(super) async fn rested(db: &impl ConnectionTrait) {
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
    assert_eq!(step(&db, &encryption, 0).await.unwrap(), Step::NotStarted);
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
        let step = step(&db, &encryption, 0).await.unwrap();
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
        match step(db.as_ref(), &encryption, 0).await {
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
                match step(&db, &encryption, 0).await.expect("the step succeeds") {
                    Step::PassEnded | Step::Finished | Step::Incomplete => return,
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

/// A server started with another key file cannot open anything. The values are in
/// order all the same, so it reports none of them, neither before the work is
/// done nor when it is looked over again.
#[tokio::test]
async fn a_server_without_the_keys_reports_no_value() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 2).await;
    sealing(&db, &encryption).await;
    let without = Arc::new(EncryptionService::new("abcdefghijklmnopqrstuvwxyz012345").unwrap());
    keys(&db, &without)
        .open(Unopened::Report)
        .await
        .expect("an administrator lets it start");

    assert_eq!(work(&db, &without, 500).await, Step::NotStarted);
    assert!(progress(db.as_ref()).await.unwrap().is_none());

    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Finished);
    sql(
        db.as_ref(),
        "UPDATE encryption_installation SET checked_at = checked_at - interval '2 days'",
    )
    .await;
    check_at_start(db.as_ref(), &without).await.unwrap();
    assert_eq!(work(&db, &without, 500).await, Step::NotStarted);
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert!(state.finished_at.is_some());
    assert!(state.unreadable.is_empty());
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
    recorded(&db, &encryption).await;
    insert_login(db.as_ref(), 2, &foreign).await;
    insert_login(db.as_ref(), 3, "not even base64!").await;
    sealing(&db, &encryption).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Incomplete);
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
            row_ids: vec!["2".to_string(), "3".to_string()],
        }]
    );
    assert!(state.is_incomplete());
    assert_eq!(state.finished_at, None, "never finished with values left");

    // Looking again changes nothing, and is still not the end.
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Incomplete);
    assert_eq!(logins(db.as_ref()).await, values);

    // Somebody enters one again and removes the other.
    let entered = encryption
        .encrypt_string_in("registry_logins.password_encrypted", &secret(2))
        .unwrap();
    sql(
        db.as_ref(),
        &format!(
            "UPDATE registry_logins SET password_encrypted = '{entered}' WHERE id = 2;
             DELETE FROM registry_logins WHERE id = 3;"
        ),
    )
    .await;
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Finished);
    every_login_opens(db.as_ref(), &encryption).await;
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert!(state.finished_at.is_some() && state.unreadable.is_empty());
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
    // Also for whoever does not say what the value is for, as a program outside
    // core may not: then it is the key for provider credentials.
    let ring = encryption.data_keys();
    let first = encryption.encrypt_string("first").unwrap();
    let key = EncryptionService::data_key_of(&first).unwrap();
    assert!(key.is_some());
    assert_eq!(key.as_ref(), ring.active(KeyPurpose::ProviderCredentials));
    let first = encryption
        .encrypt_string_in("secrets.value", "first")
        .unwrap();
    let key = EncryptionService::data_key_of(&first).unwrap();
    assert_eq!(key.as_ref(), ring.active(KeyPurpose::EnvironmentSecrets));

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
    for plain in [
        "ghp_plain",
        "tk1:p1:",
        "tk1:p1:a token of their own",
        "tk1:p1:x:y",
    ] {
        assert_eq!(
            resealed(
                &encryption,
                &COLUMN,
                &format!(r#"{{"token": "{plain}"}}"#),
                Some(&[])
            )
            .unwrap(),
            Resealed::Nothing,
            "{plain}"
        );
    }
    let done = format!(
        r#"{{"token": "{}"}}"#,
        encryption
            .encrypt_string_in("git_providers.auth_config/token", "token")
            .unwrap()
    );
    assert_eq!(
        resealed(&encryption, &COLUMN, &done, Some(&[])).unwrap(),
        Resealed::Nothing
    );
}

/// A secret can be a text that starts like a sealed value. It was not sealed
/// twice, and is sealed again like any other.
#[test]
fn a_secret_that_starts_like_a_sealed_value_is_one_like_any_other() {
    let encryption = service();
    let column = &EncryptedColumn::new("webhooks", "secret");
    let column: &'static EncryptedColumn = Box::leak(Box::new(*column));
    let secret = "tk1:p1:my own secret";
    let before = encryption.encrypt_string(secret).unwrap();
    let mut ring = temps_core::data_keys::KeyRing::default();
    let id = KeyId::parse("p1").unwrap();
    let key = temps_core::data_keys::DataKey::generate().unwrap();
    ring.insert(id.clone(), KeyPurpose::ProviderCredentials, key);
    ring.activate(KeyPurpose::ProviderCredentials, id);
    encryption.install_data_keys(ring);
    let Resealed::Value(now) = resealed(&encryption, column, &before, Some(&[])).unwrap() else {
        panic!("it is sealed again");
    };
    assert_eq!(
        encryption.decrypt_in("webhooks.secret", &now).unwrap(),
        secret.as_bytes()
    );
}

/// A sealed value says which column it is for. One without a column gets it, and
/// one somebody copied from another column is named and left alone, although it
/// opens.
#[tokio::test]
async fn a_value_is_sealed_for_its_column_and_one_of_another_column_is_reported() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 0).await;
    sealing(&db, &encryption).await;
    let unplaced = encryption.encrypt_string(&secret(0)).unwrap();
    let moved = encryption
        .encrypt_string_in("s3_sources.secret_key", &secret(1))
        .unwrap();
    // Somebody who changes what a value says about itself only breaks it.
    let relabelled = moved.replace(
        "s3_sources.secret_key",
        "registry_logins.password_encrypted",
    );
    assert_ne!(moved, relabelled);
    for (id, value) in [&unplaced, &moved, &relabelled].into_iter().enumerate() {
        insert_login(db.as_ref(), id, value).await;
    }
    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Incomplete);
    let values = logins(db.as_ref()).await;
    let place = "registry_logins.password_encrypted";
    assert_eq!(
        EncryptionService::place_of(&values[0].1).unwrap(),
        Some(place)
    );
    assert_eq!(
        *encryption.decrypt_in(place, &values[0].1).unwrap(),
        *secret(0).as_bytes()
    );
    assert_eq!((&values[1].1, &values[2].1), (&moved, &relabelled));
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert_eq!(state.unreadable.len(), 1);
    assert_eq!(state.unreadable[0].row_ids, ["1", "2"]);
}

/// A column on no list keeps the work from being finished, until its values are
/// gone.
#[tokio::test]
async fn the_work_is_not_finished_while_a_column_on_no_list_holds_a_sealed_value() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = service();
    let sealed = encryption.encrypt_string("of another program").unwrap();
    sealing(&db, &encryption).await;
    sql(
        db.as_ref(),
        &format!(
            "CREATE TABLE outside_unlisted (id integer PRIMARY KEY, value text);
             INSERT INTO outside_unlisted VALUES (1, '{sealed}');"
        ),
    )
    .await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Incomplete);
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert_eq!(state.unregistered, ["outside_unlisted.value"]);
    assert!(state.is_incomplete() && state.finished_at.is_none());
    assert_eq!(state.columns, ENCRYPTED_COLUMNS.len());

    // Looking again, an hour later, comes to the same end.
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Incomplete);
    sql(db.as_ref(), "DROP TABLE outside_unlisted").await;
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Finished);
}

/// The history of a secret records what somebody changed, and a credential is
/// checked again when it is another one. Sealing it again is neither.
#[tokio::test]
async fn sealing_a_value_again_is_no_change_to_the_triggers_of_its_table() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = service();
    let sealed = |value: &str| encryption.encrypt_string(value).unwrap();
    // Only the tables with triggers matter here, not what they point to.
    sql(
        db.as_ref(),
        "DO $$ DECLARE c record; BEGIN
             FOR c IN SELECT conrelid::regclass AS t, conname FROM pg_constraint
                 WHERE contype = 'f' AND connamespace = current_schema()::regnamespace
             LOOP EXECUTE format('ALTER TABLE %s DROP CONSTRAINT IF EXISTS %I', c.t, c.conname);
             END LOOP;
         END $$;",
    )
    .await;
    sql(
        db.as_ref(),
        &format!(
            "INSERT INTO env_vars (id, project_id, key, value, is_encrypted, created_at, updated_at)
                 VALUES (1, 1, 'A', '{variable}', true, now(), now());
             INSERT INTO secrets (id, project_id, key, value, created_at, updated_at)
                 VALUES (1, 1, 'B', '{secret}', now(), now());
             INSERT INTO http_checks (project_id, env_var_id, name, encrypted_spec, last_result,
                                      last_checked_at, next_check_at)
                 VALUES (1, 1, 'of a variable', '{spec}', to_jsonb('valid'::text), now(), now() + interval '1 day');
             INSERT INTO http_checks (project_id, secret_id, name, encrypted_spec, last_result,
                                      last_checked_at, next_check_at)
                 VALUES (1, 1, 'of a secret', '{spec}', to_jsonb('valid'::text), now(), now() + interval '1 day');
             INSERT INTO env_check_detection (env_var_id, observed_updated_at) VALUES (1, now());
             INSERT INTO secret_check_detection (secret_id) VALUES (1);",
            variable = sealed("a variable"),
            secret = sealed("a secret"),
            spec = sealed("a spec"),
        ),
    )
    .await;
    let look = || async {
        db.query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT jsonb_build_array(
                 (SELECT jsonb_agg(to_jsonb(h) ORDER BY h.id) FROM env_var_history h),
                 (SELECT jsonb_agg(to_jsonb(h) ORDER BY h.id) FROM secret_history h),
                 (SELECT jsonb_agg(to_jsonb(d)) FROM env_check_detection d),
                 (SELECT jsonb_agg(to_jsonb(d)) FROM secret_check_detection d),
                 (SELECT jsonb_agg(to_jsonb(c) - 'encrypted_spec' ORDER BY c.id) FROM http_checks c)
             )::text AS state",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<String>("", "state")
        .unwrap()
    };
    let before = look().await;
    sealing(&db, &encryption).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert_eq!(state.resealed, 4);
    assert_eq!(look().await, before);

    // An edit is still one.
    sql(
        db.as_ref(),
        &format!(
            "UPDATE secrets SET value = '{}', updated_at = now()",
            sealed("another secret")
        ),
    )
    .await;
    assert_ne!(look().await, before);
}

/// What a workflow stored before its project had a key is bound to its row, and is
/// sealed again with the same binding. Its text comes from the same SQL the check
/// uses, which a test in `temps-workflows` compares with the code.
#[tokio::test]
async fn a_value_bound_to_its_row_is_sealed_again_and_stays_bound() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = service();
    let run = "11111111-1111-4111-8111-111111111111";
    let bound =
        |field: &str| format!("temps-workflows/v1|project:7|environment:3|run:{run}|{field}");
    let of = |field: &str| {
        encryption
            .encrypt_with_aad(field.as_bytes(), bound(field).as_bytes())
            .unwrap()
    };
    let with_project_key = "pk1:22222222-2222-4222-8222-222222222222:c2VhbGVk";
    sql(
        db.as_ref(),
        &format!(
            "DROP TABLE workflow_steps, workflow_runs CASCADE;
             CREATE TABLE workflow_runs (id uuid PRIMARY KEY, project_id integer,
                 environment_id integer, input_encrypted text, output_encrypted text,
                 error_encrypted text, has_blob_payloads boolean NOT NULL DEFAULT false);
             CREATE TABLE workflow_steps (run_id uuid, sequence integer, result_encrypted text,
                 error_encrypted text, PRIMARY KEY (run_id, sequence));
             INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{}');
             INSERT INTO workflow_runs VALUES
                 ('{run}', 7, 3, '{}', '{with_project_key}', NULL);",
            // Something the installation key is recognized by.
            encryption.encrypt_string("salt").unwrap(),
            of("input"),
        ),
    )
    .await;
    recorded(&db, &encryption).await;
    sql(
        db.as_ref(),
        &format!(
            "INSERT INTO workflow_steps VALUES ('{run}', 4, '{}', '{}')",
            of("step-4-result"),
            // Put where it does not belong.
            of("step-4-result"),
        ),
    )
    .await;
    sealing(&db, &encryption).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT r.input_encrypted, r.output_encrypted, s.result_encrypted, \
                    s.error_encrypted FROM workflow_runs r, workflow_steps s",
        ))
        .await
        .unwrap()
        .unwrap();
    let stored = |name: &str| row.try_get::<String>("", name).unwrap();
    for (column, field) in [
        ("input_encrypted", "input"),
        ("result_encrypted", "step-4-result"),
    ] {
        let value = stored(column);
        assert!(is_sealed_with_a_data_key(&value), "{value}");
        let opened = encryption
            .decrypt_with_aad(&value, bound(field).as_bytes())
            .unwrap();
        assert_eq!(opened, field.as_bytes());
        assert!(encryption.decrypt(&value).is_err(), "it is still bound");
    }
    assert_eq!(stored("output_encrypted"), with_project_key);
    assert!(!is_sealed_with_a_data_key(&stored("error_encrypted")));
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    let named: Vec<_> = state
        .unreadable
        .iter()
        .map(|values| (values.table.as_str(), values.column.as_str()))
        .collect();
    assert_eq!(named, [("workflow_steps", "error_encrypted")]);
}

/// A release from before data keys takes a value it cannot open for a plain one
/// and encrypts it. That opens, but not to the secret.
#[tokio::test]
async fn a_value_an_older_release_sealed_again_is_reported_and_kept() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 1).await;
    let older_release = service();
    sealing(&db, &encryption).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    let twice = older_release
        .encrypt_string(&logins(db.as_ref()).await[0].1)
        .unwrap();
    insert_login(db.as_ref(), 1, &twice).await;
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Incomplete);
    assert_eq!(logins(db.as_ref()).await[1].1, twice);
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert_eq!(state.unreadable[0].row_ids, ["1"]);

    // And where a marker is in front of the value, as in the settings of an MCP
    // server.
    let column = ENCRYPTED_COLUMNS
        .iter()
        .find(|column| column.table == "project_mcp_definitions")
        .unwrap();
    let marker = "temps-encrypted-v1:";
    let once = |value: &str| format!("{marker}{}", older_release.encrypt_string(value).unwrap());
    let place = "project_mcp_definitions.config/env";
    let sealed = format!(
        "{marker}{}",
        encryption.encrypt_string_in(place, "secret").unwrap()
    );
    let document = |value: &str| format!(r#"{{"env": {{"TOKEN": "{value}"}}}}"#);
    for (value, expected) in [
        (once("secret"), None),
        (sealed.clone(), Some(Resealed::Nothing)),
        (once(&sealed), Some(Resealed::Unreadable)),
        (once(&once("secret")), Some(Resealed::Unreadable)),
    ] {
        let result = resealed(&encryption, column, &document(&value), Some(&[])).unwrap();
        match expected {
            Some(expected) => assert_eq!(result, expected),
            None => assert!(matches!(result, Resealed::Value(_))),
        }
    }
}

/// What an older release needs to start is the first to go, whatever else could be
/// worked on at the same time.
#[tokio::test]
async fn nothing_is_sealed_again_before_the_settings() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 1).await;
    sealing(&db, &encryption).await;
    assert_eq!(step(&db, &encryption, 0).await.unwrap(), Step::Worked);
    let done = || async {
        db.query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT table_name FROM encryption_progress WHERE looked_at > 0 OR total IS NOT NULL",
        ))
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get::<String>("", "table_name").unwrap())
        .collect::<Vec<_>>()
    };
    // Another process has it: there is nothing else to do meanwhile.
    let other = db.begin().await.unwrap();
    sql(
        &other,
        "SELECT 1 FROM encryption_progress WHERE table_name = 'settings' FOR UPDATE",
    )
    .await;
    assert_eq!(step(&db, &encryption, 0).await.unwrap(), Step::Busy);
    other.rollback().await.unwrap();
    assert!(done().await.is_empty());
    assert_eq!(step(&db, &encryption, 0).await.unwrap(), Step::Worked);
    assert_eq!(done().await, ["settings"]);
}

/// Finished work is looked over again, and what turned up in the old format is
/// sealed again and stays on record.
#[tokio::test]
async fn a_value_put_back_from_a_backup_is_found_after_the_work_is_finished() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 2).await;
    let old = logins(db.as_ref()).await[1].1.clone();
    sealing(&db, &encryption).await;
    let finish = || async {
        assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
        rested(db.as_ref()).await;
        assert_eq!(work(&db, &encryption, 500).await, Step::Finished);
    };
    finish().await;
    let state = || async { progress(db.as_ref()).await.unwrap().unwrap() };
    assert_eq!(state().await.old_format_found, None);

    sql(
        db.as_ref(),
        &format!("UPDATE registry_logins SET password_encrypted = '{old}' WHERE id = 1"),
    )
    .await;
    // The last look is recent: nothing happens yet, not at a start either.
    assert_eq!(step(&db, &encryption, 0).await.unwrap(), Step::Finished);
    check_at_start(&db, &encryption).await.unwrap();
    assert!(state().await.finished_at.is_some());

    sql(
        db.as_ref(),
        "UPDATE encryption_installation SET checked_at = now() - interval '25 hours'",
    )
    .await;
    assert_eq!(step(&db, &encryption, 0).await.unwrap(), Step::Worked);
    let found = state().await;
    assert_eq!(found.finished_at, None);
    let reported = found.old_format_found.expect("it is on record");
    assert_eq!(reported.values.len(), 1);
    assert_eq!(reported.values[0].table, "registry_logins");
    assert_eq!(reported.values[0].row_ids, ["1"]);
    finish().await;
    every_login_opens(db.as_ref(), &encryption).await;
    assert!(is_sealed_with_a_data_key(&logins(db.as_ref()).await[1].1));
    assert_eq!(state().await.old_format_found, Some(reported));

    // A server that starts looks too, unless somebody just did, and in order means
    // that nothing changes.
    sql(
        db.as_ref(),
        "UPDATE encryption_installation SET checked_at = now() - interval '2 hours'",
    )
    .await;
    let pass = state().await.pass;
    check_at_start(&db, &encryption).await.unwrap();
    assert_eq!(state().await.pass, pass);
    assert!(checked_within(db.as_ref(), CHECKED_BEFORE_START)
        .await
        .unwrap());

    // A look in the future is one before the clock was set back: it does not put
    // off the next one.
    sql(
        db.as_ref(),
        "UPDATE encryption_installation SET checked_at = now() + interval '3 days'",
    )
    .await;
    assert!(!checked_within(db.as_ref(), CHECKED_BEFORE_START)
        .await
        .unwrap());
}

/// Large values are read a few at a time, and none is left out.
#[tokio::test]
async fn large_values_are_read_in_smaller_pages() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 0).await;
    let large = PAGE_BYTES as usize / 2;
    for id in 0..5 {
        // Base64 makes it a third longer: one fits a page and two do not.
        let text = format!("{}{id}", "x".repeat(large));
        insert_login(db.as_ref(), id, &encryption.encrypt_string(&text).unwrap()).await;
    }
    let read = db
        .query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            page_of(
                &["id::text AS k0".to_string()],
                "password_encrypted",
                "registry_logins",
                &["id".to_string()],
                BATCH,
            ),
        ))
        .await
        .unwrap();
    assert!((1..=2).contains(&read.len()), "{} rows", read.len());
    sealing(&db, &encryption).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    for (id, value) in logins(db.as_ref()).await {
        assert!(is_sealed_with_a_data_key(&value));
        assert!(encryption
            .decrypt_string(&value)
            .unwrap()
            .ends_with(&format!("x{id}")));
    }
}

/// The database's clock was set back between two passes: the pause between them is
/// over, and does not last until the time comes round again.
#[tokio::test]
async fn a_clock_that_is_set_back_does_not_hold_up_the_next_pass() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 3).await;
    sealing(&db, &encryption).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    sql(
        db.as_ref(),
        "UPDATE encryption_progress SET finished_at = finished_at + interval '5 days'",
    )
    .await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Finished);
    every_login_opens(db.as_ref(), &encryption).await;
}

/// What a person accepted does not keep the work from being finished, and stays as
/// it is.
#[tokio::test]
async fn accepted_values_are_left_alone_and_the_work_is_finished() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 3).await;
    let earlier = EncryptionService::new(&"b".repeat(64)).unwrap();
    let lost = earlier.encrypt_string("lost").unwrap();
    recorded(&db, &encryption).await;
    insert_login(db.as_ref(), 100, &lost).await;
    sealing(&db, &encryption).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::PassEnded);
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 500).await, Step::Incomplete);
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert_eq!(state.finished_at, None);
    assert_eq!(state.unreadable[0].row_ids, ["100"]);

    let (decided, ()) = keys(&db, &encryption)
        .decide_unreadable(
            "registry_logins",
            "password_encrypted",
            crate::unreadable_values::Decision::Accept,
            1,
            |_, _| Box::pin(async { Ok(()) }),
        )
        .await
        .unwrap();
    assert_eq!(decided.values.rows, 1);
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert!(state.unreadable.is_empty(), "{state:?}");
    for _ in 0..4 {
        rested(db.as_ref()).await;
        if work(&db, &encryption, 500).await == Step::Finished {
            break;
        }
    }
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert!(state.finished_at.is_some(), "{state:?}");
    assert_eq!(state.accepted, 1);
    let kept = logins(db.as_ref()).await;
    assert_eq!(kept.last().unwrap(), &(100, lost));
}
