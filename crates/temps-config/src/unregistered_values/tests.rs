// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use temps_core::data_keys::{DataKey, KeyId, KeyPurpose, KeyRing};
use temps_test_utils::TestDatabase;

const KEY: &str = "12345678901234567890123456789012";
const OTHER_KEY: &str = "abcdefghijklmnopqrstuvwxyz012345";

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

async fn found(db: &impl ConnectionTrait, encryption: &EncryptionService) -> Vec<String> {
    let mut found = Vec::new();
    let columns = text_columns(db, &BTreeSet::new())
        .await
        .expect("the columns are listed");
    for column in columns {
        if holds_unregistered(db, encryption, &column)
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", column.name()))
        {
            found.push(column.name());
        }
    }
    found
}

#[tokio::test]
async fn a_sealed_value_in_a_column_on_no_list_is_found_wherever_it_is() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = EncryptionService::new(KEY).expect("a valid key");
    // What a migrated database holds is not sealed, or is registered.
    assert_eq!(found(db.as_ref(), &encryption).await, Vec::<String>::new());

    let seal = |value: &str| encryption.encrypt_string(value).expect("it is sealed");
    let foreign = EncryptionService::new(OTHER_KEY)
        .expect("a valid key")
        .encrypt_string("not ours")
        .expect("it is sealed");
    let mut ring = KeyRing::default();
    let id = KeyId::generate().expect("an id");
    ring.insert(
        id.clone(),
        KeyPurpose::ProviderCredentials,
        DataKey::generate().expect("a key"),
    );
    encryption.install_data_keys(ring);
    let named = encryption
        .encrypt_with_data_key_and_aad(&id, b"bound", b"to something")
        .expect("it is sealed");
    for sql in [
        "CREATE TABLE outside_whole (id bigint PRIMARY KEY, value text, note varchar(500))"
            .to_string(),
        format!(
            "INSERT INTO outside_whole VALUES (1, NULL, '{foreign}'), \
             (2, '{}', 'temps/a/path/that/has/many/parts/and/is/longer/than/forty/characters')",
            seal("one")
        ),
        "CREATE TABLE outside_json (options jsonb, list text[], raw json)".to_string(),
        format!(
            "INSERT INTO outside_json VALUES ('{{\"a\": [{{\"b\": \"mark:v1:{}\"}}]}}', \
             ARRAY['x', '{}'], '{{\"plain\": \"{}\"}}')",
            seal("two"),
            seal("three"),
            "a".repeat(64),
        ),
        "CREATE TABLE outside_bound (id integer PRIMARY KEY, sealed text)".to_string(),
        format!("INSERT INTO outside_bound VALUES (1, '{named}')"),
        // A document that is on the list, with a sealed value in another field.
        format!(
            "INSERT INTO settings (id, data, created_at, updated_at) VALUES (1, \
             '{{\"agent_sandbox\": {{\"api_key_encrypted\": \"{}\"}}, \"elsewhere\": \"{}\"}}', \
             now(), now()) ON CONFLICT (id) DO UPDATE SET data = excluded.data",
            seal("listed"),
            seal("four")
        ),
    ] {
        database.execute_sql(&sql).await.expect("it is stored");
    }
    assert_eq!(
        found(db.as_ref(), &encryption).await,
        [
            "outside_bound.sealed",
            "outside_json.list",
            "outside_json.options",
            "outside_whole.value",
            "settings.data"
        ]
    );
}

/// The id of a key is no secret: a log line, a note or a script can name it.
#[tokio::test]
async fn an_ordinary_text_that_names_a_key_is_no_sealed_value() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = EncryptionService::new(KEY).expect("a valid key");
    let mut ring = KeyRing::default();
    let id = KeyId::generate().expect("an id");
    let purpose = KeyPurpose::ProviderCredentials;
    ring.insert(id.clone(), purpose, DataKey::generate().expect("a key"));
    ring.activate(purpose, id.clone());
    encryption.install_data_keys(ring);
    let sealed = encryption
        .encrypt_string_in("webhooks.secret", "a secret")
        .expect("it is sealed");
    let long = "a-path/that-is-longer/than-forty/characters-and-goes-on";
    for sql in [
        "CREATE TABLE outside_notes (id integer PRIMARY KEY, value text)".to_string(),
        format!(
            "INSERT INTO outside_notes VALUES (1, 'tk1:{id}:'), (2, 'grep tk1:{id}: in the dump'),
                 (3, 'tk1:{id}:webhooks.secret:'), (4, 'tk1:{id}:see {long}'),
                 (5, 'tk1:{id}:{long}')"
        ),
    ] {
        database.execute_sql(&sql).await.expect("it is stored");
    }
    assert_eq!(found(db.as_ref(), &encryption).await, Vec::<String>::new());
    // One inside a longer text is found.
    database
        .execute_sql(&format!(
            "INSERT INTO outside_notes VALUES (6, 'export SECRET=[{sealed}]')"
        ))
        .await
        .expect("it is stored");
    assert_eq!(
        found(db.as_ref(), &encryption).await,
        ["outside_notes.value"]
    );
}

/// The end of a table is looked at too: that is where a program that was added
/// later writes.
#[tokio::test]
async fn a_value_behind_many_rows_is_found_by_primary_key() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = EncryptionService::new(KEY).expect("a valid key");
    let rows = ROWS * 3;
    for sql in [
        "CREATE TABLE outside_long (id integer PRIMARY KEY, value text)".to_string(),
        format!("INSERT INTO outside_long SELECT n, 'plain' FROM generate_series(1, {rows}) n"),
        format!(
            "INSERT INTO outside_long VALUES ({rows} + 1, '{}')",
            encryption.encrypt_string("late").expect("it is sealed")
        ),
        "ANALYZE outside_long".to_string(),
    ] {
        database.execute_sql(&sql).await.expect("it is stored");
    }
    assert_eq!(
        found(db.as_ref(), &encryption).await,
        ["outside_long.value"]
    );
}

#[tokio::test]
async fn a_column_another_process_knows_is_not_looked_at() {
    let Some(database) = migrated().await else {
        return;
    };
    database
        .execute_sql("CREATE TABLE outside_known (id integer PRIMARY KEY, value text)")
        .await
        .expect("the table is made");
    let names = |elsewhere: BTreeSet<String>| async move {
        text_columns(database.connection_arc().as_ref(), &elsewhere)
            .await
            .expect("the columns are listed")
            .iter()
            .map(TextColumn::name)
            .collect::<BTreeSet<_>>()
    };
    let known = names(BTreeSet::from(["outside_known.value".to_string()])).await;
    assert!(!known.contains("outside_known.value"));
    // A document that is on the list can hold a value in another field.
    assert!(known.contains("settings.data"));
    assert!(!known.contains("s3_sources.secret_key"));
}
