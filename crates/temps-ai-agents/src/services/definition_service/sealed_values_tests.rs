// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What happens to stored MCP values the server's key does not open.

use super::*;
use crate::services::legacy_encryption::start_with;
use serde_json::{json, Value};
use temps_core::EncryptionService;
use temps_test_utils::TestDatabase;

fn key(name: &str) -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new_from_password(name))
}

fn sealed(key: &EncryptionService, value: &str) -> String {
    format!(
        "{ENCRYPTED_VALUE_PREFIX}{}",
        key.encrypt_string(value).unwrap()
    )
}

async fn database() -> Option<TestDatabase> {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping MCP encryption test: no test database");
        return None;
    }
    Some(
        TestDatabase::with_migrations()
            .await
            .expect("test database"),
    )
}

async fn define(db: &TestDatabase, slug: &str, config: Value) -> i32 {
    project_mcp_definitions::ActiveModel {
        project_id: Set(None),
        slug: Set(slug.to_string()),
        name: Set(slug.to_string()),
        config: Set(config),
        ..Default::default()
    }
    .insert(db.connection_arc().as_ref())
    .await
    .unwrap()
    .id
}

async fn stored(db: &TestDatabase, id: i32) -> Value {
    project_mcp_definitions::Entity::find_by_id(id)
        .one(db.connection_arc().as_ref())
        .await
        .unwrap()
        .unwrap()
        .config
}

/// A start with the wrong key file must leave every sealed value as it is, so
/// that putting the right file back opens them again.
#[tokio::test]
async fn a_start_with_the_wrong_key_changes_no_sealed_value() {
    let Some(db) = database().await else { return };
    let (right, wrong) = (key("right"), key("wrong"));
    let config = json!({
        "url": sealed(&right, "https://mcp.example.test/rpc"),
        "env": { "API_TOKEN": sealed(&right, "one") },
        "headers": { "Authorization": sealed(&right, "two") },
    });
    let id = define(&db, "docs", config.clone()).await;

    let _ = DefinitionService::new(db.connection_arc(), wrong)
        .encrypt_legacy_mcp_configs()
        .await;
    assert_eq!(stored(&db, id).await, config);

    let service = DefinitionService::new(db.connection_arc(), right);
    let _ = service.encrypt_legacy_mcp_configs().await;
    assert_eq!(stored(&db, id).await, config);
    let token = service
        .reveal_mcp_config_value(None, "docs", "env.API_TOKEN")
        .await
        .unwrap();
    assert_eq!(token, "one");
}

/// Nor is one damaged value replaced beside others that open.
#[tokio::test]
async fn a_damaged_value_stays_beside_good_ones() {
    let Some(db) = database().await else { return };
    let right = key("right");
    let mut damaged = sealed(&right, "lost");
    damaged.truncate(damaged.len() - 6);
    let config = json!({
        "command": "docs-mcp",
        "env": { "GOOD": sealed(&right, "one"), "BAD": damaged },
    });
    let id = define(&db, "docs", config.clone()).await;
    let _ = DefinitionService::new(db.connection_arc(), right)
        .encrypt_legacy_mcp_configs()
        .await;
    assert_eq!(stored(&db, id).await, config);
}

