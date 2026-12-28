// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use async_trait::async_trait;
use sea_orm::{sea_query::OnConflict, PaginatorTrait};
use temps_core::key_provider::LocalKeyProvider;
use temps_core::EncryptionError;
use temps_test_utils::TestDatabase;

const KEY: &str = "12345678901234567890123456789012";
const OTHER_KEY: &str = "abcdefghijklmnopqrstuvwxyz012345";
const DOMAIN: &str = "temps:test:v1";
/// How many data keys an installation has after its first start: one for each
/// purpose.
const KEYS: usize = KeyPurpose::ALL.len();

fn service(key: &str) -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(key).expect("a valid key"))
}

fn local_keys(db: Arc<DatabaseConnection>, encryption: Arc<EncryptionService>) -> DataKeys {
    let provider = Arc::new(encryption.local_key_provider());
    DataKeys::new(db, encryption, provider)
}

/// What [`Example`] does when it is called.
#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
enum Answer {
    Right,
    Unavailable,
    Refused,
    OtherKey,
    Never,
}

/// A provider from a program outside core: a key of its own, under a name of
/// its own.
struct Example {
    sealing: LocalKeyProvider,
    key_ref: KeyRef,
    answer: AtomicU8,
    unwraps: AtomicUsize,
}

impl Example {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sealing: service(OTHER_KEY).local_key_provider(),
            key_ref: KeyRef::new("example", "one"),
            answer: AtomicU8::new(Answer::Right as u8),
            unwraps: AtomicUsize::new(0),
        })
    }

    fn answers(&self, answer: Answer) {
        self.answer.store(answer as u8, Ordering::SeqCst);
    }

    fn unwraps(&self) -> usize {
        self.unwraps.load(Ordering::SeqCst)
    }

    async fn gate(&self) -> Result<(), KeyProviderError> {
        let provider = "example".to_string();
        let reason = "as the test asked".to_string();
        match self.answer.load(Ordering::SeqCst) {
            answer if answer == Answer::Unavailable as u8 => {
                Err(KeyProviderError::Unavailable { provider, reason })
            }
            answer if answer == Answer::Refused as u8 => {
                Err(KeyProviderError::Refused { provider, reason })
            }
            answer if answer == Answer::Never as u8 => std::future::pending().await,
            _ => Ok(()),
        }
    }
}

#[async_trait]
impl KeyProvider for Example {
    fn key_ref(&self) -> &KeyRef {
        &self.key_ref
    }

    async fn wrap(
        &self,
        key: &DataKey,
        binding: &KeyBinding,
    ) -> Result<WrappedKey, KeyProviderError> {
        self.gate().await?;
        self.sealing.wrap(key, binding).await
    }

    async fn unwrap(
        &self,
        wrapped: &WrappedKey,
        binding: &KeyBinding,
    ) -> Result<DataKey, KeyProviderError> {
        self.unwraps.fetch_add(1, Ordering::SeqCst);
        self.gate().await?;
        if self.answer.load(Ordering::SeqCst) == Answer::OtherKey as u8 {
            return Ok(DataKey::from_bytes([9; 32]));
        }
        self.sealing.unwrap(wrapped, binding).await
    }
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
    let installation = installation_id(db).await.expect("an installation id");
    let wrapped = provider
        .wrap(key, &KeyBinding::new(installation, key_id.clone(), purpose))
        .await
        .expect("the key is sealed");
    encryption_data_keys::Entity::insert(encryption_data_keys::ActiveModel {
        id: Set(id.to_string()),
        purpose: Set(purpose.as_str().to_string()),
        check_value: Set(key.check_value(&key_id)),
        active_from: Set(None),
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
    let keys = local_keys(db.clone(), encryption.clone());
    for _ in 0..2 {
        keys.ensure_derivation_key().await.expect("the key is kept");
        let opened = keys.open(Unopened::Refuse).await.expect("the keys open");
        assert_eq!(opened.opened, KEYS);
        assert!(opened.unopened.is_empty());
        assert_eq!(encryption.derive_subkey(DOMAIN), before);
    }
    assert_eq!(
        encryption_data_keys::Entity::find()
            .count(db.as_ref())
            .await
            .expect("the keys are counted"),
        KEYS as u64
    );
}

#[tokio::test]
async fn two_control_planes_starting_together_store_one_derivation_key() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let (one, two) = (
        local_keys(db.clone(), service(KEY)),
        local_keys(db.clone(), service(KEY)),
    );
    let (first, second) = tokio::join!(one.ensure_derivation_key(), two.ensure_derivation_key());
    first.expect("the first start succeeds");
    second.expect("the second start succeeds");
    for table in ["encryption_data_keys", "encryption_data_key_wraps"] {
        let rows = database
            .query_sql(&format!("SELECT count(*) AS total FROM {table}"))
            .await
            .expect("the rows are counted");
        assert_eq!(
            rows[0].try_get::<i64>("", "total").unwrap(),
            KEYS as i64,
            "{table}"
        );
    }
    assert_eq!(
        two.open(Unopened::Refuse)
            .await
            .expect("the keys open")
            .opened,
        KEYS
    );
}

/// The first start with this release, with the wrong key file in place and then
/// with the right one again.
#[tokio::test]
async fn a_key_that_opens_no_stored_secret_is_not_recorded_until_the_right_one_is_back() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let recorded = || async {
        encryption_data_keys::Entity::find()
            .count(db.as_ref())
            .await
            .expect("the keys are counted")
    };
    let secret = service(KEY).encrypt_string("api key").unwrap();
    database
        .execute_sql(&format!(
            "INSERT INTO ai_provider_keys (provider, display_name, api_key_encrypted) \
             VALUES ('p', 'p', '{secret}')"
        ))
        .await
        .expect("the secret is stored");

