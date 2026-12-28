// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A program outside core has tables of its own with values the same
//! [`EncryptionService`] sealed, and adds their columns to the list.
//!
//! The list is process-wide, so this has a binary of its own, and one test.

#![allow(
    clippy::expect_used,
    reason = "an integration test asserts by failing, helper functions included"
)]

use std::sync::Arc;
use std::time::Duration;

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use temps_config::data_keys::guard::guard_tables;
use temps_config::data_keys::{DataKeys, Unopened};
use temps_config::reencryption::{progress, step, Step};
use temps_config::stored_values_check::{check_stored_values, misfits};
use temps_core::data_keys::KeyPurpose;
use temps_core::stored_encryption::{
    register, EncryptedColumn, Form, JsonField, Placement, ANY_KEY, ENCRYPTED_COLUMNS,
};
use temps_core::EncryptionService;
use temps_test_utils::TestDatabase;

const OWN: &[EncryptedColumn] = &[
    EncryptedColumn::new("outside_vaults", "token_encrypted")
        .sealed_for(KeyPurpose::EnvironmentSecrets),
    EncryptedColumn::new("outside_vaults", "options").placed_at(Placement::Json(&[JsonField {
        path: &["login", "password"],
        form: Form::Sealed,
        purpose: None,
    }])),
    // Every value of a document, whatever its name: there is none to look for.
    EncryptedColumn::new("outside_vaults", "headers").placed_at(Placement::Json(&[JsonField {
        path: &[ANY_KEY],
        form: Form::SealedOrPlain,
        purpose: None,
    }])),
];

async fn sql(db: &impl ConnectionTrait, text: &str) {
    db.execute_unprepared(text)
        .await
        .unwrap_or_else(|error| panic!("{text}: {error}"));
}

async fn work(db: &DatabaseConnection, encryption: &EncryptionService) -> Step {
    for _ in 0..500 {
        let done = step(db, encryption, 0).await.expect("a step");
        if done != Step::Worked {
            return done;
        }
    }
    panic!("it never ends");
}

/// As if the pause between two passes was over.
async fn rested(db: &impl ConnectionTrait) {
    sql(
        db,
        "UPDATE encryption_progress SET finished_at = finished_at - interval '2 hours'",
    )
    .await;
}

async fn stored(db: &impl ConnectionTrait) -> (String, String) {
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT token_encrypted, options #>> '{login,password}' AS password \
             FROM outside_vaults",
        ))
        .await
        .expect("it is read")
        .expect("a row");
    (
        row.try_get("", "token_encrypted").expect("the token"),
        row.try_get("", "password").expect("the password"),
    )
}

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

