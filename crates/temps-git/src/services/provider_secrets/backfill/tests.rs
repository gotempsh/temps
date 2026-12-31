// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Mutex;
use std::time::Duration;

use sea_orm::{ActiveModelTrait, Set};
use serde_json::json;
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

use super::*;
use crate::services::provider_secrets::{open, seal};

fn encryption(key: char) -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(&key.to_string().repeat(64)).unwrap())
}

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<(String, String)>>);

#[temps_core::async_trait::async_trait]
impl AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.0
            .lock()
            .unwrap()
            .push((operation.operation_type(), operation.serialize()?));
        Ok(())
    }
}

struct Fixture {
    database: TestDatabase,
    audit: Arc<RecordingAudit>,
}

impl Fixture {
    /// A migrated database, or `None` without Docker.
    async fn new() -> Option<Self> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(Self {
                database,
                audit: Arc::default(),
            }),
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable, skipping credential backfill test: {error:#}");
                None
            }
            Err(error) => panic!("credential backfill test database setup failed: {error:#}"),
        }
    }

    /// What a start does with its key before this job runs.
    async fn start(&self, key: char) {
        let encryption = encryption(key);
        let provider = Arc::new(encryption.local_key_provider());
        temps_config::data_keys::DataKeys::new(
            self.database.connection_arc(),
            encryption,
            provider,
        )
        .ensure_derivation_key()
        .await
        .unwrap();
    }

    fn backfill(&self, key: char) -> GitCredentialBackfill {
        GitCredentialBackfill::new(
            self.database.connection_arc(),
            encryption(key),
            self.audit.clone(),
        )
    }

    async fn run(&self, key: char) -> CredentialBackfillSummary {
        self.backfill(key).run_until(&|| false).await.unwrap()
    }

    async fn provider(&self, auth_config: Value, webhook_secret: Option<String>) -> i32 {
        git_providers::ActiveModel {
            name: Set("GitHub".to_string()),
            provider_type: Set("github".to_string()),
            auth_method: Set("pat".to_string()),
            auth_config: Set(auth_config),
            webhook_secret: Set(webhook_secret),
            is_active: Set(true),
            is_default: Set(false),
            ..Default::default()
        }
        .insert(self.database.connection())
        .await
        .unwrap()
        .id
    }

    async fn stored(&self, id: i32) -> git_providers::Model {
        git_providers::Entity::find_by_id(id)
            .one(self.database.connection())
            .await
            .unwrap()
            .unwrap()
    }
}

fn encrypted(encrypted: u64) -> CredentialBackfillSummary {
    CredentialBackfillSummary {
        encrypted,
        ..Default::default()
    }
}

/// What the last release leaves behind, in each of its forms.
#[tokio::test]
async fn an_upgrade_encrypts_what_was_stored_as_plain_text_once() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let app = json!({
        "app_id": 42, "client_id": "client", "client_secret": "SECRET-client",
        "private_key": "SECRET-key", "webhook_secret": "SECRET-webhook",
        "ping_received_at": "2026-12-01T00:00:00Z",
    });
    let tagged = json!({"PersonalAccessToken": {"token": "SECRET-token"}});
    let setup_secret = "0123456789abcdef".repeat(4);
    let app_webhook = encryption('a').encrypt_string("SECRET-webhook").unwrap();
    let app_id = fixture
        .provider(app.clone(), Some(app_webhook.clone()))
        .await;
    let tagged_id = fixture.provider(tagged.clone(), None).await;
    let setup_id = fixture
        .provider(
            json!({"token": encryption('a').encrypt_string("setup-token").unwrap()}),
            Some(setup_secret.clone()),
        )
        .await;
    let empty = json!({"PersonalAccessToken": {"token": ""}});
    let empty_id = fixture.provider(empty.clone(), None).await;
    let before = fixture.stored(app_id).await;
    fixture.start('a').await;

    assert_eq!(fixture.run('a').await, encrypted(3));

    let service = encryption('a');
    let after = fixture.stored(app_id).await;
    assert!(!after.auth_config.to_string().contains("SECRET"));
    assert_eq!(open(&service, &after.auth_config).unwrap(), app);
    assert_eq!(after.webhook_secret, Some(app_webhook));
    assert_eq!(after.updated_at, before.updated_at);
    let after_tagged = fixture.stored(tagged_id).await;
    assert!(!after_tagged.auth_config.to_string().contains("SECRET"));
    assert_eq!(open(&service, &after_tagged.auth_config).unwrap(), tagged);
    let setup = fixture.stored(setup_id).await;
    assert!(setup.auth_config["token"]
        .as_str()
        .unwrap()
        .starts_with(ENCRYPTED_PREFIX));
    assert_eq!(
        open(&service, &setup.auth_config).unwrap(),
        json!({"token": "setup-token"})
    );
    let webhook_secret = setup.webhook_secret.unwrap();
    assert_eq!(
        service.decrypt_string(&webhook_secret).unwrap(),
        setup_secret
    );
    assert_eq!(fixture.stored(empty_id).await.auth_config, empty);

    // The next start changes nothing, and still trusts its key.
    fixture.start('a').await;
    assert_eq!(fixture.run('a').await, encrypted(0));
    assert_eq!(fixture.stored(app_id).await, after);
    let audit = fixture.audit.0.lock().unwrap();
    let [(operation, record)] = audit.as_slice() else {
        panic!("one record for the run that changed something: {audit:?}");
    };
    assert_eq!(operation, "LEGACY_GIT_PROVIDER_CREDENTIALS_ENCRYPTED");
    assert!(!record.contains("SECRET"), "{record}");
}