/// Plain text beside sealed values is encrypted and reads back the same. What
/// is sealed stays byte for byte, also what this key does not open and what
/// has the newer form.
#[tokio::test]
async fn only_plain_text_is_encrypted() {
    let Some(db) = database().await else { return };
    start_with(&db.connection_arc(), &key("right")).await;
    let (right, other) = (key("right"), key("other"));
    let config = json!({
        "url": "https://mcp.example.test/rpc",
        "command": "docs-mcp",
        "env": {
            "PLAIN": "one",
            "GOOD": sealed(&right, "two"),
            "OTHER_KEY": sealed(&other, "three"),
            "NEWER": format!("{ENCRYPTED_VALUE_PREFIX}tk1:k9:AAAA"),
            // Only looks like one, so somebody entered it.
            "TYPED": "tk1:k9:AAAA",
            "UNMARKED": right.encrypt_string("four").unwrap(),
        },
    });
    let id = define(&db, "docs", config.clone()).await;
    let service = DefinitionService::new(db.connection_arc(), right);
    let summary = service.encrypt_legacy_mcp_configs().await.unwrap();
    let expected = LegacyEncryptionSummary {
        encrypted: 1,
        unreadable: 3,
        failed: 0,
    };
    assert_eq!(summary, expected);

    let now = stored(&db, id).await;
    assert_eq!(now["command"], "docs-mcp");
    for name in ["GOOD", "OTHER_KEY", "NEWER", "UNMARKED"] {
        assert_eq!(now["env"][name], config["env"][name], "{name}");
    }
    for (path, value) in [
        ("url", "https://mcp.example.test/rpc"),
        ("env.PLAIN", "one"),
        ("env.GOOD", "two"),
        ("env.TYPED", "tk1:k9:AAAA"),
    ] {
        assert!(stored_value(&now, path)
            .unwrap()
            .starts_with(ENCRYPTED_VALUE_PREFIX));
        let shown = service.reveal_mcp_config_value(None, "docs", path).await;
        assert_eq!(shown.unwrap(), value);
    }

    // The next start has nothing left to encrypt, and reports the same again.
    let again = service.encrypt_legacy_mcp_configs().await.unwrap();
    assert_eq!((again.encrypted, again.unreadable), (0, 3));
    assert_eq!(stored(&db, id).await, now);
}

/// A text somebody entered can look like an encrypted value, to its whole form. It
/// is saved, encrypted by the next start if it was not, and read back the same, also
/// once data keys encrypt.
#[tokio::test]
async fn a_text_that_looks_like_an_encrypted_value_is_one_like_any_other() {
    let body = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJw==";
    let typed = json!({
        "url": "tk1:x:note",
        "env": {
            "START": "tk1:",
            "TEXT": "tk1:hello",
            "FORM": format!("tk1:zz9:{body}"),
            "OLD_FORM": body,
            "PROJECT": "pk1:abc",
        },
        "headers": { "Authorization": "tk1:p1:my own secret" },
    });
    for has_data_keys in [false, true] {
        let Some(db) = database().await else { return };
        let encryption = key("right");
        if !has_data_keys {
            // Something from before them, which a new installation does not have.
            define(
                &db,
                "before",
                json!({ "env": { "A": sealed(&encryption, "a") } }),
            )
            .await;
        }
        start_with(&db.connection_arc(), &encryption).await;
        assert_eq!(encryption.data_keys().seals_every_purpose(), has_data_keys);
        let service = DefinitionService::new(db.connection_arc(), encryption);

        let entered = service.encrypt_sensitive_config(&typed).unwrap();
        assert_eq!(service.decrypt_sensitive_config(&entered).unwrap(), typed);

        let id = define(&db, "plain", typed.clone()).await;
        let summary = service.encrypt_legacy_mcp_configs().await.unwrap();
        assert_eq!(
            (summary.encrypted, summary.unreadable, summary.failed),
            (1, 0, 0)
        );
        let now = stored(&db, id).await;
        for path in ["url", "env.FORM", "headers.Authorization"] {
            let value = stored_value(&now, path).unwrap();
            assert!(value.starts_with(ENCRYPTED_VALUE_PREFIX), "{path}: {value}");
        }
        assert_eq!(service.decrypt_sensitive_config(&now).unwrap(), typed);
    }
}

/// Plain text is readable now, and would not be any more once the right key is
/// back.
#[tokio::test]
async fn plain_text_is_not_encrypted_with_the_wrong_key() {
    let right = key("right");
    for sealed_before in [
        json!({ "env": { "A": sealed(&right, "one") } }),
        json!({ "url": sealed(&right, "https://mcp.example.test/rpc") }),
        // Not valid, and so not usable, but it still tells keys apart.
        json!({ "url": sealed(&right, "https://mcp.example.test/rpc"), "env": [] }),
    ] {
        wrong_key_beside(sealed_before).await;
    }
}