    // As often as it starts, the wrong key changes nothing.
    let wrong = service(OTHER_KEY);
    let derived = wrong.derive_subkey(DOMAIN);
    for _ in 0..2 {
        let keys = local_keys(db.clone(), wrong.clone());
        assert_eq!(keys.open(Unopened::Refuse).await.unwrap().opened, 0);
        keys.ensure_derivation_key().await.expect("it starts");
        assert_eq!(recorded().await, 0);
        assert_eq!(wrong.derive_subkey(DOMAIN), derived);
        // An administrator cannot wrap new data keys with it either.
        assert!(matches!(
            keys.start_sealing(Duration::ZERO).await,
            Err(DataKeyError::InstallationKeyNotRecorded { .. })
        ));
        assert_eq!(recorded().await, 0);
    }

    let right = service(KEY);
    let keys = local_keys(db.clone(), right.clone());
    assert_eq!(keys.open(Unopened::Refuse).await.unwrap().opened, 0);
    keys.ensure_derivation_key().await.expect("it starts");
    assert_eq!(recorded().await, 1);
    assert_eq!(keys.open(Unopened::Refuse).await.unwrap().opened, 1);
    assert_eq!(right.decrypt_string(&secret).unwrap(), "api key");
    assert!(keys.start_sealing(Duration::ZERO).await.unwrap());

    // From here on the wrong one is refused.
    assert!(local_keys(db.clone(), service(OTHER_KEY))
        .open(Unopened::Refuse)
        .await
        .is_err());
}

#[tokio::test]
async fn a_replaced_installation_key_reads_old_values_and_derives_the_same() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let old = service(KEY);
    let old_keys = local_keys(db.clone(), old.clone());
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
    old_keys
        .open(Unopened::Refuse)
        .await
        .expect("the keys open");
    let sealed = old
        .encrypt_with_data_key(&KeyId::parse("c1").unwrap(), b"private key")
        .expect("the value is sealed");
    let derived = old.derive_subkey(DOMAIN);

    // What replacing the installation key does: seal the same keys again.
    let new = service(OTHER_KEY);
    let provider = new.local_key_provider();
    let old_provider = old.local_key_provider();
    let all = stored(&db, old_provider.key_ref())
        .await
        .expect("the keys are read")
        .expect("there are keys");
    for key in &all.keys {
        let purpose = KeyPurpose::parse(&key.purpose).expect("a known purpose");
        let binding = KeyBinding::new(
            all.installation.clone(),
            KeyId::parse(&key.id).expect("a valid id"),
            purpose,
        );
        let wrapped = key.wrapped.as_ref().expect("the old key wrapped it");
        let opened = unwrap(&old_provider, wrapped, &key.check_value, &binding)
            .await
            .expect("the old key opens it");
        store(&db, &provider, &key.id, purpose, &opened).await;
    }

    let opened = local_keys(db.clone(), new.clone())
        .open(Unopened::Refuse)
        .await
        .expect("the keys open");
    assert_eq!(opened.opened, KEYS + 1);
    assert_eq!(new.decrypt(&sealed).unwrap(), b"private key");
    assert_eq!(new.derive_subkey(DOMAIN), derived);
    // The old key still opens them, until its seals are removed.
    assert_eq!(
        old_keys.open(Unopened::Refuse).await.unwrap().opened,
        KEYS + 1
    );
}

#[tokio::test]
async fn a_foreign_installation_key_is_refused_unless_an_administrator_says_otherwise() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let old = service(KEY);
    local_keys(db.clone(), old.clone())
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
    let keys = local_keys(db.clone(), foreign.clone());
    keys.ensure_derivation_key()
        .await
        .expect("a stored key is left alone");
    let error = keys.open(Unopened::Refuse).await.unwrap_err();
    assert!(
        matches!(&error, DataKeyError::NotProtected { key_ref, .. } if key_ref.is_local()),
        "{error}"
    );
    assert!(error.is_unopened_key());

    // An administrator can start it anyway, and is told what is missing.
    let opened = keys
        .open(Unopened::Report)
        .await
        .expect("the process starts");
    assert_eq!(opened.opened, 0);
    assert_eq!(opened.unopened.len(), KEYS + 1);
    assert!(opened.unopened.contains(&"p1".to_string()));
    // Derived values are what this key gave before data keys existed.
    assert_eq!(foreign.derive_subkey(DOMAIN), own);
    // Nothing is sealed with the foreign key in place of the data keys.
    assert!(matches!(
        foreign.encrypt(b"new value"),
        Err(EncryptionError::UnknownDataKey { .. })
    ));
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
    let opened = local_keys(database.connection_arc(), encryption.clone())
        .open(Unopened::Refuse)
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
        .execute_sql(
            "INSERT INTO encryption_data_keys (id, purpose, check_value) \
             VALUES ('n1', 'added_later', '00')",
        )
        .await
        .expect("the key is stored");
    let keys = local_keys(database.connection_arc(), service(KEY));
    keys.ensure_derivation_key().await.expect("the key is kept");
    let opened = keys
        .open(Unopened::Refuse)
        .await
        .expect("the other keys open");
    assert_eq!(opened.opened, KEYS);
    assert_eq!(opened.unopened, ["n1"]);
}

