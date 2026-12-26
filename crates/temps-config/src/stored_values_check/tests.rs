// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use temps_core::data_keys::KeyPurpose;
use temps_core::stored_encryption::Placement;
use temps_core::stored_encryption::ENCRYPTED_COLUMNS;
use temps_test_utils::TestDatabase;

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

/// One check runs at a time in a process, and tests share one.
async fn checked(db: &DatabaseConnection, encryption: &EncryptionService) -> StoredValuesCheck {
    for _ in 0..600 {
        match check_stored_values(db, encryption).await {
            Err(StoredValuesCheckError::Running) => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            result => return result.expect("the values are checked"),
        }
    }
    panic!("another check never ended");
}

const PROJECT: i32 = 7;
const RUN: &str = "11111111-1111-4111-8111-111111111111";
const KEY: &str = "22222222-2222-4222-8222-222222222222";

fn unreadable(table: &str, column: &str, row_ids: &[&str]) -> UnreadableValues {
    UnreadableValues {
        table: table.to_string(),
        column: column.to_string(),
        rows: row_ids.len() as i64,
        row_ids: row_ids.iter().map(ToString::to_string).collect(),
    }
}

/// The statements fit the real schema, and an empty database is fine.
#[tokio::test]
async fn nothing_stored_opens() {
    let Some(database) = migrated().await else {
        return;
    };
    let encryption = EncryptionService::new(&"a".repeat(64)).unwrap();
    let check = checked(&database.connection_arc(), &encryption).await;
    assert!(check.every_value_opens());
    assert_eq!(check.columns, ENCRYPTED_COLUMNS.len());
    assert_eq!(check.undecided, []);
    assert_eq!(check.unregistered, Vec::<String>::new());
}

#[tokio::test]
async fn every_kind_of_value_is_opened_and_the_ones_that_do_not_are_named() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let right = EncryptionService::new(&"a".repeat(64)).unwrap();
    let wrong = EncryptionService::new(&"b".repeat(64)).unwrap();
    let of_run = |field: &str| {
        format!("temps-workflows/v1|project:{PROJECT}|environment:3|run:{RUN}|{field}")
    };
    let bound = |field: &str| {
        right
            .encrypt_for_with_aad(
                KeyPurpose::EnvironmentSecrets,
                b"x",
                of_run(field).as_bytes(),
            )
            .unwrap()
    };
    let wrapped = right.create_project_data_key(PROJECT, KEY).unwrap();
    let with_project_key = right
        .encrypt_with_project_key(PROJECT, KEY, &wrapped, b"x", of_run("output").as_bytes())
        .unwrap();
    // More than a page, so the check has to go on after one.
    let logins: Vec<String> = (0..PAGE + 5)
        .map(|id| {
            let value = right.encrypt_string("password").unwrap();
            format!("({id}, '{value}')")
        })
        .collect();
    let own = |value: &str| right.encrypt_string(value).unwrap();
    // Only what the check reads: the test does not depend on what else a row
    // needs.
    for statement in [
        "DROP TABLE registry_logins, workflow_project_keys, workflow_steps, workflow_runs CASCADE"
            .to_string(),
        "CREATE TABLE registry_logins (id integer PRIMARY KEY, password_encrypted text)"
            .to_string(),
        "CREATE TABLE workflow_project_keys (id uuid PRIMARY KEY, project_id integer, \
         wrapped_key text)"
            .to_string(),
        "CREATE TABLE workflow_runs (id uuid PRIMARY KEY, project_id integer, \
         environment_id integer, input_encrypted text, output_encrypted text, \
         error_encrypted text)"
            .to_string(),
        "CREATE TABLE workflow_steps (run_id uuid, sequence integer, result_encrypted text, \
         error_encrypted text, PRIMARY KEY (run_id, sequence))"
            .to_string(),
        format!("INSERT INTO registry_logins VALUES {}", logins.join(", ")),
        format!("INSERT INTO workflow_project_keys VALUES ('{KEY}', {PROJECT}, '{wrapped}')"),
        format!(
            "INSERT INTO workflow_runs VALUES ('{RUN}', {PROJECT}, 3, '{}', 'pk1:{KEY}:{}', NULL)",
            bound("input"),
            with_project_key
        ),
        format!(
            "INSERT INTO workflow_steps VALUES ('{RUN}', 4, '{}', '{}')",
            bound("step-4-result"),
            bound("step-4-error")
        ),
        "INSERT INTO git_providers (id, name, provider_type, auth_method, auth_config, \
         webhook_secret, is_active, is_default, created_at, updated_at) VALUES \
         (1, 'g', 'gitea', 'pat', '{\"token\":\"YSB0b2tlbiBvZiBmb3J0eSBjaGFyYWN0ZXJzLCBsaWtlIG1hbnkgYXJl\"}', NULL, true, false, now(), now()), \
         (2, 'h', 'gitea', 'pat', '{\"token\":\"plain\"}', \
          '3f786850e387550fdab836ed7e6dc881de23001b9d2a4d06a0b3cb8fcc2fd1e4', true, false, \
          now(), now())"
            .to_string(),
    ] {
        database
            .execute_sql(&statement)
            .await
            .expect("it is stored");
    }
    let stored = "SELECT md5(string_agg(t::text, '' ORDER BY id)) AS sum FROM registry_logins t";
    let sum = || async {
        database.query_sql(stored).await.unwrap()[0]
            .try_get::<String>("", "sum")
            .unwrap()
    };
    let before = sum().await;

    let check = checked(&db, &right).await;
    assert_eq!(check.unreadable, []);
    // Nobody can tell a token stored as it is from one that does not open, unless it
    // cannot be a sealed one, like the second and the webhook secret `temps setup`
    // wrote.
    assert_eq!(
        check.undecided,
        [unreadable("git_providers", "auth_config", &["1"])]
    );
    assert_eq!(check.rows, PAGE as i64 + 5 + 1 + 2 + 2 + 3);

    // A value another key sealed, a damaged one, and two that were put where they
    // do not belong.
    for statement in [
        format!(
            "UPDATE registry_logins SET password_encrypted = '{}' WHERE id = {}",
            wrong.encrypt_string("password").unwrap(),
            PAGE + 1
        ),
        "UPDATE registry_logins SET password_encrypted = left(password_encrypted, 20) WHERE id = 3"
            .to_string(),
        "UPDATE workflow_steps SET result_encrypted = error_encrypted".to_string(),
        "UPDATE workflow_runs SET error_encrypted = output_encrypted".to_string(),
        format!(
            "INSERT INTO registry_logins VALUES (1000, '{}')",
            own("fine")
        ),
    ] {
        database
            .execute_sql(&statement)
            .await
            .expect("it is stored");
    }
    let check = checked(&db, &right).await;
    let last = (PAGE + 1).to_string();
    assert_eq!(
        check.unreadable,
        [
            unreadable("registry_logins", "password_encrypted", &["3", &last]),
            unreadable("workflow_runs", "error_encrypted", &[RUN]),
            unreadable("workflow_steps", "result_encrypted", &[&format!("{RUN},4")]),
        ]
    );

    // A project's erased key makes its payloads unreadable on purpose.
    database
        .execute_sql("UPDATE workflow_project_keys SET wrapped_key = NULL")
        .await
        .unwrap();
    let check = checked(&db, &right).await;
    assert!(check
        .unreadable
        .iter()
        .all(|values| values.table != "workflow_runs"));

    // With the wrong key nothing opens, and still nothing is changed.
    let changed = sum().await;
    let check = checked(&db, &wrong).await;
    let logins = &check.unreadable[0];
    assert_eq!(logins.rows, PAGE as i64 + 5);
    assert_eq!(logins.row_ids.len(), ROWS_NAMED);
    assert_eq!(sum().await, changed);
    assert_ne!(before, changed);
}