/// The recorded key is the only sign of the right one, and an administrator
/// starts the server with another file in spite of it
/// (`--start-with-unopened-data-keys`).
#[tokio::test]
async fn plain_text_is_not_encrypted_with_another_key_than_the_recorded_one() {
    let Some(db) = database().await else { return };
    start_with(&db.connection_arc(), &key("right")).await;
    let plain = json!({ "env": { "A": "two" } });
    let id = define(&db, "plain", plain.clone()).await;

    for _ in 0..2 {
        start_with(&db.connection_arc(), &key("wrong")).await;
        let refused = DefinitionService::new(db.connection_arc(), key("wrong"))
            .encrypt_legacy_mcp_configs()
            .await;
        assert!(
            matches!(refused, Err(AgentError::EncryptionError { .. })),
            "{refused:?}"
        );
        assert_eq!(stored(&db, id).await, plain);
    }

    start_with(&db.connection_arc(), &key("right")).await;
    let summary = DefinitionService::new(db.connection_arc(), key("right"))
        .encrypt_legacy_mcp_configs()
        .await
        .unwrap();
    assert_eq!((summary.encrypted, summary.unreadable), (1, 0));
}

async fn wrong_key_beside(sealed_before: Value) {
    let Some(db) = database().await else { return };
    let right = key("right");
    let plain = json!({ "env": { "A": "two" } });
    define(&db, "sealed", sealed_before).await;
    let id = define(&db, "plain", plain.clone()).await;

    start_with(&db.connection_arc(), &key("wrong")).await;
    let refused = DefinitionService::new(db.connection_arc(), key("wrong"))
        .encrypt_legacy_mcp_configs()
        .await;
    assert!(
        matches!(refused, Err(AgentError::EncryptionError { .. })),
        "{refused:?}"
    );
    assert_eq!(stored(&db, id).await, plain);

    start_with(&db.connection_arc(), &right).await;
    let summary = DefinitionService::new(db.connection_arc(), right)
        .encrypt_legacy_mcp_configs()
        .await
        .unwrap();
    assert_eq!((summary.encrypted, summary.unreadable), (1, 0));
}

/// The wrong key opens the outer layer of what an earlier release encrypted
/// twice with it, and what that start found as plain text. That does not make
/// it the right key while the value of the other one is still there.
#[tokio::test]
async fn a_value_encrypted_twice_does_not_vouch_for_the_key() {
    for path in ["url", "env"] {
        let Some(db) = database().await else { return };
        let (right, wrong) = (key("right"), key("wrong"));
        let twice = sealed(&wrong, &sealed(&right, "one"));
        let twice = match path {
            "url" => json!({ "url": twice }),
            _ => json!({ "env": { "A": twice } }),
        };
        define(&db, "twice", twice).await;
        let then_plain = json!({ "env": { "A": sealed(&wrong, "two") } });
        define(&db, "then-plain", then_plain).await;
        let plain = json!({ "env": { "A": "three" } });
        let id = define(&db, "plain", plain.clone()).await;

        start_with(&db.connection_arc(), &wrong).await;
        let service = DefinitionService::new(db.connection_arc(), wrong.clone());
        let refused = service.encrypt_legacy_mcp_configs().await;
        assert!(
            matches!(refused, Err(AgentError::EncryptionError { .. })),
            "{path}: {refused:?}"
        );
        assert_eq!(stored(&db, id).await, plain);

        // Without the value nothing shows any more that there was another key, and
        // still only a person decides that the installation goes on with this one.
        service.delete_global_mcp("twice").await.unwrap();
        start_with(&db.connection_arc(), &wrong).await;
        assert!(service.encrypt_legacy_mcp_configs().await.is_err());
        let provider = std::sync::Arc::new(wrong.local_key_provider());
        let keys =
            temps_config::data_keys::DataKeys::new(db.connection_arc(), wrong.clone(), provider);
        keys.keep_key(&keys.own_key(), |_, _| Box::pin(async { Ok(()) }))
            .await
            .unwrap();
        let summary = service.encrypt_legacy_mcp_configs().await.unwrap();
        assert_eq!((summary.encrypted, summary.unreadable), (1, 0), "{path}");
    }
}

