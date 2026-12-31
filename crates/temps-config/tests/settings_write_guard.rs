// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every way `temps-config` stores settings asks the installed
//! [`SettingsWriteGuard`], and nothing is stored that it does not allow.
//!
//! The guard is process-wide, so these tests have a binary of their own.

#![allow(
    clippy::expect_used,
    reason = "an integration test asserts by failing, helper functions included"
)]

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::BoxFuture;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, Database, DatabaseConnection, DatabaseTransaction,
    EntityTrait, Schema, Set, Statement, TransactionTrait,
};
use serde_json::{json, Value};
use temps_config::onboarding::{OnboardingError, OnboardingPatch, OnboardingService};
use temps_config::private_ingress::{PrivateIngressError, PrivateIngressService};
use temps_config::private_server::PrivateServerChange;
use temps_config::settings_guard::{
    install_settings_write_guard, store_settings_document, SettingsWrite, SettingsWriteDecision,
    SettingsWriteGuard, StoreSettingsError,
};
use temps_config::{AppSettings, ConfigService, ConfigServiceError, ServerConfig};
use temps_core::settings_refusal::SettingsWriteRefusal;
use temps_entities::settings;

/// What [`TestGuard`] answers, kept in the settings themselves so that tests
/// running side by side do not change each other's answer.
const ANSWER: &str = "test_guard_answer";
const REASON: &str = "Not on this instance.";

struct TestGuard;

#[async_trait]
impl SettingsWriteGuard for TestGuard {
    async fn check(
        &self,
        transaction: &DatabaseTransaction,
        write: SettingsWrite<'_>,
    ) -> Result<SettingsWriteDecision, Box<dyn std::error::Error + Send + Sync>> {
        // The transaction is usable, and still sees what is stored.
        let row = settings::Entity::find_by_id(1).one(transaction).await?;
        assert!(row.as_ref().map(|row| &row.data) == write.stored);

        let refuse = || SettingsWriteDecision::Refuse {
            reason: REASON.to_string(),
        };
        let Some(stored) = write.stored else {
            let refused = write.proposed["preview_domain"] == "refused.example.com";
            return Ok(if refused {
                refuse()
            } else {
                SettingsWriteDecision::Allow
            });
        };
        match stored.get(ANSWER).and_then(Value::as_str) {
            Some("refuse") => Ok(refuse()),
            Some("fail") => Err("the rules could not be read".into()),
            Some("timeout") => {
                let timeout = statement_timeout(transaction).await;
                assert_eq!(write.proposed["expected_timeout"], timeout);
                Ok(SettingsWriteDecision::Allow)
            }
            Some("broken query") => {
                transaction
                    .execute_unprepared("SELECT * FROM a_table_that_is_missing")
                    .await?;
                Ok(SettingsWriteDecision::Allow)
            }
            Some("query") => {
                transaction
                    .execute_unprepared("SELECT pg_sleep(60)")
                    .await?;
                Ok(SettingsWriteDecision::Allow)
            }
            Some("hang") => {
                // Let the time limit pass at once.
                tokio::time::pause();
                std::future::pending().await
            }
            _ => Ok(SettingsWriteDecision::Allow),
        }
    }
}

async fn statement_timeout(transaction: &DatabaseTransaction) -> String {
    transaction
        .query_one(Statement::from_string(
            transaction.get_database_backend(),
            "SHOW statement_timeout",
        ))
        .await
        .expect("show the limit")
        .expect("a limit")
        .try_get("", "statement_timeout")
        .expect("read the limit")
}

async fn test_database(what: &str) -> Option<temps_test_utils::TestDatabase> {
    install_settings_write_guard(Arc::new(TestGuard));
    match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping {what}: Docker unavailable: {error}");
            None
        }
        Err(error) => panic!("{what} database failed: {error}"),
    }
}

fn config_service(db: &Arc<DatabaseConnection>) -> ConfigService {
    let config = ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgresql://test".to_string(),
        None,
        Some("127.0.0.1:8000".to_string()),
    )
    .expect("server config");
    ConfigService::new(Arc::new(config), db.clone())
}