/// An installation whose data keys the example provider protects.
async fn with_example(
    db: &Arc<DatabaseConnection>,
) -> (Arc<EncryptionService>, Arc<Example>, DataKeys) {
    let encryption = service(KEY);
    let provider = Example::new();
    let keys = DataKeys::new(db.clone(), encryption.clone(), provider.clone());
    keys.ensure_derivation_key()
        .await
        .expect("the key is wrapped");
    (encryption, provider, keys)
}

#[tokio::test]
async fn a_named_provider_protects_the_first_key_and_the_installation_key_still_opens_it() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let (encryption, provider, keys) = with_example(&db).await;
    let before = encryption.derive_subkey(DOMAIN);
    assert_eq!(
        keys.open(Unopened::Refuse)
            .await
            .expect("the key opens")
            .opened,
        KEYS
    );
    assert_eq!(encryption.derive_subkey(DOMAIN), before);

    let mut refs: Vec<String> = encryption_data_key_wraps::Entity::find()
        .all(db.as_ref())
        .await
        .expect("the wraps are read")
        .into_iter()
        .map(|wrap| wrap.key_ref)
        .collect();
    refs.sort();
    refs.dedup();
    assert_eq!(
        refs,
        [
            provider.key_ref().to_string(),
            encryption.local_key_provider().key_ref().to_string()
        ]
    );
    // Without the key provider file, the installation starts as before.
    let opened = local_keys(db.clone(), service(KEY))
        .open(Unopened::Refuse)
        .await
        .unwrap();
    assert_eq!(opened.opened, KEYS);
}

#[tokio::test]
async fn an_installation_in_use_is_not_moved_by_naming_a_provider() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    database
        .execute_sql("INSERT INTO users (name, email) VALUES ('Example', 'user@example.com')")
        .await
        .expect("a user is stored");
    let provider = Example::new();
    let keys = DataKeys::new(db.clone(), service(KEY), provider.clone());
    for refused in [
        keys.open(Unopened::Refuse).await.map(|_| ()),
        keys.ensure_derivation_key().await,
    ] {
        let error = refused.unwrap_err();
        assert!(matches!(error, DataKeyError::NotMoved { .. }), "{error}");
        assert!(error.to_string().contains("example:one"), "{error}");
    }
    assert_eq!(provider.unwraps(), 0);
    let stored = encryption_data_keys::Entity::find()
        .count(db.as_ref())
        .await
        .expect("the keys are counted");
    assert_eq!(stored, 0);

    // Without the file it upgrades as before.
    let local = local_keys(db.clone(), service(KEY));
    local
        .open(Unopened::Refuse)
        .await
        .expect("the installation key opens");
    local
        .ensure_derivation_key()
        .await
        .expect("the key is kept");
    assert_eq!(
        local
            .open(Unopened::Refuse)
            .await
            .expect("the key opens")
            .opened,
        KEYS
    );

    // The same before the migrations that add the tables.
    database
        .execute_sql("DROP TABLE encryption_data_key_wraps, encryption_data_keys")
        .await
        .expect("the tables are dropped");
    let error = keys.open(Unopened::Refuse).await.unwrap_err();
    assert!(matches!(error, DataKeyError::NotMoved { .. }), "{error}");
    // A restore of such a backup goes on, and says it.
    let restored = keys.open(Unopened::Report).await.expect("it goes on");
    assert_eq!(restored, OpenedKeys::default());
}

#[tokio::test]
async fn nothing_is_stored_when_the_provider_fails_or_gives_back_another_key() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let provider = Example::new();
    let keys = DataKeys::new(db.clone(), service(KEY), provider.clone());
    for (answer, expected) in [
        (Answer::Unavailable, "is not available"),
        (Answer::Refused, "refused"),
        (Answer::OtherKey, "a different key"),
    ] {
        provider.answers(answer);
        let error = keys.ensure_derivation_key().await.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
        assert!(error.contains("example:one"), "{error}");
        let stored = encryption_data_keys::Entity::find()
            .count(db.as_ref())
            .await
            .expect("the keys are counted");
        assert_eq!(stored, 0);
    }
}