/// With the wrong encryption_key file, plain credentials are still readable
/// once the right one is back.
#[tokio::test]
async fn a_key_that_does_not_fit_changes_nothing() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let sealed = seal(&encryption('a'), &json!({"token": "SECRET-sealed"})).unwrap();
    let sealed_id = fixture.provider(sealed.clone(), None).await;
    let plain = json!({"username": "deploy", "password": "SECRET-plain"});
    let plain_id = fixture.provider(plain.clone(), None).await;

    // The encrypted credential is what shows that the key is another one.
    fixture.start('b').await;
    let error = fixture
        .backfill('b')
        .run_until(&|| false)
        .await
        .unwrap_err();
    assert!(
        matches!(error, CredentialBackfillError::KeyNotRecorded),
        "{error}"
    );
    assert_eq!(fixture.stored(plain_id).await.auth_config, plain);
    assert_eq!(fixture.stored(sealed_id).await.auth_config, sealed);

    fixture.start('a').await;
    assert_eq!(fixture.run('a').await, encrypted(1));
    assert_eq!(fixture.stored(sealed_id).await.auth_config, sealed);
}

/// A value that does not open is kept, next to a plain one that is encrypted.
#[tokio::test]
async fn a_value_that_does_not_open_is_reported_and_kept() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture.start('a').await;
    let damaged = seal(&encryption('b'), &json!({"client_secret": "SECRET-old"})).unwrap();
    let mut config = damaged.clone();
    config["private_key"] = json!("SECRET-plain");
    let id = fixture.provider(config, None).await;

    let summary = fixture.run('a').await;
    assert_eq!((summary.encrypted, summary.unreadable), (1, 1));
    let after = fixture.stored(id).await.auth_config;
    assert_eq!(after["client_secret"], damaged["client_secret"]);
    assert!(!after.to_string().contains("SECRET"));
    let summary = fixture.run('a').await;
    assert_eq!((summary.encrypted, summary.unreadable), (0, 1));
}

/// Somebody replaces the credential while the job waits for the row.
#[tokio::test]
async fn an_edit_under_way_wins() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture.start('a').await;
    let id = fixture.provider(json!({"token": "old-token"}), None).await;
    let service = encryption('a');
    let entered = seal(&service, &json!({"token": "new-token"})).unwrap();

    let edit = fixture.database.connection().begin().await.unwrap();
    git_providers::Entity::find_by_id(id)
        .lock_exclusive()
        .one(&edit)
        .await
        .unwrap();
    let backfill = fixture.backfill('a');
    let run = tokio::spawn(async move { backfill.run_until(&|| false).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!run.is_finished(), "it waits for the row");
    git_providers::Entity::update_many()
        .col_expr(
            git_providers::Column::AuthConfig,
            Expr::value(entered.clone()),
        )
        .filter(git_providers::Column::Id.eq(id))
        .exec(&edit)
        .await
        .unwrap();
    edit.commit().await.unwrap();

    assert_eq!(run.await.unwrap(), encrypted(0));
    assert_eq!(fixture.stored(id).await.auth_config, entered);
}

#[tokio::test]
async fn a_server_that_stops_leaves_the_rest_for_the_next_start() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture.start('a').await;
    let plain = json!({"token": "plain-token"});
    let id = fixture.provider(plain.clone(), None).await;
    let summary = fixture.backfill('a').run_until(&|| true).await.unwrap();
    assert_eq!(summary, encrypted(0));
    assert_eq!(fixture.stored(id).await.auth_config, plain);
    assert_eq!(fixture.run('a').await, encrypted(1));
}

#[test]
fn only_what_setup_stored_counts_as_a_plain_webhook_secret() {
    assert!(is_plain_webhook_secret(&"5f".repeat(32)));
    for other in [
        "",
        "short",
        &"5F".repeat(32),
        &"5f".repeat(31),
        &encryption('a').encrypt_string("secret").unwrap(),
    ] {
        assert!(!is_plain_webhook_secret(other), "{other}");
    }
}
