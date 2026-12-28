// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use temps_entities::domains;

const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

async fn setup() -> Option<(
    temps_test_utils::TestDatabase,
    Arc<EncryptionService>,
    DefaultCertificateRepository,
)> {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker not available, skipping test: {error}");
            return None;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let encryption = Arc::new(EncryptionService::new(KEY).unwrap());
    let repo = DefaultCertificateRepository::new(test_db.db.clone(), encryption.clone());
    Some((test_db, encryption, repo))
}

/// A row holding a certificate that expires in `days`, superseded when
/// `superseded`.
async fn row(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    name: &str,
    days: i64,
    superseded: bool,
) -> domains::Model {
    domains::ActiveModel {
        domain: Set(name.to_string()),
        status: Set("active".to_string()),
        is_wildcard: Set(false),
        verification_method: Set("http-01".to_string()),
        certificate: Set(Some(format!("pem-{name}-{superseded}"))),
        private_key: Set(Some(encryption.encrypt_string("key").unwrap())),
        expiration_time: Set(Some(Utc::now() + Duration::days(days))),
        superseded_at: Set(superseded.then(Utc::now)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

fn certificate(name: &str) -> Certificate {
    Certificate {
        id: 0,
        domain: name.to_string(),
        certificate_pem: "imported-pem".to_string(),
        private_key_pem: "imported-key".to_string(),
        expiration_time: Utc::now() + Duration::days(90),
        last_renewed: Some(Utc::now()),
        is_wildcard: false,
        verification_method: "manual".to_string(),
        status: CertificateStatus::Active,
    }
}

/// The renewal scheduler renews the certificate the proxy and the
/// ingress workers serve, the live row; a superseded duplicate that
/// expires as soon is never renewed.
#[tokio::test]
async fn renewal_pages_only_the_live_row_of_a_name() {
    let Some((test_db, encryption, repo)) = setup().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let duplicate = row(db, &encryption, "served.example.com", 5, true).await;
    let live = row(db, &encryption, "served.example.com", 5, false).await;

    let page = repo.expiring_certificate_page(30, 0).await.unwrap();
    let ids: Vec<i32> = page.iter().map(|cert| cert.id).collect();
    assert_eq!(
        ids,
        vec![live.id],
        "duplicate {} is not renewed",
        duplicate.id
    );
    let all = repo.find_expiring_certificates(30).await.unwrap();
    assert_eq!(all.iter().map(|c| c.id).collect::<Vec<_>>(), vec![live.id]);
}

/// An import stores its certificate on the live row of the name, in any
/// spelling, and never on a superseded duplicate.
#[tokio::test]
async fn an_import_updates_the_live_row_and_leaves_duplicates_alone() {
    let Some((test_db, encryption, repo)) = setup().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let duplicate = row(db, &encryption, "import.example.com", 40, true).await;
    let live = row(db, &encryption, "import.example.com", 40, false).await;

    let saved = repo
        .save_certificate(certificate("Import.Example.COM."))
        .await
        .unwrap();

    assert_eq!(saved.id, live.id);
    let stored = domains::Entity::find_by_id(live.id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.certificate.as_deref(), Some("imported-pem"));
    let untouched = domains::Entity::find_by_id(duplicate.id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(untouched, duplicate);
}

/// An import that races the deletion of the name's live row stores a new
/// live row: it neither fails nor writes onto the superseded duplicate.
#[tokio::test]
async fn an_import_after_its_row_was_deleted_creates_one_live_row() {
    let Some((test_db, encryption, repo)) = setup().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let duplicate = row(db, &encryption, "race.example.com", 40, true).await;
    let live = row(db, &encryption, "race.example.com", 40, false).await;
    domains::Entity::delete_by_id(live.id)
        .exec(db)
        .await
        .unwrap();

    let saved = repo
        .save_certificate(certificate("race.example.com"))
        .await
        .unwrap();
    let again = repo
        .save_certificate(certificate("RACE.example.com"))
        .await
        .unwrap();

    assert_ne!(saved.id, duplicate.id);
    assert_eq!(again.id, saved.id, "a second import updates the same row");
    let live_rows = domains::Entity::find()
        .filter(domains::live_named(["race.example.com"]))
        .count(db)
        .await
        .unwrap();
    assert_eq!(live_rows, 1);
    let untouched = domains::Entity::find_by_id(duplicate.id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(untouched, duplicate);
}

/// Names beyond ASCII are refused: PostgreSQL's `lower()` and the
/// runtime's lowercasing disagree on them.
#[tokio::test]
async fn an_import_of_a_non_ascii_name_is_refused() {
    let Some((test_db, _encryption, repo)) = setup().await else {
        return;
    };
    let error = repo
        .save_certificate(certificate("BÜCHER.example.com"))
        .await
        .expect_err("non-ASCII names are refused");
    assert!(error.to_string().contains("BÜCHER.example.com"), "{error}");
    let rows = domains::Entity::find()
        .count(test_db.db.as_ref())
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

/// A lookup in any ASCII spelling finds the live row PostgreSQL's
/// `lower()` indexes: the two lowercasings agree on ASCII.
#[tokio::test]
async fn lookups_in_any_ascii_spelling_find_the_live_row() {
    let Some((test_db, encryption, repo)) = setup().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let live = row(db, &encryption, "case.example.com", 40, false).await;
    for spelling in [
        "CASE.EXAMPLE.COM",
        " Case.Example.Com. ",
        "case.example.com",
    ] {
        let found = domains::find_live(db, spelling).await.unwrap();
        assert_eq!(found.map(|r| r.id), Some(live.id), "{spelling:?}");
        let cert = repo.find_certificate(spelling).await.unwrap();
        assert_eq!(cert.map(|c| c.id), Some(live.id), "{spelling:?}");
    }
    assert!(domains::find_live(db, "cäse.example.com")
        .await
        .unwrap()
        .is_none());
}

/// Saving for a caller that owns no row of the name adds one, and never
/// replaces the certificate of a row someone else added meanwhile. Saving
/// over an owned row writes that row only, while it is the name's live one.
#[tokio::test]
async fn saving_an_owned_certificate_never_replaces_another_row() {
    use sea_orm::TransactionTrait;
    let Some((test_db, encryption, repo)) = setup().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let theirs = row(db, &encryption, "theirs.example.com", 40, false).await;
    let stored = |id: i32| async move {
        domains::Entity::find_by_id(id)
            .one(db)
            .await
            .unwrap()
            .unwrap()
    };

    let txn = db.begin().await.unwrap();
    let refused = repo
        .save_certificate_owned(&txn, certificate("theirs.example.com"), None)
        .await;
    assert!(
        matches!(refused, Err(RepositoryError::DuplicateEntry(_))),
        "{refused:?}"
    );
    // The row the caller owned is gone, or was never this name's.
    for owned in [theirs.id + 1000, theirs.id] {
        let name = if owned == theirs.id {
            "other.example.com"
        } else {
            "theirs.example.com"
        };
        let refused = repo
            .save_certificate_owned(&txn, certificate(name), Some(owned))
            .await;
        assert!(
            matches!(refused, Err(RepositoryError::NotFound(_))),
            "{refused:?}"
        );
    }
    txn.commit().await.unwrap();
    assert_eq!(stored(theirs.id).await, theirs);

    let txn = db.begin().await.unwrap();
    let added = repo
        .save_certificate_owned(&txn, certificate("Mine.example.com"), None)
        .await
        .unwrap();
    let mut renewed = certificate("mine.example.com");
    renewed.certificate_pem = "renewed-pem".to_string();
    let saved = repo
        .save_certificate_owned(&txn, renewed, Some(added.id))
        .await
        .unwrap();
    txn.commit().await.unwrap();
    assert_eq!(saved.id, added.id);
    let mine = stored(added.id).await;
    assert_eq!(mine.domain, "mine.example.com");
    assert_eq!(mine.certificate.as_deref(), Some("renewed-pem"));
    assert_eq!(stored(theirs.id).await, theirs);
}

/// A private key of the installation's own key, met by a server that runs with
/// another one, and the other way round.
#[tokio::test]
async fn a_private_key_that_does_not_open_keeps_no_other_certificate_waiting() {
    let Some((test_db, encryption, repo)) = setup().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let other = EncryptionService::new(&"b".repeat(64)).unwrap();
    let closed = row(db, &other, "closed.example.com", 5, false).await;
    let opens = row(db, &encryption, "opens.example.com", 5, false).await;
    let ids = |certs: &[Certificate]| certs.iter().map(|cert| cert.id).collect::<Vec<_>>();

    // The key may be the wrong one: what it does not open is not replaced.
    let page = repo.expiring_certificate_page(30, 0).await.unwrap();
    assert_eq!(ids(&page), [opens.id]);
    let all = repo.find_expiring_certificates(30).await.unwrap();
    assert_eq!(ids(&all), [opens.id]);

    // Nobody can tell whether it is the right one, so the other one stays.
    let keys = started(&test_db, &encryption).await;
    assert!(repo.waits_for_key().await.unwrap());
    let page = repo.expiring_certificate_page(30, 0).await.unwrap();
    assert_eq!(ids(&page), [opens.id]);

    // It is the installation's own, so nothing opens the other one any more.
    keys.keep_key(&keys.own_key(), |_, _| Box::pin(async { Ok(()) }))
        .await
        .unwrap();
    assert!(!repo.waits_for_key().await.unwrap());
    let page = repo.expiring_certificate_page(30, 0).await.unwrap();
    assert_eq!(ids(&page), [closed.id, opens.id]);
    assert_eq!(page[0].private_key_pem, "", "it is not passed on sealed");
    assert_eq!(page[0].domain, "closed.example.com");
    assert_eq!(page[1].private_key_pem, "key");
}

/// What a server does first when it starts with `encryption`'s key.
async fn started(
    test_db: &temps_test_utils::TestDatabase,
    encryption: &Arc<EncryptionService>,
) -> temps_config::data_keys::DataKeys {
    let provider = Arc::new(encryption.local_key_provider());
    let keys =
        temps_config::data_keys::DataKeys::new(test_db.db.clone(), encryption.clone(), provider);
    keys.ensure_derivation_key().await.expect("it starts");
    keys
}

async fn secret(test_db: &temps_test_utils::TestDatabase, name: &str, key: &EncryptionService) {
    let sealed = key.encrypt_string("{}").unwrap();
    test_db
        .execute_sql(&format!(
            "INSERT INTO notification_providers \
             (name, provider_type, config, enabled, created_at, updated_at) \
             VALUES ('{name}', 'email', '{sealed}', true, now(), now())"
        ))
        .await
        .unwrap();
}

/// A certificate issued while the server ran with a wrong key file is replaced as
/// soon as the original one is back, however long it is valid. Also when a person
/// still has to decide about that key, because of a secret of one lost long ago.
#[tokio::test]
async fn a_certificate_of_the_wrong_key_is_replaced_once_the_original_is_back() {
    for has_old_secret in [false, true] {
        let Some((test_db, original, repo)) = setup().await else {
            return;
        };
        let db = test_db.db.as_ref();
        secret(&test_db, "mail", &original).await;
        let kept = row(db, &original, "kept.example.com", 80, false).await;
        if has_old_secret {
            let lost = EncryptionService::new(&"c".repeat(64)).unwrap();
            secret(&test_db, "old", &lost).await;
            row(db, &lost, "old.example.com", 80, false).await;
        }

        let wrong = Arc::new(EncryptionService::new(&"b".repeat(64)).unwrap());
        started(&test_db, &wrong).await;
        let with_wrong = DefaultCertificateRepository::new(test_db.db.clone(), wrong.clone());
        let page = with_wrong.expiring_certificate_page(90, 0).await.unwrap();
        assert!(page.is_empty(), "the original key opens them: {page:?}");
        // Valid for longer than any window. Sealed as an issued one is, which a key
        // that does not fit still does.
        let seals = EncryptionService::new(&"b".repeat(64)).unwrap();
        let issued = row(db, &seals, "issued.example.com", 300, false).await;

        started(&test_db, &original).await;
        assert_eq!(repo.waits_for_key().await.unwrap(), has_old_secret);
        let page = repo.expiring_certificate_page(30, 0).await.unwrap();
        assert_eq!(page.len(), 1, "{page:?}");
        assert_eq!(page[0].id, issued.id);
        assert!(page[0].has_lost_its_key());
        assert_ne!(page[0].id, kept.id);
    }
}

/// Temps gets another certificate from the authority, but not one that somebody
/// brought along.
#[tokio::test]
async fn an_uploaded_private_key_is_not_saved_with_a_key_that_does_not_fit() {
    let Some((test_db, original, _)) = setup().await else {
        return;
    };
    secret(&test_db, "mail", &original).await;
    let wrong = Arc::new(EncryptionService::new(&"b".repeat(64)).unwrap());
    started(&test_db, &wrong).await;
    let repo = DefaultCertificateRepository::new(test_db.db.clone(), wrong);

    let refused = repo.save_certificate(certificate("mine.example.com")).await;
    assert!(refused.is_err(), "{refused:?}");
    let issued = Certificate {
        verification_method: "http-01".to_string(),
        ..certificate("issued.example.com")
    };
    repo.save_certificate(issued).await.expect("it is saved");
}

/// A private key says which data key it needs. While that one is not open here, for
/// example because its row is gone, the certificate is not replaced, also when the
/// installation key is the right one: with the data key back, it opens.
#[tokio::test]
async fn a_certificate_whose_data_key_is_missing_is_not_replaced() {
    use temps_core::data_keys::{DataKey, KeyId, KeyPurpose, KeyRing};
    let Some((test_db, encryption, repo)) = setup().await else {
        return;
    };
    let db = test_db.db.as_ref();
    // A new installation uses data keys at once.
    started(&test_db, &encryption).await;
    // The database would refuse a value whose key it does not have.
    test_db
        .execute_sql("DROP TRIGGER sealed_value_has_its_key ON domains")
        .await
        .unwrap();
    let elsewhere = EncryptionService::new(KEY).unwrap();
    let (id, key) = (KeyId::generate().unwrap(), DataKey::generate().unwrap());
    let mut ring = KeyRing::default();
    ring.insert(id.clone(), KeyPurpose::Certificates, key);
    ring.activate(KeyPurpose::Certificates, id);
    elsewhere.install_data_keys(ring);
    let place = "domains.private_key";
    let missing = elsewhere.encrypt_string_in(place, "key").unwrap();
    let opens = encryption.encrypt_string_in(place, "key").unwrap();
    // The key of this one is here, and still does not open it.
    let another = encryption.encrypt_string_in(place, "key").unwrap();
    let (start, _) = opens.rsplit_once(':').unwrap();
    let (_, body) = another.rsplit_once(':').unwrap();
    let damaged = format!("{start}:AAAA{}", &body[4..]);
    let mut ids = Vec::new();
    for (name, sealed) in [
        ("missing.example.com", &missing),
        ("opens.example.com", &opens),
        ("damaged.example.com", &damaged),
    ] {
        assert!(sealed.starts_with("tk1:"), "{sealed}");
        let mut row: domains::ActiveModel = row(db, &encryption, name, 5, false)
            .await
            .into_active_model();
        row.private_key = Set(Some(sealed.clone()));
        ids.push(row.update(db).await.unwrap().id);
    }

    assert!(!repo.waits_for_key().await.unwrap());
    let page = repo.expiring_certificate_page(30, 0).await.unwrap();
    let found: Vec<_> = page
        .iter()
        .map(|cert| (cert.id, cert.has_lost_its_key()))
        .collect();
    assert_eq!(found, [(ids[1], false), (ids[2], true)]);
    let stored = domains::Entity::find_by_id(ids[0])
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.private_key.as_deref(), Some(missing.as_str()));
}