async fn store_directly(db: &DatabaseConnection, data: Value) {
    settings::Entity::delete_by_id(1)
        .exec(db)
        .await
        .expect("remove the settings row");
    let now = chrono::Utc::now();
    settings::ActiveModel {
        id: Set(1),
        data: Set(data),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .expect("insert the settings row");
}

async fn stored(db: &DatabaseConnection) -> Option<Value> {
    settings::Entity::find_by_id(1)
        .one(db)
        .await
        .expect("read the settings row")
        .map(|row| row.data)
}

#[derive(Debug)]
enum WriteError {
    Refused(SettingsWriteRefusal),
    Other(String),
}

impl From<ConfigServiceError> for WriteError {
    fn from(error: ConfigServiceError) -> Self {
        match error {
            ConfigServiceError::ChangeRefused(refusal) => Self::Refused(refusal),
            other => Self::Other(other.to_string()),
        }
    }
}

impl From<OnboardingError> for WriteError {
    fn from(error: OnboardingError) -> Self {
        match error {
            OnboardingError::ChangeRefused(refusal) => Self::Refused(refusal),
            other => Self::Other(other.to_string()),
        }
    }
}

impl From<PrivateIngressError> for WriteError {
    fn from(error: PrivateIngressError) -> Self {
        match error {
            PrivateIngressError::ChangeRefused(refusal) => Self::Refused(refusal),
            other => Self::Other(other.to_string()),
        }
    }
}

type Write = fn(Arc<DatabaseConnection>) -> BoxFuture<'static, Result<(), WriteError>>;

/// One write through a `ConfigService` of its own, whose cache knows nothing.
macro_rules! config_write {
    ($name:literal, |$service:ident| $write:expr) => {
        ($name, {
            fn write(db: Arc<DatabaseConnection>) -> BoxFuture<'static, Result<(), WriteError>> {
                Box::pin(async move {
                    let $service = config_service(&db);
                    $write.await?;
                    Ok(())
                })
            }
            write as Write
        })
    };
}

static EXISTING_CA: LazyLock<String> = LazyLock::new(|| {
    temps_core::node_pki::generate_cluster_ca()
        .expect("generate a CA")
        .cert_pem
});

/// Settings that every write below changes.
fn document(answer: &str) -> Value {
    let mut data = AppSettings::default().to_json();
    data[ANSWER] = json!(answer);
    data["agent_sandbox"]["providers"] =
        json!({ "claude_cli": { "credentials_encrypted": "stored" } });
    data["agent_sandbox"]["default_provider"] = json!("codex_cli");
    data["multi_node"]["cluster_ca_cert_pem"] = json!(*EXISTING_CA);
    data["multi_node"]["cluster_ca_key_encrypted"] = json!("stored");
    data["private_ingress"] = json!({
        "listen": "10.0.0.1",
        "updated_at": "2026-01-01T00:00:00Z",
    });
    data
}

/// One write per function that stores the settings document. The ones that go
/// through `update_settings_section` share one entry each for its two callers
/// with logic of their own.
fn writes() -> Vec<(&'static str, Write)> {
    vec![
        config_write!("update_settings", |s| s.update_settings(AppSettings {
            preview_domain: "changed.example.com".to_string(),
            ..Default::default()
        })),
        config_write!("update_setting_field", |s| s.update_setting_field(|all| {
            all.preview_domain = "changed.example.com".to_string();
        })),
        config_write!("update_kv_settings", |s| s.update_kv_settings(|kv| kv
            .container_name =
            "redis-changed".to_string())),
        config_write!("enable_cluster_dns_for_worker", |s| s
            .enable_cluster_dns_for_worker()),
        config_write!("set_sandbox_allowed_node_ids", |s| s
            .set_sandbox_allowed_node_ids(Some(vec![7]))),
        config_write!("set_join_token_hash", |s| s
            .set_join_token_hash(Some("changed".to_string()))),
        config_write!("update_cloud_features", |s| s.update_cloud_features(
            Some(true),
            None,
            None,
            None
        )),
        config_write!("grant_bootstrap_telemetry_consent", |s| s
            .grant_bootstrap_telemetry_consent()),
        config_write!("set_console_access_enabled", |s| s
            .set_console_access_enabled(true)),
        config_write!("set_cloud_backend_url", |s| s
            .set_cloud_backend_url("https://cloud.example.com")),
        config_write!("set_anonymous_telemetry_enabled", |s| s
            .set_anonymous_telemetry_enabled(false)),
        config_write!("set_private_server", |s| s.set_private_server(
            PrivateServerChange {
                enabled: None,
                public_address: Some(Some("203.0.113.7".to_string())),
            }
        )),
        config_write!("update_geo_settings", |s| s
            .update_geo_settings(|geo| geo.stale_lookup_days = Some(7))),
        config_write!("update_agent_provider_credential", |s| s
            .update_agent_provider_credential(
                "claude_cli",
                "api_key",
                "changed",
                true,
                None,
                None
            )),
        config_write!("activate_agent_provider", |s| s
            .activate_agent_provider("claude_cli")),
        config_write!("set_legacy_agent_token", |s| s
            .set_legacy_agent_token("changed".to_string())),
        config_write!("rotate_cluster_ca_material", |s| {
            let replacement = temps_core::node_pki::generate_cluster_ca().expect("generate a CA");
            let current =
                temps_core::node_pki::ca_fingerprint_sha256(&EXISTING_CA).expect("fingerprint");
            async move {
                s.rotate_cluster_ca_material(&current, replacement.cert_pem, "changed".to_string())
                    .await
            }
        }),
        config_write!("apply_cloud_external_url", |s| s
            .apply_cloud_external_url("https://console.example.com", Ok(None))),
        ("onboarding", |db| {
            Box::pin(async move {
                let patch = OnboardingPatch {
                    completed: Some(true),
                    ..Default::default()
                };
                OnboardingService::new(db).update(patch).await?;
                Ok(())
            })
        }),
        ("private_ingress", |db| {
            Box::pin(async move {
                PrivateIngressService::new(db, None).delete().await?;
                Ok(())
            })
        }),
    ]
}

