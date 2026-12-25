// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use sea_orm::PaginatorTrait;
use temps_core::data_keys::DataKey;
use temps_test_utils::TestDatabase;

const KEY: &str = "12345678901234567890123456789012";
const OTHER_KEY: &str = "abcdefghijklmnopqrstuvwxyz012345";
const DOMAIN: &str = "temps:test:v1";

fn service(key: &str) -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(key).expect("a valid key"))
}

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

async fn store(
    db: &DatabaseConnection,
    provider: &dyn KeyProvider,
    id: &str,
    purpose: KeyPurpose,
    key: &DataKey,
) {
    let key_id = KeyId::parse(id).expect("a valid id");
    let wrapped = provider
        .wrap(&key_id, purpose, key)
        .await
        .expect("the key is sealed");
    encryption_data_keys::Entity::insert(encryption_data_keys::ActiveModel {
        id: Set(id.to_string()),
        purpose: Set(purpose.as_str().to_string()),
        created_at: Set(chrono::Utc::now()),
    })
    .on_conflict(OnConflict::new().do_nothing().to_owned())
    .exec_without_returning(db)
    .await
    .expect("the key is stored");
    encryption_data_key_wraps::Entity::insert(encryption_data_key_wraps::ActiveModel {
        data_key_id: Set(id.to_string()),
        key_ref: Set(provider.key_ref().to_string()),
        wrapped_key: Set(wrapped.as_str().to_string()),
        created_at: Set(chrono::Utc::now()),
    })
    .exec_without_returning(db)
    .await
    .expect("the sealed key is stored");
}

#[tokio::test]
async fn the_first_start_keeps_the_derivation_key_and_later_starts_change_nothing() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = service(KEY);
    let before = encryption.derive_subkey(DOMAIN);
    let keys = DataKeys::new(db.clone(), encryption.clone());
    for _ in 0..2 {
        keys.ensure_derivation_key().await.expect("the key is kept");
        let opened = keys.open().await.expect("the keys open");
        assert_eq!(opened.opened, 1);
        assert!(opened.unopened.is_empty());
        assert_eq!(encryption.derive_subkey(DOMAIN), before);
    }
    assert_eq!(
        encryption_data_keys::Entity::find()
            .count(db.as_ref())
            .await
            .expect("the keys are counted"),
        1
    );
}

#[tokio::test]
async fn two_control_planes_starting_together_store_one_derivation_key() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let (one, two) = (
        DataKeys::new(db.clone(), service(KEY)),
        DataKeys::new(db.clone(), service(KEY)),
    );
    let (first, second) = tokio::join!(one.ensure_derivation_key(), two.ensure_derivation_key());
    first.expect("the first start succeeds");
    second.expect("the second start succeeds");
    for table in ["encryption_data_keys", "encryption_data_key_wraps"] {
        let rows = database
            .query_sql(&format!("SELECT count(*) AS total FROM {table}"))
            .await
            .expect("the rows are counted");
        assert_eq!(rows[0].try_get::<i64>("", "total").unwrap(), 1, "{table}");
    }
    assert_eq!(two.open().await.expect("the keys open").opened, 1);
}