#[tokio::test]
async fn a_named_provider_that_opens_no_key_is_an_error_and_not_the_installation_key() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let (_, provider, _) = with_example(&db).await;
    for (answer, temporary) in [(Answer::Unavailable, true), (Answer::Refused, false)] {
        provider.answers(answer);
        let restarted = service(KEY);
        let error = DataKeys::new(db.clone(), restarted.clone(), provider.clone())
            .open(Unopened::Refuse)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, DataKeyError::Unwrap { source, .. } if source.is_temporary() == temporary),
            "{error}"
        );
        assert_eq!(restarted.data_keys().sealing_ids().count(), 0);
    }
    provider.answers(Answer::OtherKey);
    let error = DataKeys::new(db.clone(), service(KEY), provider.clone())
        .open(Unopened::Refuse)
        .await
        .unwrap_err();
    assert!(
        matches!(error, DataKeyError::DifferentKey { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn naming_a_provider_does_not_move_an_installation_to_it() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    local_keys(db.clone(), service(KEY))
        .ensure_derivation_key()
        .await
        .expect("the key is kept");
    let provider = Example::new();
    let keys = DataKeys::new(db.clone(), service(KEY), provider.clone());
    let error = keys.open(Unopened::Refuse).await.unwrap_err();
    assert!(
        matches!(&error, DataKeyError::NotProtected { key_ref, .. } if key_ref == provider.key_ref()),
        "{error}"
    );
    assert_eq!(provider.unwraps(), 0);
}

#[tokio::test]
async fn an_open_key_stays_open_when_the_provider_stops_answering() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let (encryption, provider, keys) = with_example(&db).await;
    let certificates = KeyPurpose::Certificates;
    let key = DataKey::generate().unwrap();
    store(&db, provider.as_ref(), "c1", certificates, &key).await;
    keys.open(Unopened::Refuse).await.expect("the keys open");
    let sealed = encryption
        .encrypt_with_data_key(&KeyId::parse("c1").unwrap(), b"private key")
        .expect("the value is sealed");
    let asked = provider.unwraps();

    let added = DataKey::generate().unwrap();
    store(&db, provider.as_ref(), "c2", certificates, &added).await;
    provider.answers(Answer::Unavailable);
    let error = keys.open(Unopened::Refuse).await.unwrap_err();
    assert!(error.to_string().contains("c2"), "{error}");
    // Only the new key was asked for, and the old one still works.
    assert_eq!(provider.unwraps(), asked + 1);
    assert_eq!(encryption.decrypt(&sealed).unwrap(), b"private key");

    provider.answers(Answer::Right);
    assert_eq!(
        keys.open(Unopened::Refuse)
            .await
            .expect("it opens later")
            .opened,
        KEYS + 2
    );
    assert_eq!(encryption.decrypt(&sealed).unwrap(), b"private key");
}

/// A process that was already running learns of a key when a value names it, and
/// does not wait for the next minute.
#[tokio::test]
async fn a_value_with_a_key_not_opened_yet_opens_soon() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let writer = service(KEY);
    let writing = local_keys(db.clone(), writer.clone());
    writing.ensure_derivation_key().await.unwrap();
    let reader = service(KEY);
    let running = tokio::spawn(Arc::new(local_keys(db.clone(), reader.clone())).keep_open());
    let known = writer.encrypt_string("before").unwrap();
    let opens = |value: String, limit: Duration| {
        let reader = reader.clone();
        async move {
            let opened = async {
                while reader.decrypt(&value).is_err() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            tokio::time::timeout(limit, opened).await.is_ok()
        }
    };
    assert!(opens(known, Duration::from_secs(20)).await, "at its start");

    let key = DataKey::generate().unwrap();
    let provider = writer.local_key_provider();
    store(&db, &provider, "later", KeyPurpose::Certificates, &key).await;
    writing.open(Unopened::Refuse).await.unwrap();
    let id = KeyId::parse("later").unwrap();
    let sealed = writer.encrypt_with_data_key(&id, b"new").unwrap();
    assert!(reader.decrypt(&sealed).is_err());
    assert!(
        opens(sealed, REFRESH_WHEN_MISSING + Duration::from_secs(20)).await,
        "long before the next regular look"
    );
    running.abort();
}

#[tokio::test]
async fn a_key_wrapped_for_another_installation_does_not_open() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let (_, provider, _) = with_example(&db).await;
    database
        .execute_sql("UPDATE encryption_installation SET installation_id = 'another-one'")
        .await
        .expect("the id is changed");
    let error = DataKeys::new(db.clone(), service(KEY), provider)
        .open(Unopened::Refuse)
        .await
        .unwrap_err();
    assert!(matches!(error, DataKeyError::Unwrap { .. }), "{error}");

    database
        .execute_sql("DELETE FROM encryption_installation")
        .await
        .expect("the id is removed");
    let error = local_keys(db.clone(), service(KEY))
        .open(Unopened::Refuse)
        .await
        .unwrap_err();
    assert!(matches!(error, DataKeyError::NoInstallationId), "{error}");
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_never_answers_is_unavailable() {
    let provider = Example::new();
    provider.answers(Answer::Never);
    let id = KeyId::parse("k1").unwrap();
    let binding = KeyBinding::new(
        InstallationId::parse("inst-1").unwrap(),
        id.clone(),
        KeyPurpose::Certificates,
    );
    let error = unwrap(
        provider.as_ref(),
        &WrappedKey::new("wrapped"),
        "00",
        &binding,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, DataKeyError::Unwrap { source, .. } if source.is_temporary()),
        "{error}"
    );
    assert!(error.to_string().contains("no answer within 30 seconds"));
}