/// With the wrong key, a value entered beside one that is kept would leave a
/// definition no key opens as a whole.
#[tokio::test]
async fn a_save_with_the_wrong_key_does_not_mix_keys() {
    let Some(db) = database().await else { return };
    let right = key("right");
    let config = json!({ "env": { "A": sealed(&right, "one"), "B": sealed(&right, "two") } });
    let id = define(&db, "docs", config.clone()).await;
    let service = DefinitionService::new(db.connection_arc(), key("wrong"));
    let save = |name: Option<String>, config: Value| {
        service.update_global_mcp(
            "docs",
            UpdateMcpDefinitionRequest {
                name,
                description: None,
                config: Some(config),
            },
        )
    };
    let refused = save(None, json!({ "env": { "A": "***", "B": "new" } })).await;
    let Err(AgentError::StoredValueUnreadable { message }) = refused else {
        panic!("{refused:?}")
    };
    assert!(message.contains("'env.A'"), "{message}");
    assert_eq!(stored(&db, id).await, config);

    // Nothing new to encrypt, or nothing kept: neither mixes keys.
    let kept = json!({ "env": { "A": "***", "B": "***" } });
    save(Some("Docs".to_string()), kept).await.unwrap();
    assert_eq!(stored(&db, id).await, config);
    save(None, json!({ "env": { "A": "again", "B": "new" } }))
        .await
        .unwrap();
    let value = service.reveal_mcp_config_value(None, "docs", "env.A").await;
    assert_eq!(value.unwrap(), "again");
}

/// A definition from before the encryption, saved while the key is not known to
/// be the right one: what was kept can still be read once the right key is back.
#[tokio::test]
async fn a_kept_plain_value_is_not_encrypted_by_a_save_with_the_wrong_key() {
    let Some(db) = database().await else { return };
    let right = key("right");
    define(
        &db,
        "sealed",
        json!({ "env": { "A": sealed(&right, "one") } }),
    )
    .await;
    let id = define(
        &db,
        "docs",
        json!({ "url": "https://mcp.example.test/rpc", "env": { "A": "one", "B": "two" } }),
    )
    .await;
    start_with(&db.connection_arc(), &key("wrong")).await;
    let save = |service: DefinitionService, config: Value| async move {
        service
            .update_global_mcp(
                "docs",
                UpdateMcpDefinitionRequest {
                    name: None,
                    description: None,
                    config: Some(config),
                },
            )
            .await
            .unwrap();
    };
    let edit = json!({ "url": "***", "env": { "A": "***", "B": "new" } });
    save(
        DefinitionService::new(db.connection_arc(), key("wrong")),
        edit,
    )
    .await;
    let after = stored(&db, id).await;
    assert_eq!(after["url"], "https://mcp.example.test/rpc");
    assert_eq!(after["env"]["A"], "one");
    let entered = after["env"]["B"].as_str().unwrap();
    assert!(entered.starts_with("temps-encrypted-v1:"), "{entered}");

    // With the right key a save encrypts what it keeps as well.
    start_with(&db.connection_arc(), &right).await;
    let edit = json!({ "url": "***", "env": { "A": "***", "B": "again" } });
    save(DefinitionService::new(db.connection_arc(), right), edit).await;
    let after = stored(&db, id).await;
    for value in [&after["url"], &after["env"]["A"], &after["env"]["B"]] {
        assert!(value.as_str().unwrap().starts_with("temps-encrypted-v1:"));
    }
}

/// The run waits for an edit under way and encrypts what that edit stored.
#[tokio::test]
async fn an_edit_made_meanwhile_wins() {
    let Some(db) = database().await else { return };
    start_with(&db.connection_arc(), &key("right")).await;
    let id = define(&db, "docs", json!({ "env": { "A": "old" } })).await;
    let service = DefinitionService::new(db.connection_arc(), key("right"));

    let edit = legacy_encryption::begin(db.connection_arc().as_ref())
        .await
        .unwrap();
    project_mcp_definitions::Entity::update_many()
        .col_expr(
            project_mcp_definitions::Column::Config,
            Expr::value(json!({ "env": { "A": "new" } })),
        )
        .filter(project_mcp_definitions::Column::Id.eq(id))
        .exec(&edit)
        .await
        .unwrap();
    let (summary, ()) = tokio::join!(service.encrypt_legacy_mcp_configs(), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        edit.commit().await.unwrap();
    });
    assert_eq!(summary.unwrap().encrypted, 1);
    let value = service
        .reveal_mcp_config_value(None, "docs", "env.A")
        .await
        .unwrap();
    assert_eq!(value, "new");
}

