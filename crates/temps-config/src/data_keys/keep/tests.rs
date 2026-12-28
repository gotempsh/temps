// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::{DatabaseBackend, EntityTrait, Statement};
use temps_core::key_provider::KeyProvider;
use temps_core::{AuditError, EncryptionError, EncryptionService};

use super::*;
use crate::installation_key_check::tests::Server;

/// An installation with secrets the running server's key does not open.
async fn in_doubt() -> Option<(Server, DataKeys)> {
    let server = Server::new().await?;
    server.project().await;
    for name in ["ONE", "TWO"] {
        server.secret(name, &server.right).await;
    }
    let keys = server.started(&server.wrong).await;
    Some((server, keys))
}

/// Stands for the audit entry.
fn note<'t>(
    kept: KeptKey,
    transaction: &'t DatabaseTransaction,
) -> BoxFuture<'t, Result<KeptKey, AuditError>> {
    Box::pin(async move {
        transaction
            .execute_unprepared(
                "INSERT INTO settings (id, data, created_at, updated_at) \
                 VALUES (77, '{}', now(), now())",
            )
            .await
            .expect("the note is written");
        Ok(kept)
    })
}

fn fail<'t>(
    kept: KeptKey,
    transaction: &'t DatabaseTransaction,
) -> BoxFuture<'t, Result<KeptKey, AuditError>> {
    Box::pin(async move {
        note(kept, transaction).await?;
        Err(AuditError::Write {
            operation: "ENCRYPTION_KEY_KEPT".to_string(),
            source: "no space left".into(),
        })
    })
}

async fn noted(server: &Server) -> bool {
    temps_entities::settings::Entity::find_by_id(77)
        .one(server.database.connection_arc().as_ref())
        .await
        .unwrap()
        .is_some()
}

/// Every secret as it is stored.
async fn stored(server: &Server) -> Vec<String> {
    server
        .database
        .connection_arc()
        .query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT value FROM secrets ORDER BY id",
        ))
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get("", "value").unwrap())
        .collect()
}

fn saves(keys: &DataKeys) -> Result<String, EncryptionError> {
    keys.encryption.encrypt_string("entered")
}

fn is_doubted(answer: Result<String, EncryptionError>) -> bool {
    matches!(answer, Err(EncryptionError::KeyDoesNotFit))
}

#[tokio::test]
async fn a_kept_key_is_the_one_of_the_installation() {
    let Some((server, keys)) = in_doubt().await else {
        return;
    };
    let before = stored(&server).await;
    assert!(is_doubted(saves(&keys)), "it opens none of the secrets");
    let shown = keys.key_in_doubt().await.expect("it is in doubt");
    assert_eq!(
        shown,
        KeptKey {
            key_ref: keys.own_key(),
            secrets_opened: 0,
            secrets_tried: 2,
            unopened: vec!["secrets.value".to_string()],
            not_judged: Vec::new(),
        }
    );

    let kept = keys
        .keep_key(&shown.key_ref, note)
        .await
        .expect("it is kept");
    assert_eq!(kept, shown);
    assert!(noted(&server).await);
    assert_eq!(server.doubt().await, None);
    assert_eq!(stored(&server).await, before, "no stored value changes");
    saves(&keys).expect("secrets are saved again");

    // It stays so, and the original file does not start any more.
    assert!(server.start(&server.wrong).await);
    let original = DataKeys::new(
        server.database.connection_arc(),
        server.right.clone(),
        std::sync::Arc::new(server.right.local_key_provider()),
    );
    let refused = original.open(Unopened::Refuse).await.unwrap_err();
    assert!(refused.is_unopened_key(), "{refused}");

    let again = keys.keep_key(&shown.key_ref, note).await.unwrap_err();
    assert!(matches!(again, KeepKeyError::OnRecord { .. }), "{again}");
}

#[tokio::test]
async fn without_the_audit_entry_nothing_is_decided() {
    let Some((server, keys)) = in_doubt().await else {
        return;
    };
    let refused = keys.keep_key(&keys.own_key(), fail).await.unwrap_err();
    assert!(matches!(refused, KeepKeyError::Audit(_)), "{refused}");
    assert!(!noted(&server).await);
    assert!(server.doubt().await.is_some());
    assert!(is_doubted(saves(&keys)));
    assert!(
        server.start(&server.right).await,
        "the original is accepted"
    );
}

#[tokio::test]
async fn only_the_key_that_was_seen_is_kept() {
    let Some((server, keys)) = in_doubt().await else {
        return;
    };
    let seen = server.right.local_key_provider().key_ref().to_string();
    let refused = keys.keep_key(&seen, note).await.unwrap_err();
    assert!(
        matches!(refused, KeepKeyError::AnotherKeySeen { .. }),
        "{refused}"
    );
    assert!(!noted(&server).await);
    assert!(server.doubt().await.is_some());
}