#[tokio::test]
async fn an_unavailable_provider_is_asked_once_and_a_refusal_is_what_gets_reported() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let (_, provider, _) = with_example(&db).await;
    let certificates = KeyPurpose::Certificates;
    for id in ["c1", "c2"] {
        let key = DataKey::generate().unwrap();
        store(&db, provider.as_ref(), id, certificates, &key).await;
    }
    provider.answers(Answer::Unavailable);
    let before = provider.unwraps();
    let keys = DataKeys::new(db.clone(), service(KEY), provider.clone());
    let opened = keys.open(Unopened::Report).await.expect("it goes on");
    assert_eq!((opened.opened, opened.unopened.len()), (0, KEYS + 2));
    assert_eq!(provider.unwraps(), before + 1);

    // A key nobody wrapped for this provider is not solved by waiting.
    let local = service(KEY).local_key_provider();
    let key = DataKey::generate().unwrap();
    store(&db, &local, "zz", certificates, &key).await;
    let error = keys.open(Unopened::Refuse).await.unwrap_err();
    assert!(
        matches!(error, DataKeyError::NotProtected { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_probe_needs_both_directions_and_stores_nothing() {
    let provider = Example::new();
    probe(provider.as_ref()).await.expect("it works");
    provider.answers(Answer::Refused);
    let error = probe(provider.as_ref()).await.unwrap_err();
    assert!(matches!(error, DataKeyError::Wrap { .. }), "{error}");
    provider.answers(Answer::OtherKey);
    let error = probe(provider.as_ref()).await.unwrap_err();
    assert!(
        matches!(error, DataKeyError::DifferentKey { .. }),
        "{error}"
    );
}

/// A provider outside core opens the data keys whatever key file the server has.
/// One with another file, started all the same, neither works on the values the
/// installation's key sealed nor seals one with its own.
#[tokio::test]
async fn nothing_is_sealed_again_with_the_key_file_of_another_installation() {
    use crate::reencryption::{step, Step};
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let run = |sql: String| {
        let db = db.clone();
        async move {
            db.execute_unprepared(&sql)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
    };
    let value = |day: &'static str| {
        let db = db.clone();
        async move {
            db.query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!("SELECT salt FROM analytics_identity_salts WHERE day = '{day}'"),
            ))
            .await
            .expect("it is read")
            .expect("a row")
            .try_get::<String>("", "salt")
            .expect("a text")
        }
    };
    let store = |day: &str, sealed: &str| {
        run(format!(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('{day}', '{sealed}')"
        ))
    };
    let own = service(KEY);
    let old = own.encrypt_string("from before").unwrap();
    store("2026-01-01", &old).await;
    let provider = Example::new();
    let right = DataKeys::new(db.clone(), own.clone(), provider.clone());
    right.ensure_derivation_key().await.expect("it is recorded");
    right.open(Unopened::Refuse).await.expect("the keys open");
    right
        .start_sealing(Duration::ZERO)
        .await
        .expect("it starts");
    right.open(Unopened::Refuse).await.expect("the keys open");

    let foreign = service(OTHER_KEY);
    let wrong = DataKeys::new(db.clone(), foreign.clone(), provider);
    let refused = wrong.open(Unopened::Refuse).await.unwrap_err();
    assert!(
        matches!(refused, DataKeyError::OtherInstallationKey { .. }),
        "{refused}"
    );
    wrong.open(Unopened::Report).await.expect("it starts");
    assert!(foreign.data_keys().seals_every_purpose());
    for _ in 0..3 {
        assert_eq!(step(&db, &foreign, 0).await.unwrap(), Step::NotStarted);
    }
    assert!(crate::reencryption::progress(db.as_ref())
        .await
        .unwrap()
        .is_none());

    // The right server begins. The other one leaves its work alone too.
    assert_eq!(step(&db, &own, 0).await.unwrap(), Step::Worked);
    assert_eq!(step(&db, &foreign, 0).await.unwrap(), Step::NotStarted);
    for _ in 0..500 {
        if step(&db, &own, 0).await.unwrap() == Step::Finished {
            break;
        }
        run("UPDATE encryption_progress SET finished_at = finished_at - interval '1 hour'".into())
            .await;
    }
    let sealed = value("2026-01-01").await;
    assert!(sealed.starts_with("tk1:"), "{sealed}");
    let progress = crate::reencryption::progress(db.as_ref())
        .await
        .unwrap()
        .expect("it has begun");
    assert!(progress.finished_at.is_some());
    assert!(progress.unreadable.is_empty(), "{progress:?}");
    // Nor does it look over the finished work.
    run("UPDATE encryption_installation SET checked_at = NULL".into()).await;
    assert_eq!(step(&db, &foreign, 0).await.unwrap(), Step::NotStarted);

    // The database from before data keys is put back while both run, and each
    // had saved a secret.
    assert!(right.look_for_keys().await.unwrap());
    assert!(wrong.look_for_keys().await.unwrap());
    let of_wrong = foreign
        .encrypt_string_in("analytics_identity_salts.salt", "saved")
        .unwrap();
    run(
        "DELETE FROM encryption_data_keys WHERE purpose <> 'derivation';
         UPDATE encryption_installation SET sealing_from = NULL, sealing_began_at = NULL,
                reencryption_pass = 0, reencrypted_at = NULL;
         DELETE FROM encryption_progress; DELETE FROM analytics_identity_salts;
         ALTER TABLE analytics_identity_salts DISABLE TRIGGER USER"
            .into(),
    )
    .await;
    store("2026-01-01", &old).await;
    store("2026-01-02", &of_wrong).await;
    assert!(!wrong.look_for_keys().await.unwrap());
    wrong.put_back_and_say().await;
    assert_eq!(value("2026-01-02").await, of_wrong);
    assert!(!right.look_for_keys().await.unwrap());
    right.put_back_and_say().await;
    let saved = value("2026-01-02").await;
    let after_a_restart = service(KEY);
    assert_eq!(after_a_restart.decrypt_string(&saved).unwrap(), "saved");
    assert_eq!(value("2026-01-01").await, old);
}

/// The provider opens the data keys, whichever key file is there. The values it
/// does not protect yet would be unreadable.
#[tokio::test]
async fn the_key_file_of_another_installation_is_noticed_behind_a_provider() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let (_, provider, _) = with_example(&db).await;
    let foreign = DataKeys::new(db.clone(), service(OTHER_KEY), provider.clone());
    let error = foreign.open(Unopened::Refuse).await.unwrap_err();
    assert!(
        matches!(&error, DataKeyError::OtherInstallationKey { key_ref } if key_ref.is_local()),
        "{error}"
    );
    assert!(error.is_unopened_key());
    foreign
        .open(Unopened::Report)
        .await
        .expect("an administrator can start it anyway");

    // Not when the keys were wrapped again with that file's key, and not when
    // no key file opens them any more.
    let resealed = service(OTHER_KEY).local_key_provider();
    let derivation = encryption_data_keys::Entity::find()
        .one(db.as_ref())
        .await
        .expect("the keys are read")
        .expect("the derivation key is stored");
    encryption_data_key_wraps::Entity::insert(encryption_data_key_wraps::ActiveModel {
        data_key_id: Set(derivation.id),
        key_ref: Set(resealed.key_ref().to_string()),
        wrapped_key: Set("AAAA".to_string()),
        created_at: Set(chrono::Utc::now()),
    })
    .exec_without_returning(db.as_ref())
    .await
    .expect("the wrap is stored");
    foreign.open(Unopened::Refuse).await.expect("it is known");
    database
        .execute_sql("DELETE FROM encryption_data_key_wraps WHERE key_ref LIKE 'local:%'")
        .await
        .expect("the wraps are removed");
    DataKeys::new(db.clone(), service(KEY), provider)
        .open(Unopened::Refuse)
        .await
        .expect("no key file is needed");
}