#[tokio::test]
async fn columns_of_a_program_outside_core_are_worked_on_once_it_adds_them() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption =
        Arc::new(EncryptionService::new("12345678901234567890123456789012").expect("a valid key"));
    // Sealed before data keys, and it opens all the time.
    let old = encryption.encrypt_string("a token").expect("it is sealed");
    let inside = encryption
        .encrypt_string("a password")
        .expect("it is sealed");
    sql(
        db.as_ref(),
        &format!(
            "CREATE TABLE outside_vaults (id bigint PRIMARY KEY, token_encrypted text, \
                                          options jsonb, headers jsonb);
             INSERT INTO outside_vaults VALUES
                 (7, '{old}', '{{\"login\": {{\"password\": \"{inside}\"}}, \"port\": 1}}',
                  '{{\"authorization\": \"{inside}\", \"accept\": \"text/plain\"}}');
             INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{old}');"
        ),
    )
    .await;

    // An installation in use has its values from before; a new one seals with
    // data keys from its first start. Either way a program that does not say
    // what a value is gets the key for provider credentials.
    let keys = DataKeys::new(
        db.clone(),
        encryption.clone(),
        Arc::new(encryption.local_key_provider()),
    );
    keys.ensure_derivation_key().await.expect("it is recorded");
    keys.start_sealing(Duration::ZERO)
        .await
        .expect("data keys are used from now on");
    keys.open(Unopened::Refuse).await.expect("the keys open");
    let ring = encryption.data_keys();
    let key_of = |value: &str| EncryptionService::data_key_of(value).expect("it is well formed");
    let plain_call = encryption.encrypt_string("x").expect("it is sealed");
    assert_eq!(
        key_of(&plain_call).as_ref(),
        ring.active(KeyPurpose::ProviderCredentials)
    );

    // Nobody added the columns: the work says so and is not finished.
    assert_eq!(work(&db, &encryption).await, Step::PassEnded);
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption).await, Step::Incomplete);
    let state = progress(db.as_ref())
        .await
        .expect("it is read")
        .expect("it started");
    assert_eq!(
        state.unregistered,
        [
            "outside_vaults.headers",
            "outside_vaults.options",
            "outside_vaults.token_encrypted"
        ]
    );
    assert_eq!(state.columns, ENCRYPTED_COLUMNS.len());
    assert_eq!(stored(db.as_ref()).await, (old.clone(), inside.clone()));

    // An update of the program adds them, and the work goes on by itself.
    register(OWN).expect("they are new");
    assert_eq!(misfits(db.as_ref()).await.expect("the schema is read"), []);
    assert_eq!(work(&db, &encryption).await, Step::PassEnded);
    let (token, password) = stored(db.as_ref()).await;
    assert_eq!(
        key_of(&token).as_ref(),
        ring.active(KeyPurpose::EnvironmentSecrets)
    );
    assert_eq!(
        key_of(&password).as_ref(),
        ring.active(KeyPurpose::ProviderCredentials)
    );
    let opened = |place: &str, value: &str| {
        String::from_utf8(encryption.decrypt_in(place, value).expect("it opens")).expect("text")
    };
    assert_eq!(opened("outside_vaults.token_encrypted", &token), "a token");
    assert_eq!(
        opened("outside_vaults.options/login", &password),
        "a password"
    );
    let headers = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT headers ->> 'authorization' AS sealed, headers ->> 'accept' AS plain \
             FROM outside_vaults",
        ))
        .await
        .expect("they are read")
        .expect("a row");
    let sealed: String = headers.try_get("", "sealed").expect("a header");
    assert_eq!(opened("outside_vaults.headers/*", &sealed), "a password");
    let plain: String = headers.try_get("", "plain").expect("a header");
    assert_eq!(plain, "text/plain");
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption).await, Step::Finished);
    let state = progress(db.as_ref())
        .await
        .expect("it is read")
        .expect("it started");
    assert!(state.finished_at.is_some() && state.unregistered.is_empty());
    assert_eq!(state.columns, ENCRYPTED_COLUMNS.len() + OWN.len());
    let check = check_stored_values(&db, &encryption)
        .await
        .expect("it is checked");
    assert_eq!((check.unreadable, check.unregistered), (vec![], vec![]));

    // Its tables are guarded like those of core.
    guard_tables(&db).await.expect("they are guarded");
    let error = db
        .execute_unprepared(&format!(
            "UPDATE outside_vaults SET headers = \
             jsonb_build_object('authorization', replace('{sealed}', 'tk1:', 'tk1:0'))"
        ))
        .await
        .expect_err("no such key is stored");
    assert!(
        error.to_string().contains("outside_vaults.headers"),
        "{error}"
    );

    // A column that cannot be worked on stops the check instead of being left
    // out.
    sql(
        db.as_ref(),
        "ALTER TABLE outside_vaults DROP CONSTRAINT outside_vaults_pkey",
    )
    .await;
    let error = check_stored_values(&db, &encryption)
        .await
        .expect_err("its rows cannot be named");
    assert!(
        error.to_string().contains(
            "outside_vaults.token_encrypted is in a table without a primary key; \
             outside_vaults.options is in"
        ),
        "{error}"
    );
}