#[tokio::test]
async fn a_key_on_record_is_not_replaced() {
    let Some((server, keys)) = in_doubt().await else {
        return;
    };
    // The original is back, on another server.
    assert!(server.start(&server.right).await);
    let refused = keys.keep_key(&keys.own_key(), note).await.unwrap_err();
    assert!(
        matches!(refused, KeepKeyError::OnRecord { .. }),
        "{refused}"
    );
    assert!(!noted(&server).await);

    // The one that runs with the other file writes nothing from now on.
    keys.look_for_decision().await.unwrap();
    assert!(matches!(
        saves(&keys),
        Err(EncryptionError::AnotherKeyIsOnRecord)
    ));
    assert!(keys.encryption.made_by_temps().encrypt_string("t").is_err());
}

#[tokio::test]
async fn a_key_nothing_speaks_against_is_not_kept() {
    let Some((server, keys)) = in_doubt().await else {
        return;
    };
    // Another server's key is in doubt, and not this one's.
    let own = server.right.local_key_provider();
    let other = DataKeys::new(
        server.database.connection_arc(),
        server.right.clone(),
        std::sync::Arc::new(own),
    );
    let refused = other.keep_key(&other.own_key(), note).await.unwrap_err();
    assert!(
        matches!(refused, KeepKeyError::NotInDoubt { .. }),
        "{refused}"
    );
    // None is.
    server.run("DELETE FROM encryption_key_doubts").await;
    let refused = keys.keep_key(&keys.own_key(), note).await.unwrap_err();
    assert!(
        matches!(refused, KeepKeyError::NotInDoubt { .. }),
        "{refused}"
    );
    assert!(!noted(&server).await);
}

/// Two servers, one database, one key: the decision reaches the other one too.
#[tokio::test]
async fn the_decision_reaches_a_server_with_the_same_key() {
    let Some((server, keys)) = in_doubt().await else {
        return;
    };
    let second = server.started(&server.wrong).await;
    assert!(is_doubted(saves(&second)));
    keys.keep_key(&keys.own_key(), note)
        .await
        .expect("it is kept");
    second.look_for_decision().await.unwrap();
    saves(&second).expect("it saves again");
}

/// Two people decide at once, on servers with different keys: one of them wins.
#[tokio::test]
async fn two_decisions_at_once_keep_one_key() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    // A third key's secrets, so that both are in doubt.
    let third = EncryptionService::new(&"c".repeat(64)).unwrap();
    server.secret("ONE", &third).await;
    let (first, second) = (
        server.started(&server.right).await,
        server.started(&server.wrong).await,
    );
    let (one, two) = (first.own_key(), second.own_key());
    let (one, two) = tokio::join!(first.keep_key(&one, note), second.keep_key(&two, note));
    assert_ne!(one.is_ok(), two.is_ok(), "{one:?} {two:?}");
    let refused = one.err().or(two.err()).unwrap();
    assert!(
        matches!(refused, KeepKeyError::OnRecord { .. }),
        "{refused}"
    );
}

/// Naming a key provider does not move an installation that is in use.
#[tokio::test]
async fn a_provider_named_later_is_not_moved_to() {
    let Some((server, keys)) = in_doubt().await else {
        return;
    };
    server
        .run(
            "INSERT INTO users (name, email, created_at, updated_at) \
             VALUES ('u', 'user@example.com', now(), now())",
        )
        .await;
    struct Elsewhere(temps_core::key_provider::KeyRef);
    #[async_trait::async_trait]
    impl KeyProvider for Elsewhere {
        fn key_ref(&self) -> &temps_core::key_provider::KeyRef {
            &self.0
        }
        async fn wrap(
            &self,
            _: &temps_core::data_keys::DataKey,
            _: &temps_core::key_provider::KeyBinding,
        ) -> Result<temps_core::key_provider::WrappedKey, temps_core::key_provider::KeyProviderError>
        {
            panic!("nothing is wrapped")
        }
        async fn unwrap(
            &self,
            _: &temps_core::key_provider::WrappedKey,
            _: &temps_core::key_provider::KeyBinding,
        ) -> Result<temps_core::data_keys::DataKey, temps_core::key_provider::KeyProviderError>
        {
            panic!("nothing is unwrapped")
        }
    }
    let elsewhere = Elsewhere(temps_core::key_provider::KeyRef::new("example", "one"));
    let named = DataKeys::new(
        server.database.connection_arc(),
        keys.encryption.clone(),
        std::sync::Arc::new(elsewhere),
    );
    let refused = named.keep_key(&named.own_key(), note).await.unwrap_err();
    assert!(
        matches!(
            refused,
            KeepKeyError::DataKey(DataKeyError::NotMoved { .. })
        ),
        "{refused}"
    );
    assert!(server.doubt().await.is_some());
}