/// The keys open before the migrations run, on what the release before left.
#[tokio::test]
async fn the_keys_of_the_release_before_open_before_its_database_is_migrated() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = service(KEY);
    let derived = encryption.derive_subkey(DOMAIN);
    local_keys(db.clone(), encryption)
        .ensure_derivation_key()
        .await
        .expect("the keys are stored");
    for statement in [
        // That release had no other keys.
        "DELETE FROM encryption_data_keys WHERE purpose <> 'derivation'",
        "DROP TABLE encryption_progress",
        "ALTER TABLE encryption_installation DROP COLUMN sealing_from, \
         DROP COLUMN sealing_began_at, DROP COLUMN reencryption_pass, DROP COLUMN reencryption_checked_pass, \
         DROP COLUMN reencrypted_at, DROP COLUMN checked_at, \
         DROP COLUMN old_format_found, DROP COLUMN old_format_found_at",
        "ALTER TABLE encryption_data_keys DROP COLUMN active_from",
    ] {
        database
            .execute_sql(statement)
            .await
            .expect("the change is undone");
    }
    let encryption = service(KEY);
    let opened = local_keys(db, encryption.clone())
        .open(Unopened::Refuse)
        .await
        .expect("the keys open");
    assert_eq!(opened.opened, 1);
    assert_eq!(encryption.derive_subkey(DOMAIN), derived);
}

/// Somebody starts the server with the wrong key file because its keys do not
/// open, and then starts data keys. They would be wrapped with the wrong key, and
/// the right one would not open them.
#[tokio::test]
async fn data_keys_are_not_started_with_the_wrong_key_file() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let right = service(KEY);
    // An installation in use, whose key is recorded.
    encryption_data_keys::Entity::delete_many()
        .exec(db.as_ref())
        .await
        .unwrap();
    store(
        db.as_ref(),
        &right.local_key_provider(),
        "d1",
        KeyPurpose::Derivation,
        &right.original_derivation_key(),
    )
    .await;
    let count = || async {
        encryption_data_keys::Entity::find()
            .count(db.as_ref())
            .await
            .unwrap()
    };
    let wrong = local_keys(db.clone(), service(OTHER_KEY));
    wrong
        .open(Unopened::Report)
        .await
        .expect("an administrator can start it anyway");
    assert!(matches!(
        wrong.start_sealing(Duration::ZERO).await,
        Err(DataKeyError::OtherInstallationKey { .. })
    ));
    // Behind a provider that opens the derivation key it is refused as well.
    let provider = Example::new();
    let binding = KeyBinding::new(
        installation_id(db.as_ref()).await.unwrap(),
        KeyId::parse("d1").unwrap(),
        KeyPurpose::Derivation,
    );
    let wrapped = provider
        .wrap(&right.original_derivation_key(), &binding)
        .await
        .unwrap();
    encryption_data_key_wraps::Entity::insert(encryption_data_key_wraps::ActiveModel {
        data_key_id: Set("d1".to_string()),
        key_ref: Set(provider.key_ref().to_string()),
        wrapped_key: Set(wrapped.as_str().to_string()),
        created_at: Set(chrono::Utc::now()),
    })
    .exec_without_returning(db.as_ref())
    .await
    .unwrap();
    let behind = DataKeys::new(db.clone(), service(OTHER_KEY), provider.clone());
    assert!(matches!(
        behind.start_sealing(Duration::ZERO).await,
        Err(DataKeyError::OtherInstallationKey { .. })
    ));
    // And so is a provider that does not open it, with the right key file.
    provider.answers(Answer::OtherKey);
    let other = DataKeys::new(db.clone(), right.clone(), provider);
    assert!(matches!(
        other.start_sealing(Duration::ZERO).await,
        Err(DataKeyError::DifferentKey { .. })
    ));
    assert_eq!(count().await, 1);
    assert_eq!(other.sealing_from().await.unwrap(), None);

    assert!(local_keys(db.clone(), right)
        .start_sealing(Duration::ZERO)
        .await
        .unwrap());
    assert_eq!(count().await, KEYS as u64);
}

