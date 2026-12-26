// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What happens to stored MCP values the server's key does not open.

use super::*;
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
    if !temps_test_utils::docker_available().await {
        eprintln!("Skipping MCP encryption test: Docker unavailable");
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