#[tokio::test]
async fn every_write_is_refused_and_leaves_the_settings_alone() {
    let Some(database) = test_database("refused settings writes test").await else {
        return;
    };
    let db = database.db.clone();
    for (name, write) in writes() {
        // Allowed first: the write does reach the settings.
        let before = document("allow");
        store_directly(&db, before.clone()).await;
        write(db.clone()).await.unwrap_or_else(|error| match error {
            WriteError::Refused(refusal) => panic!("{name} is allowed, but: {refusal}"),
            WriteError::Other(message) => panic!("{name} failed: {message}"),
        });
        assert!(stored(&db).await != Some(before), "{name} changes nothing");

        let before = document("refuse");
        store_directly(&db, before.clone()).await;
        match write(db.clone()).await {
            Err(WriteError::Refused(SettingsWriteRefusal::Refused { reason })) => {
                assert_eq!(reason, REASON, "{name}");
            }
            other => panic!("{name} was not refused: {other:?}"),
        }
        assert!(stored(&db).await == Some(before), "{name} stored something");
    }
}

/// Switching Cloud console access off again finishes an interrupted sign-out:
/// a guard that is out of order has nothing to refuse in it.
#[tokio::test]
async fn a_write_that_changes_nothing_does_not_wait_for_the_guard() {
    let Some(database) = test_database("unchanged settings write test").await else {
        return;
    };
    let db = database.db.clone();
    let service = config_service(&db);
    let off = || service.update_cloud_features(None, None, None, Some(false));
    for answer in ["refuse", "fail"] {
        let mut before = document("allow");
        before["cloud"]["console_access_enabled"] = json!(true);
        store_directly(&db, before).await;
        off().await.expect("an allowed change");
        let mut before = stored(&db).await.expect("settings row");
        before[ANSWER] = json!(answer);
        store_directly(&db, before.clone()).await;
        off().await.expect("nothing changes");
        assert_eq!(stored(&db).await, Some(before), "{answer}");

        let on = service.update_cloud_features(None, None, None, Some(true));
        assert!(
            matches!(on.await, Err(ConfigServiceError::ChangeRefused(_))),
            "{answer}"
        );
    }
}

#[tokio::test]
async fn the_first_cluster_ca_is_checked_too() {
    let Some(database) = test_database("refused cluster CA test").await else {
        return;
    };
    let db = database.db.clone();
    let mut before = AppSettings::default().to_json();
    before[ANSWER] = json!("refuse");
    store_directly(&db, before.clone()).await;
    let refused = config_service(&db)
        .initialize_cluster_ca_material("certificate".to_string(), "key".to_string())
        .await;
    assert!(
        matches!(refused, Err(ConfigServiceError::ChangeRefused(_))),
        "{refused:?}"
    );
    assert_eq!(stored(&db).await, Some(before));
}