#[tokio::test]
async fn a_replaced_installation_key_reads_old_values_and_derives_the_same() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let old = service(KEY);
    let old_keys = DataKeys::new(db.clone(), old.clone());
    old_keys
        .ensure_derivation_key()
        .await
        .expect("the key is kept");
    let data_key = DataKey::generate().expect("a random key");
    let certificates = KeyPurpose::Certificates;
    store(
        &db,
        &old.local_key_provider(),
        "c1",
        certificates,
        &data_key,
    )
    .await;
    old_keys.open().await.expect("the keys open");
    let sealed = old
        .encrypt_with_data_key(&KeyId::parse("c1").unwrap(), b"private key")
        .expect("the value is sealed");
    let derived = old.derive_subkey(DOMAIN);

    // What replacing the installation key does: seal the same keys again.
    let new = service(OTHER_KEY);
    let derivation = encryption_data_keys::Entity::find()
        .filter(encryption_data_keys::Column::Purpose.eq("derivation"))
        .one(db.as_ref())
        .await
        .expect("the keys are read")
        .expect("the derivation key is stored");
    for (id, purpose, key) in [
        ("c1", certificates, data_key),
        (
            derivation.id.as_str(),
            KeyPurpose::Derivation,
            old.original_derivation_key(),
        ),
    ] {
        let id = KeyId::parse(id).unwrap();
        let provider = new.local_key_provider();
        let wrapped = provider.wrap(&id, purpose, &key).await.unwrap();
        encryption_data_key_wraps::Entity::insert(encryption_data_key_wraps::ActiveModel {
            data_key_id: Set(id.to_string()),
            key_ref: Set(provider.key_ref().to_string()),
            wrapped_key: Set(wrapped.as_str().to_string()),
            created_at: Set(chrono::Utc::now()),
        })
        .exec_without_returning(db.as_ref())
        .await
        .expect("the key is sealed again");
    }

    let opened = DataKeys::new(db.clone(), new.clone())
        .open()
        .await
        .expect("the keys open");
    assert_eq!(opened.opened, 2);
    assert_eq!(new.decrypt(&sealed).unwrap(), b"private key");
    assert_eq!(new.derive_subkey(DOMAIN), derived);
    // The old key still opens them, until its seals are removed.
    assert_eq!(old_keys.open().await.unwrap().opened, 2);
}

#[tokio::test]
async fn a_foreign_installation_key_starts_and_names_the_keys_it_cannot_open() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let old = service(KEY);
    DataKeys::new(db.clone(), old.clone())
        .ensure_derivation_key()
        .await
        .expect("the key is kept");
    store(
        &db,
        &old.local_key_provider(),
        "p1",
        KeyPurpose::ProviderCredentials,
        &DataKey::generate().unwrap(),
    )
    .await;

    let foreign = service(OTHER_KEY);
    let own = foreign.derive_subkey(DOMAIN);
    let keys = DataKeys::new(db.clone(), foreign.clone());
    keys.ensure_derivation_key()
        .await
        .expect("a stored key is left alone");
    let opened = keys.open().await.expect("the process still starts");
    assert_eq!(opened.opened, 0);
    assert_eq!(opened.unopened.len(), 2);
    assert!(opened.unopened.contains(&"p1".to_string()));
    // Derived values are what this key gave before data keys existed.
    assert_eq!(foreign.derive_subkey(DOMAIN), own);
    assert_eq!(
        foreign
            .decrypt(&foreign.encrypt(b"own value").unwrap())
            .unwrap(),
        b"own value"
    );
}

#[tokio::test]
async fn a_database_without_the_tables_has_no_data_keys() {
    let Some(database) = migrated().await else {
        return;
    };
    database
        .execute_sql("DROP TABLE encryption_data_key_wraps, encryption_data_keys")
        .await
        .expect("the tables are dropped");
    let encryption = service(KEY);
    let before = encryption.derive_subkey(DOMAIN);
    let opened = DataKeys::new(database.connection_arc(), encryption.clone())
        .open()
        .await
        .expect("an older database is not an error");
    assert_eq!(opened, OpenedKeys::default());
    assert_eq!(encryption.derive_subkey(DOMAIN), before);
}

#[tokio::test]
async fn a_key_from_a_newer_release_is_skipped() {
    let Some(database) = migrated().await else {
        return;
    };
    database
        .execute_sql("INSERT INTO encryption_data_keys (id, purpose) VALUES ('n1', 'added_later')")
        .await
        .expect("the key is stored");
    let keys = DataKeys::new(database.connection_arc(), service(KEY));
    keys.ensure_derivation_key().await.expect("the key is kept");
    let opened = keys.open().await.expect("the other keys open");
    assert_eq!(opened.opened, 1);
    assert_eq!(opened.unopened, ["n1"]);
}