/// Once an installation seals with data keys, one that is gone or not active any
/// more is an error: going back to the installation key would undo the protection
/// without a word.
#[tokio::test]
async fn a_missing_active_key_stops_the_start_and_seals_nothing() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    local_keys(db.clone(), service(KEY))
        .ensure_derivation_key()
        .await
        .expect("a new installation seals with data keys");
    let run = |statement: &'static str| {
        let db = db.clone();
        async move { db.execute_unprepared(statement).await.unwrap() }
    };
    run("CREATE TABLE kept AS SELECT * FROM encryption_data_keys").await;
    for change in [
        "UPDATE encryption_data_keys SET active_from = NULL WHERE purpose = 'certificates'",
        "DELETE FROM encryption_data_keys WHERE purpose = 'certificates'",
        "DELETE FROM encryption_data_keys",
    ] {
        run(change).await;
        let encryption = service(KEY);
        let keys = local_keys(db.clone(), encryption.clone());
        let error = keys.open(Unopened::Refuse).await.expect_err(change);
        assert!(
            matches!(
                error,
                DataKeyError::NoActiveKey {
                    purpose: "certificates"
                }
            ),
            "{change}: {error}"
        );
        assert!(error.is_unopened_key());
        // An administrator can start it anyway, and then nothing is sealed with
        // the installation key.
        let opened = keys.open(Unopened::Report).await.expect("it goes on");
        assert!(!opened.unopened.is_empty());
        assert!(matches!(
            encryption.encrypt_string_in("domains.private_key", "x"),
            Err(EncryptionError::NoActiveDataKey { .. })
        ));
        // Nor can it be started a second time.
        assert!(!keys.start_sealing(Duration::ZERO).await.unwrap());
    }
}

/// Somebody who can write to the database clears what says that data keys seal, so
/// that the next start would seal with the installation key again. A stored key
/// that seals says that it has started.
#[tokio::test]
async fn clearing_the_times_does_not_bring_the_installation_key_back() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    local_keys(db.clone(), service(KEY))
        .ensure_derivation_key()
        .await
        .expect("a new installation seals with data keys");
    database
        .execute_sql(
            "UPDATE encryption_installation SET sealing_from = NULL, sealing_began_at = NULL",
        )
        .await
        .unwrap();
    let encryption = service(KEY);
    let keys = local_keys(db.clone(), encryption.clone());
    assert!(keys.sealing_from().await.unwrap().is_some());
    assert!(keys.is_sealing().await.unwrap());
    // The keys still say from when on they are used.
    keys.open(Unopened::Refuse).await.unwrap();
    assert!(encryption.encrypt_string("x").unwrap().starts_with("tk1:"));

    database
        .execute_sql("UPDATE encryption_data_keys SET active_from = NULL")
        .await
        .unwrap();
    let encryption = service(KEY);
    let keys = local_keys(db.clone(), encryption.clone());
    assert!(keys.sealing_from().await.unwrap().is_some());
    assert!(keys.is_sealing().await.unwrap());
    assert!(!keys.start_sealing(Duration::ZERO).await.unwrap());
    let error = keys.open(Unopened::Refuse).await.unwrap_err();
    assert!(matches!(error, DataKeyError::NoActiveKey { .. }), "{error}");
    keys.open(Unopened::Report).await.unwrap();
    assert!(matches!(
        encryption.encrypt_string("x"),
        Err(EncryptionError::NoActiveDataKey { .. })
    ));
}

/// Sealing begins once. A database clock that is set back after that does not
/// bring the installation key back.
#[tokio::test]
async fn new_values_stay_with_the_data_keys_when_the_clock_is_set_back() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = service(&"a".repeat(64));
    let keys = local_keys(db.clone(), encryption.clone());
    keys.ensure_derivation_key().await.unwrap();
    keys.start_sealing(Duration::ZERO).await.unwrap();
    keys.open(Unopened::Refuse).await.unwrap();
    let is_sealed = |value: String| value.starts_with(temps_core::data_keys::DATA_KEY_PREFIX);
    assert!(is_sealed(encryption.encrypt_string("before").unwrap()));

    // The same as a clock set back by two days, for everything stored.
    for statement in [
        "UPDATE encryption_installation SET sealing_from = sealing_from + interval '2 days'",
        "UPDATE encryption_data_keys SET active_from = active_from + interval '2 days'",
    ] {
        database.execute_sql(statement).await.unwrap();
    }
    assert!(keys.is_sealing().await.unwrap());
    let restarted = service(&"a".repeat(64));
    let keys = local_keys(db.clone(), restarted.clone());
    keys.open(Unopened::Refuse).await.unwrap();
    assert!(is_sealed(restarted.encrypt_string("after").unwrap()));
}