/// The workflow columns are the only ones tried with a text of their own.
#[test]
fn a_column_with_a_text_of_its_own_is_a_whole_value() {
    for column in ENCRYPTED_COLUMNS {
        if let Binding::Row(_) = column.binding {
            assert!(
                matches!(column.placement, Placement::Whole(_)),
                "{column:?}"
            );
        }
    }
}

/// A value copied to another column opens, and is not what belongs there. One in
/// a column on no list is not Temps' to seal again.
#[tokio::test]
async fn a_value_of_another_column_and_one_in_an_unknown_column_are_named() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = EncryptionService::new(&"a".repeat(64)).unwrap();
    let mut ring = temps_core::data_keys::KeyRing::default();
    let id = temps_core::data_keys::KeyId::generate().unwrap();
    let key = temps_core::data_keys::DataKey::generate().unwrap();
    ring.insert(id.clone(), KeyPurpose::ProviderCredentials, key);
    ring.activate(KeyPurpose::ProviderCredentials, id);
    encryption.install_data_keys(ring);
    let of = |place: &str| encryption.encrypt_string_in(place, "password").unwrap();
    for statement in [
        "DROP TABLE registry_logins CASCADE".to_string(),
        "CREATE TABLE registry_logins (id integer PRIMARY KEY, password_encrypted text)"
            .to_string(),
        format!(
            "INSERT INTO registry_logins VALUES (1, '{}'), (2, '{}')",
            of("registry_logins.password_encrypted"),
            of("webhooks.secret")
        ),
        "CREATE TABLE outside_unlisted (id integer PRIMARY KEY, value jsonb)".to_string(),
        format!(
            "INSERT INTO outside_unlisted VALUES (1, '{{\"token\": \"{}\"}}')",
            encryption.encrypt_string("of another program").unwrap()
        ),
    ] {
        database
            .execute_sql(&statement)
            .await
            .expect("it is stored");
    }
    let check = checked(&db, &encryption).await;
    assert_eq!(
        check.unreadable,
        [unreadable("registry_logins", "password_encrypted", &["2"])]
    );
    assert_eq!(check.unregistered, ["outside_unlisted.value"]);
    assert_eq!((check.old_format, check.other_key), (vec![], 0));

    // What is still sealed as before, twice, or without naming its column.
    let old = EncryptionService::new(&"a".repeat(64)).unwrap();
    let sealed = of("registry_logins.password_encrypted");
    for (id, value) in [
        (3, old.encrypt_string("password").unwrap()),
        (4, old.encrypt_string(&sealed).unwrap()),
        (5, encryption.encrypt_string("password").unwrap()),
    ] {
        database
            .execute_sql(&format!(
                "INSERT INTO registry_logins VALUES ({id}, '{value}')"
            ))
            .await
            .expect("it is stored");
    }
    let check = checked(&db, &encryption).await;
    assert_eq!(
        check.unreadable,
        [unreadable(
            "registry_logins",
            "password_encrypted",
            &["2", "4"]
        )]
    );
    assert_eq!(
        check.old_format,
        [unreadable("registry_logins", "password_encrypted", &["3"])]
    );
    assert_eq!(check.other_key, 1);
}