#[tokio::test]
async fn the_first_settings_ever_stored_are_checked_too() {
    let Some(database) = test_database("first settings write test").await else {
        return;
    };
    let db = database.db.clone();
    settings::Entity::delete_by_id(1)
        .exec(db.as_ref())
        .await
        .expect("remove the settings row");
    let first = |preview_domain: &str| AppSettings {
        preview_domain: preview_domain.to_string(),
        ..Default::default()
    };
    let service = config_service(&db);

    let refused = service.update_settings(first("refused.example.com")).await;
    assert!(
        matches!(refused, Err(ConfigServiceError::ChangeRefused(_))),
        "{refused:?}"
    );
    assert_eq!(stored(&db).await, None);

    service
        .update_settings(first("allowed.example.com"))
        .await
        .expect("an allowed first write");
    assert_eq!(
        stored(&db).await.expect("settings row")["preview_domain"],
        "allowed.example.com"
    );
}

#[tokio::test]
async fn a_guard_that_fails_or_hangs_refuses_the_write_and_frees_the_lock() {
    let Some(database) = test_database("failing settings guard test").await else {
        return;
    };
    let db = database.db.clone();
    for answer in ["fail", "hang"] {
        let before = document(answer);
        store_directly(&db, before.clone()).await;
        let result = config_service(&db)
            .set_join_token_hash(Some("changed".to_string()))
            .await;
        if answer == "hang" {
            tokio::time::resume();
        }
        let refusal = match result {
            Err(ConfigServiceError::ChangeRefused(refusal)) => refusal,
            other => panic!("{answer}: {other:?}"),
        };
        match answer {
            "fail" => assert!(matches!(refusal, SettingsWriteRefusal::CheckFailed { .. })),
            _ => assert!(matches!(
                refusal,
                SettingsWriteRefusal::CheckTimedOut { .. }
            )),
        }
        assert_eq!(stored(&db).await, Some(before), "{answer}");
        // Nothing holds the row any more: this write needs its lock.
        store_directly(&db, document("allow")).await;
    }
}

/// A change of a security setting is recorded through the transaction that
/// saves it, and that record is what tells the administrators. A change the
/// guard refuses is not recorded at all; one it allows is recorded once, with
/// the values before and after.
#[tokio::test]
async fn a_refused_change_of_a_security_setting_is_not_recorded() {
    use std::sync::Mutex;
    use temps_config::{
        GeoLicenseKeyIntent, SecuritySettingValues, SecuritySettingsRecorder,
        TrustedPrivateNetworksIntent, TrustedProxyRangesIntent,
    };

    type Recorded = Arc<Mutex<Vec<(SecuritySettingValues, SecuritySettingValues)>>>;

    let Some(database) = test_database("refused security setting test").await else {
        return;
    };
    let db = database.db.clone();
    let recorder = |recorded: &Recorded| -> SecuritySettingsRecorder {
        let recorded = recorded.clone();
        Box::new(move |previous, next, _transaction| {
            Box::pin(async move {
                recorded
                    .lock()
                    .expect("recorded changes")
                    .push((previous, next));
                Ok(())
            })
        })
    };

    for (answer, accepted) in [("refuse", false), ("allow", true)] {
        let before = document(answer);
        store_directly(&db, before.clone()).await;
        let service = config_service(&db);
        let mut changed = service.get_settings_uncached().await.expect("settings");
        assert!(!changed.require_mfa_for_admins);
        changed.require_mfa_for_admins = true;
        let recorded = Recorded::default();

        let saved = service
            .update_settings_checked(
                changed,
                GeoLicenseKeyIntent::Unchanged,
                TrustedPrivateNetworksIntent::Unchanged,
                TrustedProxyRangesIntent::Unchanged,
                None,
                Some(recorder(&recorded)),
                &temps_core::Clearance::Settled,
            )
            .await;

        let recorded = recorded.lock().expect("recorded changes").clone();
        if accepted {
            saved.expect("an allowed change");
            assert_eq!(recorded.len(), 1, "{recorded:?}");
            assert!(!recorded[0].0.require_mfa_for_admins);
            assert!(recorded[0].1.require_mfa_for_admins);
            assert_eq!(
                stored(&db).await.expect("settings row")["require_mfa_for_admins"],
                true
            );
        } else {
            assert!(
                matches!(saved, Err(ConfigServiceError::ChangeRefused(_))),
                "the guard refused it"
            );
            assert!(recorded.is_empty(), "{recorded:?}");
            assert_eq!(stored(&db).await, Some(before));
        }
    }
}