/// One definition that cannot be read does not take the others with it, and
/// its encrypted value is never handed to a run.
#[tokio::test]
async fn a_run_goes_on_without_an_unreadable_server() {
    let Some(db) = database().await else { return };
    let (right, other) = (key("right"), key("other"));
    define(
        &db,
        "good",
        json!({ "env": { "A": sealed(&right, "one") } }),
    )
    .await;
    define(&db, "bad", json!({ "env": { "A": sealed(&other, "two") } })).await;
    // What an earlier release made of a value when it started with another key.
    let twice = sealed(&right, &sealed(&other, "three"));
    define(&db, "twice", json!({ "headers": { "A": twice } })).await;
    let unmarked = right.encrypt_string("four").unwrap();
    define(&db, "unmarked", json!({ "url": unmarked })).await;
    define(&db, "malformed", json!({ "env": ["A"] })).await;

    let service = DefinitionService::new(db.connection_arc(), right);
    let slugs = ["good", "bad", "twice", "unmarked", "malformed"].map(String::from);
    let mcps = service.get_all_available_mcps(1, &slugs).await.unwrap();
    assert_eq!(mcps.ready.len(), 1);
    assert_eq!(mcps.ready[0].config["env"]["A"], "one");
    let reason = |slug: &str| {
        let found = mcps.unavailable.iter().find(|mcp| mcp.slug == slug);
        found.expect(slug).reason.clone()
    };
    assert!(reason("bad").contains("'env.A' does not open"));
    assert!(reason("twice").contains("'headers.A' was encrypted a second time"));
    assert!(reason("unmarked").contains("'url' is encrypted"));
    reason("malformed");
    for unavailable in &mcps.unavailable {
        assert!(!unavailable.reason.contains(ENCRYPTED_VALUE_PREFIX));
        assert!(!unavailable.reason.contains(&unmarked));
    }

    // All are still listed, and none shows an encrypted value.
    let listed = service.list_global_mcps().await.unwrap();
    assert_eq!(listed.len(), 5);
    for definition in listed {
        let shown = definition.config.to_string();
        assert!(!shown.contains(ENCRYPTED_VALUE_PREFIX), "{shown}");
        assert!(!shown.contains(&unmarked), "{shown}");
    }
    let revealed = service.reveal_mcp_config_value(None, "bad", "env.A").await;
    assert!(
        matches!(revealed, Err(AgentError::StoredValueUnreadable { .. })),
        "{revealed:?}"
    );
}

/// The way out of a lost key: enter the value again, or delete the definition.
/// Until then a save that does not touch the value keeps it as it is.
#[tokio::test]
async fn an_unreadable_value_can_be_kept_replaced_or_deleted() {
    let Some(db) = database().await else { return };
    start_with(&db.connection_arc(), &key("right")).await;
    let (right, other) = (key("right"), key("other"));
    let lost = sealed(&other, "lost");
    let id = define(&db, "docs", json!({ "env": { "A": lost, "B": "old" } })).await;
    // The key is the right one, and only the one value is lost.
    define(&db, "good", json!({ "url": sealed(&right, "one") })).await;
    let service = DefinitionService::new(db.connection_arc(), right);
    let save = |config: Value| {
        service.update_global_mcp(
            "docs",
            UpdateMcpDefinitionRequest {
                name: Some("Docs".to_string()),
                description: None,
                config: Some(config),
            },
        )
    };

    save(json!({ "env": { "A": "***", "B": "new" } }))
        .await
        .unwrap();
    assert_eq!(stored(&db, id).await["env"]["A"], lost);
    let unmarked = key("right").encrypt_string("typed").unwrap();
    for typed in [lost.clone(), unmarked] {
        let refused = save(json!({ "env": { "A": "***", "B": typed } })).await;
        assert!(
            matches!(refused, Err(AgentError::Validation { .. })),
            "{refused:?}"
        );
    }

    save(json!({ "env": { "A": "again", "B": "***" } }))
        .await
        .unwrap();
    for (path, value) in [("env.A", "again"), ("env.B", "new")] {
        let shown = service.reveal_mcp_config_value(None, "docs", path).await;
        assert_eq!(shown.unwrap(), value);
    }

    define(&db, "gone", json!({ "env": { "A": lost } })).await;
    service.delete_global_mcp("gone").await.unwrap();
}

