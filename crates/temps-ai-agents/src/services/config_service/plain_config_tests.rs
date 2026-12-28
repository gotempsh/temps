// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The start-up run that encrypts agent configuration saved as plain text.

use super::*;
use crate::services::legacy_encryption::start_with;
use serde_json::{json, Value};
use temps_core::EncryptionService;
use temps_test_utils::TestDatabase;

fn key(name: &str) -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new_from_password(name))
}

async fn database() -> Option<TestDatabase> {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping agent configuration encryption test: no test database");
        return None;
    }
    Some(
        TestDatabase::with_migrations()
            .await
            .expect("test database"),
    )
}

/// Two agents of one project: `(id of the first, id of the second)`.
async fn two_agents(
    db: &TestDatabase,
    first: (Option<Value>, Option<Value>),
    second: (Option<Value>, Option<Value>),
) -> (i32, i32) {
    let project = projects::ActiveModel {
        name: Set("agents".to_string()),
        slug: Set("agents".to_string()),
        repo_name: Set("agents".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set(".".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db.connection())
    .await
    .unwrap()
    .id;
    let service = AgentConfigService::new(db.connection_arc(), key("unused"));
    let mut ids = Vec::new();
    for (slug, (mcp, tools)) in [("first", first), ("second", second)] {
        let request = serde_json::from_value(json!({ "slug": slug, "name": slug })).unwrap();
        let agent = service.create_agent(project, request).await.unwrap().agent;
        project_agents::Entity::update_many()
            .col_expr(project_agents::Column::McpServersConfig, Expr::value(mcp))
            .col_expr(project_agents::Column::ToolsConfig, Expr::value(tools))
            .filter(project_agents::Column::Id.eq(agent.id))
            .exec(db.connection())
            .await
            .unwrap();
        ids.push(agent.id);
    }
    (ids[0], ids[1])
}

async fn stored(db: &TestDatabase, id: i32) -> (Option<Value>, Option<Value>) {
    let agent = project_agents::Entity::find_by_id(id)
        .one(db.connection())
        .await
        .unwrap()
        .unwrap();
    (agent.mcp_servers_config, agent.tools_config)
}

/// With another key the run changes neither what is encrypted nor what is
/// plain text; with the right one it encrypts the plain text only.
#[tokio::test]
async fn only_plain_text_is_encrypted_and_only_with_the_right_key() {
    let Some(db) = database().await else { return };
    start_with(&db.connection_arc(), &key("right")).await;
    let right = AgentConfigService::new(db.connection_arc(), key("right"));
    let seal = |service: &AgentConfigService, value: Value| {
        service
            .encrypt_agent_config(Some(value), AgentConfigField::Tools)
            .unwrap()
    };
    let wrong = AgentConfigService::new(db.connection_arc(), key("wrong"));
    let tools = json!([{ "type": "custom", "headers": { "Authorization": "one" } }]);
    let sealed = (seal(&right, json!({ "docs": {} })), None);
    let mixed = (seal(&wrong, json!({ "lost": {} })), Some(tools.clone()));
    let (first, second) = two_agents(&db, sealed.clone(), mixed.clone()).await;

    let refused = wrong.encrypt_legacy_inline_configs().await;
    assert!(
        matches!(refused, Err(AgentError::EncryptionError { .. })),
        "{refused:?}"
    );
    assert_eq!(stored(&db, first).await, sealed);
    assert_eq!(stored(&db, second).await, mixed);

    let summary = right.encrypt_legacy_inline_configs().await.unwrap();
    let expected = LegacyEncryptionSummary {
        encrypted: 1,
        unreadable: 1,
        failed: 0,
    };
    assert_eq!(summary, expected);
    assert_eq!(stored(&db, first).await, sealed);
    let (lost, now) = stored(&db, second).await;
    assert_eq!(lost, mixed.0);
    assert_ne!(now, mixed.1);
    let opened = right
        .decrypt_agent_config(now, AgentConfigField::Tools)
        .unwrap();
    assert_eq!(opened, Some(tools));
}

/// Nothing to encrypt, and nothing that opens: the console must start all the
/// same.
#[tokio::test]
async fn a_value_that_does_not_open_is_no_error() {
    let Some(db) = database().await else { return };
    let other = AgentConfigService::new(db.connection_arc(), key("other"));
    let sealed = other
        .encrypt_agent_config(Some(json!({ "docs": {} })), AgentConfigField::McpServers)
        .unwrap();
    let (first, _) = two_agents(&db, (sealed.clone(), None), (None, None)).await;
    let summary = AgentConfigService::new(db.connection_arc(), key("right"))
        .encrypt_legacy_inline_configs()
        .await
        .unwrap();
    assert_eq!((summary.encrypted, summary.unreadable), (0, 1));
    assert_eq!(stored(&db, first).await, (sealed, None));
}

/// The address of an MCP server can be the only encrypted value there is. It
/// shows that the key is wrong, and nothing is lost once the right one is back.
#[tokio::test]
async fn an_encrypted_mcp_address_tells_that_the_key_is_wrong() {
    let Some(db) = database().await else { return };
    let tools = json!([{ "type": "custom", "headers": { "Authorization": "one" } }]);
    let (agent, _) = two_agents(&db, (None, Some(tools.clone())), (None, None)).await;
    let address = key("right")
        .encrypt_string("https://mcp.example.test/rpc")
        .unwrap();
    temps_entities::project_mcp_definitions::ActiveModel {
        project_id: Set(None),
        slug: Set("docs".to_string()),
        name: Set("Docs".to_string()),
        config: Set(json!({ "url": format!("temps-encrypted-v1:{address}") })),
        ..Default::default()
    }
    .insert(db.connection())
    .await
    .unwrap();

    // More than one start with it changes nothing either.
    for _ in 0..2 {
        start_with(&db.connection_arc(), &key("wrong")).await;
        let refused = AgentConfigService::new(db.connection_arc(), key("wrong"))
            .encrypt_legacy_inline_configs()
            .await;
        assert!(
            matches!(refused, Err(AgentError::EncryptionError { .. })),
            "{refused:?}"
        );
        assert_eq!(stored(&db, agent).await, (None, Some(tools.clone())));
    }

    start_with(&db.connection_arc(), &key("right")).await;
    let summary = AgentConfigService::new(db.connection_arc(), key("right"))
        .encrypt_legacy_inline_configs()
        .await
        .unwrap();
    assert_eq!((summary.encrypted, summary.failed), (1, 0));
}