/// What is refused depends on the secrets people entered, and on nothing else.
#[tokio::test]
async fn a_key_that_opens_some_secrets_or_has_none_against_it_saves() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    // Nobody can enter or delete this one.
    server.unused_value(&server.right).await;
    let keys = server.started(&server.wrong).await;
    assert!(server.doubt().await.is_some());
    saves(&keys).expect("a leftover keeps nobody out");

    server.secret("ONE", &server.right).await;
    server.secret("TWO", &server.right).await;
    let keys = server.started(&server.wrong).await;
    assert!(is_doubted(saves(&keys)));
    keys.encryption
        .made_by_temps()
        .encrypt_string("token")
        .expect("deployments go on");

    server.secret("THREE", &server.wrong).await;
    let keys = server.started(&server.wrong).await;
    assert!(server.doubt().await.is_some());
    saves(&keys).expect("it opens one of them");
}

/// What was saved since the first doubt is no evidence for or against a key, but a
/// key that opens nothing people entered still saves none.
#[tokio::test]
async fn a_key_that_opens_nothing_entered_since_refuses_as_well() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.secret("ONE", &server.right).await;
    server.secret("TWO", &server.wrong).await;
    let keys = server.started(&server.wrong).await;
    saves(&keys).expect("it opens one of them");
    server.run("DELETE FROM secrets").await;
    server.secret("ONE", &server.wrong).await;
    server.secret("TWO", &server.wrong).await;

    let keys = server.started(&server.right).await;
    assert!(server.doubt().await.is_some());
    assert!(is_doubted(saves(&keys)));
}

/// A first start and a decision wait for one another, and never both.
#[tokio::test]
async fn a_start_waits_for_a_decision() {
    let Some(server) = Server::new().await else {
        return;
    };
    let db = server.database.connection_arc();
    let decision = db.begin().await.unwrap();
    installation_key_doubt::lock(&decision).await.unwrap();
    let start = server.started(&server.right);
    let decide = async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        decision
            .execute_unprepared(
                "INSERT INTO encryption_data_keys (id, purpose, check_value, created_at) \
                 VALUES (repeat('a', 32), 'derivation', 'value', now())",
            )
            .await
            .expect("the start holds nothing the decision needs");
        decision.rollback().await.unwrap();
    };
    let (keys, ()) = tokio::join!(start, decide);
    saves(&keys).expect("it is recorded after that");
    assert!(server.start(&server.right).await);
}

/// `--start-with-unopened-data-keys`: whoever says so can go on.
#[tokio::test]
async fn a_server_started_in_spite_of_the_record_saves() {
    let Some((server, keys)) = in_doubt().await else {
        return;
    };
    assert!(server.start(&server.right).await);
    let own = std::sync::Arc::new(EncryptionService::new(&"b".repeat(64)).unwrap());
    let provider = std::sync::Arc::new(own.local_key_provider());
    let started = DataKeys::new(server.database.connection_arc(), own, provider);
    assert!(started.open(Unopened::Refuse).await.is_err());
    assert!(!started.is_in_spite_of_the_record());
    started.open(Unopened::Report).await.expect("it starts");
    assert!(started.is_in_spite_of_the_record());
    started.look_for_decision().await.unwrap();
    saves(&started).expect("the operator asked for it");
    assert!(!keys.is_in_spite_of_the_record());
}

/// Data keys seal the secrets, and the record of the installation key is gone. A key
/// that opens them can be kept. With any other one on record no server could start.
#[tokio::test]
async fn a_key_that_does_not_open_the_data_keys_in_use_is_not_kept() {
    let Some(server) = Server::new().await else {
        return;
    };
    // A new installation uses data keys at once.
    let right = server.started(&server.right).await;
    let sealed = right
        .encryption
        .encrypt_string_in("analytics_identity_salts.salt", "salt")
        .unwrap();
    assert!(sealed.starts_with("tk1:"), "{sealed}");
    server
        .run(&format!(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{sealed}')"
        ))
        .await;
    server
        .run("DELETE FROM encryption_data_keys WHERE purpose = 'derivation'")
        .await;
    let (right, wrong) = (
        server.started(&server.right).await,
        server.started(&server.wrong).await,
    );
    let refused = wrong.keep_key(&wrong.own_key(), note).await.unwrap_err();
    assert!(
        matches!(refused, KeepKeyError::DataKeysDoNotOpen { .. }),
        "{refused}"
    );
    assert!(!noted(&server).await);
    assert!(server.doubt().await.is_some());

    right
        .keep_key(&right.own_key(), note)
        .await
        .expect("it is kept");
    let next = server.started(&server.right).await;
    next.open(Unopened::Refuse).await.expect("it starts");
    assert_eq!(
        *next
            .encryption
            .decrypt_in("analytics_identity_salts.salt", &sealed)
            .unwrap(),
        *b"salt"
    );
}