/// The clock ran ahead when data keys were started, and is right again: they start
/// ten minutes from now, not in two days.
#[tokio::test]
async fn a_start_far_ahead_is_moved_to_the_usual_time() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = service(&"a".repeat(64));
    // From before data keys: a new installation seals with them at once.
    let salt = encryption.encrypt_string("salt").unwrap();
    database
        .execute_sql(&format!(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{salt}')"
        ))
        .await
        .unwrap();
    let keys = local_keys(db.clone(), encryption.clone());
    keys.ensure_derivation_key().await.unwrap();
    keys.start_sealing(SEALING_DELAY).await.unwrap();
    for statement in [
        "UPDATE encryption_installation SET sealing_from = sealing_from + interval '2 days'",
        "UPDATE encryption_data_keys SET active_from = active_from + interval '2 days' \
         WHERE active_from IS NOT NULL AND purpose <> 'derivation'",
    ] {
        database.execute_sql(statement).await.unwrap();
    }
    keys.open(Unopened::Refuse).await.unwrap();
    assert!(!keys.is_sealing().await.unwrap());
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT i.sealing_from BETWEEN now() + interval '9 minutes' \
                    AND now() + interval '10 minutes' AS moved, \
                    (SELECT count(*) FROM encryption_data_keys k \
                     WHERE k.active_from = i.sealing_from) AS keys \
             FROM encryption_installation i",
        ))
        .await
        .unwrap()
        .unwrap();
    assert!(row.try_get::<bool>("", "moved").unwrap());
    assert!(row.try_get::<i64>("", "keys").unwrap() > 0);
}

/// A server looks at the stored keys every few seconds. It asks the provider only
/// about one that changed, and one that would not open at the next start counts as
/// gone.
#[tokio::test]
async fn a_wrapped_key_that_changed_is_opened_again_before_it_counts() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let provider = Example::new();
    let keys = DataKeys::new(db.clone(), service(KEY), provider.clone());
    keys.ensure_derivation_key().await.expect("they are stored");
    keys.open(Unopened::Refuse).await.expect("they open");
    let asked = provider.unwraps();
    for _ in 0..3 {
        assert!(keys.look_for_keys().await.expect("it looks"));
    }
    assert_eq!(provider.unwraps(), asked, "nothing changed");

    let change = |statement: &'static str| {
        let database = &database;
        async move { database.execute_sql(statement).await.expect("changed") }
    };
    change("CREATE TABLE wraps AS SELECT * FROM encryption_data_key_wraps").await;
    change("CREATE TABLE stored AS SELECT * FROM encryption_data_keys").await;
    change("CREATE TABLE installation AS SELECT * FROM encryption_installation").await;
    let back = "INSERT INTO encryption_data_key_wraps SELECT * FROM wraps \
                ON CONFLICT (data_key_id, key_ref) DO UPDATE SET wrapped_key = EXCLUDED.wrapped_key";
    for (changed, undone) in [
        (
            "UPDATE encryption_data_key_wraps SET wrapped_key = 'AAAA'",
            back,
        ),
        // What another provider has does not help this one.
        (
            "DELETE FROM encryption_data_key_wraps WHERE key_ref = 'example:one'",
            back,
        ),
        (
            "UPDATE encryption_data_keys SET check_value = '00'",
            "UPDATE encryption_data_keys k SET check_value = b.check_value FROM stored b \
             WHERE b.id = k.id",
        ),
        // Every wrapped key is bound to it.
        (
            "UPDATE encryption_installation SET installation_id = 'another'",
            "UPDATE encryption_installation SET installation_id = b.installation_id \
             FROM installation b",
        ),
    ] {
        change(changed).await;
        assert!(!keys.look_for_keys().await.expect("it looks"), "{changed}");
        assert!(matches!(keys.missing(), Some(DataKeyError::KeysDamaged)));
        change(undone).await;
        assert!(keys.look_for_keys().await.expect("it looks"), "{undone}");
        assert!(keys.missing().is_none());
    }

    // Wrapped again by the same provider: opened once, and as good as before. A
    // provider that is away for a moment says nothing about the keys.
    let derivation = encryption_data_keys::Entity::find()
        .filter(encryption_data_keys::Column::Purpose.eq("derivation"))
        .one(db.as_ref())
        .await
        .expect("it is read")
        .expect("it is stored");
    let id = KeyId::parse(&derivation.id).expect("a valid id");
    let binding = KeyBinding::new(
        installation_id(db.as_ref()).await.expect("an id"),
        id,
        KeyPurpose::Derivation,
    );
    let wrap = encryption_data_key_wraps::Entity::find()
        .filter(encryption_data_key_wraps::Column::DataKeyId.eq(&derivation.id))
        .filter(encryption_data_key_wraps::Column::KeyRef.eq("example:one"))
        .one(db.as_ref())
        .await
        .expect("it is read")
        .expect("it is stored");
    let key = provider
        .unwrap(&WrappedKey::new(wrap.wrapped_key.clone()), &binding)
        .await
        .expect("it opens");
    let again = provider.wrap(&key, &binding).await.expect("wrapped");
    assert_ne!(again.as_str(), wrap.wrapped_key);
    database
        .execute_sql(&format!(
            "UPDATE encryption_data_key_wraps SET wrapped_key = '{}' \
             WHERE data_key_id = '{}' AND key_ref = 'example:one'",
            again.as_str(),
            derivation.id
        ))
        .await
        .expect("it is changed");
    provider.answers(Answer::Unavailable);
    keys.look_for_keys().await.expect_err("nobody knows");
    assert!(keys.missing().is_none());
    provider.answers(Answer::Right);
    let asked = provider.unwraps();
    for _ in 0..2 {
        assert!(keys.look_for_keys().await.expect("it looks"));
    }
    assert_eq!(provider.unwraps(), asked + 1);
}