/// A project's definition is meant where a global one has the same slug, and
/// the global one does not stand in for it when it cannot be read.
#[tokio::test]
async fn a_global_server_never_replaces_the_projects_unreadable_one() {
    let Some(db) = database().await else { return };
    let (right, other) = (key("right"), key("other"));
    db.execute_sql(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, \
         preset, created_at, updated_at) \
         VALUES (9001, 'p', 'p', 'p', 'owner', '.', 'main', 'nextjs', now(), now())",
    )
    .await
    .unwrap();
    let mine = define(
        &db,
        "docs",
        json!({ "env": { "A": sealed(&right, "mine") } }),
    )
    .await;
    project_mcp_definitions::Entity::update_many()
        .col_expr(
            project_mcp_definitions::Column::ProjectId,
            Expr::value(9001),
        )
        .filter(project_mcp_definitions::Column::Id.eq(mine))
        .exec(db.connection())
        .await
        .unwrap();
    define(
        &db,
        "docs",
        json!({ "env": { "A": sealed(&right, "shared") } }),
    )
    .await;
    let slugs = ["docs".to_string()];
    let service = DefinitionService::new(db.connection_arc(), right);
    let mcps = service.get_all_available_mcps(9001, &slugs).await.unwrap();
    assert_eq!(mcps.ready.len(), 1);
    assert_eq!(mcps.ready[0].config["env"]["A"], "mine");

    project_mcp_definitions::Entity::update_many()
        .col_expr(
            project_mcp_definitions::Column::Config,
            Expr::value(json!({ "env": { "A": sealed(&other, "lost") } })),
        )
        .filter(project_mcp_definitions::Column::Id.eq(mine))
        .exec(db.connection())
        .await
        .unwrap();
    let mcps = service.get_all_available_mcps(9001, &slugs).await.unwrap();
    assert!(mcps.ready.is_empty());
    assert_eq!(mcps.unavailable.len(), 1);
}

/// A save that keeps a value waits for an edit under way and keeps what that
/// edit stored, not the unreadable value it replaced.
#[tokio::test]
async fn a_save_keeps_the_value_stored_now() {
    let Some(db) = database().await else { return };
    start_with(&db.connection_arc(), &key("right")).await;
    let (right, other) = (key("right"), key("other"));
    let id = define(
        &db,
        "docs",
        json!({ "env": { "A": sealed(&other, "lost") } }),
    )
    .await;
    let repaired = json!({ "env": { "A": sealed(&right, "repaired") } });
    let service = DefinitionService::new(db.connection_arc(), right);
    let edit = legacy_encryption::begin(db.connection_arc().as_ref())
        .await
        .unwrap();
    project_mcp_definitions::Entity::update_many()
        .col_expr(
            project_mcp_definitions::Column::Config,
            Expr::value(repaired),
        )
        .filter(project_mcp_definitions::Column::Id.eq(id))
        .exec(&edit)
        .await
        .unwrap();
    let save = service.update_global_mcp(
        "docs",
        UpdateMcpDefinitionRequest {
            name: None,
            description: None,
            config: Some(json!({ "env": { "A": "***", "B": "new" } })),
        },
    );
    let (saved, ()) = tokio::join!(save, async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        edit.commit().await.unwrap();
    });
    saved.unwrap();
    for (path, value) in [("env.A", "repaired"), ("env.B", "new")] {
        let shown = service.reveal_mcp_config_value(None, "docs", path).await;
        assert_eq!(shown.unwrap(), value);
    }
}