/// The time limit gives up on the guard, but PostgreSQL goes on with the
/// statement the guard has started, and the row stays locked meanwhile.
#[tokio::test]
async fn a_statement_of_the_guard_does_not_keep_the_settings_locked() {
    let Some(database) = test_database("slow settings guard test").await else {
        return;
    };
    let db = database.db.clone();
    let before = document("query");
    store_directly(&db, before.clone()).await;
    let started = std::time::Instant::now();
    let result = config_service(&db)
        .set_join_token_hash(Some("changed".to_string()))
        .await;
    assert!(
        matches!(result, Err(ConfigServiceError::ChangeRefused(_))),
        "{result:?}"
    );
    assert_eq!(stored(&db).await, Some(before));
    // This needs the row's lock.
    store_directly(&db, document("allow")).await;
    let took = started.elapsed();
    assert!(took.as_secs() < 40, "the row was locked for {took:?}");
}

#[tokio::test]
async fn the_limit_for_the_guard_ends_with_its_check() {
    let Some(database) = test_database("statement limit test").await else {
        return;
    };
    let db = database.db.clone();
    for (own, during) in [("0", "10s"), ("3s", "3s"), ("1min", "10s")] {
        store_directly(&db, json!({ ANSWER: "timeout" })).await;
        let transaction = db.begin().await.expect("begin");
        transaction
            .execute_unprepared(&format!("SET LOCAL statement_timeout = '{own}'"))
            .await
            .expect("set the limit");
        let row = settings::Entity::find_by_id(1)
            .one(&transaction)
            .await
            .expect("read the settings row");
        let proposed = json!({ ANSWER: "allow", "expected_timeout": during });
        store_settings_document(&transaction, row, proposed)
            .await
            .expect("an allowed change");
        assert_eq!(statement_timeout(&transaction).await, own);
    }
}

/// The rules of a new installation are stored with its first account. Where the
/// guard refuses them or breaks its transaction, the account still commits.
#[tokio::test]
async fn a_refused_rule_does_not_take_the_first_account_with_it() {
    let Some(database) = test_database("new installation test").await else {
        return;
    };
    let db = database.db.clone();
    for answer in ["refuse", "fail", "broken query"] {
        let before = json!({ ANSWER: answer });
        store_directly(&db, before.clone()).await;
        let transaction = db.begin().await.expect("begin");
        let account = temps_entities::users::ActiveModel {
            email: Set("first@example.test".to_string()),
            name: Set("first".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            ..Default::default()
        }
        .insert(&transaction)
        .await
        .expect("the first account");
        let stored_rules = temps_config::store_new_installation_rules(&transaction, account.id)
            .await
            .expect("a refusal is no error");
        assert!(!stored_rules, "{answer}");
        transaction.commit().await.expect("commit");
        assert_eq!(stored(&db).await, Some(before), "{answer}");
        let removed = temps_entities::users::Entity::delete_by_id(account.id)
            .exec(db.as_ref())
            .await
            .expect("remove the account");
        assert_eq!(removed.rows_affected, 1, "{answer}: the account is stored");
    }
}

/// Only PostgreSQL has the statement limit. Elsewhere the guard works without.
#[tokio::test]
async fn a_guard_works_on_a_database_without_a_statement_limit() {
    install_settings_write_guard(Arc::new(TestGuard));
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("connect to SQLite");
    let backend = db.get_database_backend();
    let table = Schema::new(backend).create_table_from_entity(settings::Entity);
    db.execute(backend.build(&table))
        .await
        .expect("create the settings table");
    for (answer, allowed) in [("allow", true), ("refuse", false)] {
        store_directly(&db, json!({ ANSWER: answer })).await;
        let transaction = db.begin().await.expect("begin");
        let row = settings::Entity::find_by_id(1)
            .one(&transaction)
            .await
            .expect("read the settings row");
        let proposed = json!({ ANSWER: "allow", "changed": true });
        let result = store_settings_document(&transaction, row, proposed).await;
        if allowed {
            result.expect("an allowed change");
        } else {
            assert!(
                matches!(
                    result,
                    Err(StoreSettingsError::Refused(
                        SettingsWriteRefusal::Refused { .. }
                    ))
                ),
                "{result:?}"
            );
        }
    }
}
