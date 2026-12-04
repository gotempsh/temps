// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Real-PostgreSQL coverage for durable external-plugin actors and grants.

use std::sync::Arc;

use sea_orm::ConnectionTrait;
use temps_external_plugins::grants::{
    GrantError, PluginGrantConfig, PluginGrantService, PluginPermissionScope,
};
use temps_plugin_protocol::channel::PluginHostPermission;
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

async fn boot_database() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping plugin grants integration test: {error}");
            None
        }
        Err(error) => panic!("failed to prepare plugin grants integration database: {error}"),
    }
}

fn configured_grants() -> PluginGrantConfig {
    PluginGrantConfig {
        permissions: vec![
            PluginHostPermission::AiGenerate,
            PluginHostPermission::ProjectsRead,
        ],
        ai_daily_call_limit: 3,
        ai_max_output_tokens: 2_048,
        ..Default::default()
    }
}

#[tokio::test]
async fn test_ensure_actor_new_plugin_persists_default_deny_grants() {
    // Arrange
    let Some(database) = boot_database().await else {
        return;
    };
    let db = database.connection_arc();
    let service = PluginGrantService::new(db.clone());

    // Act
    let created = service
        .ensure_actor(
            "default-deny-plugin",
            "sha256:first",
            "repository:trusted/default-deny",
        )
        .await
        .expect("create plugin actor");
    let reloaded = PluginGrantService::new(db)
        .get("default-deny-plugin")
        .await
        .expect("reload plugin grants from PostgreSQL");

    // Assert
    assert_eq!(reloaded.actor.id, created.actor.id);
    assert!(reloaded.actor.active);
    assert!(reloaded.config.permissions.is_empty());
    assert_eq!(
        reloaded.config.ai_daily_call_limit,
        PluginGrantConfig::default().ai_daily_call_limit
    );
    assert_eq!(
        reloaded.config.ai_max_output_tokens,
        PluginGrantConfig::default().ai_max_output_tokens
    );
    assert!(
        !service
            .consume_ai_call(&created, 1)
            .await
            .expect("default-deny actor quota check"),
        "an actor without ai_generate must not consume AI quota"
    );
}

#[tokio::test]
async fn test_update_existing_actor_persists_grants_and_revoke_denies_access() {
    // Arrange
    let Some(database) = boot_database().await else {
        return;
    };
    let db = database.connection_arc();
    let service = PluginGrantService::new(db.clone());
    let actor = service
        .ensure_actor(
            "updated-plugin",
            "sha256:first",
            "repository:trusted/updated",
        )
        .await
        .expect("create plugin actor");
    let config = configured_grants();

    // Act
    let updated = service
        .update("updated-plugin", config.clone())
        .await
        .expect("persist plugin grants");
    let reloaded = PluginGrantService::new(db)
        .get("updated-plugin")
        .await
        .expect("reload persisted grants");

    // Assert
    assert_eq!(updated.actor.id, actor.actor.id);
    assert_eq!(reloaded.config.permissions, config.permissions);
    assert_eq!(reloaded.config.ai_daily_call_limit, 3);
    assert_eq!(reloaded.config.ai_max_output_tokens, 2_048);

    service
        .revoke_actor("updated-plugin")
        .await
        .expect("revoke plugin actor");
    assert!(matches!(
        service.get("updated-plugin").await,
        Err(GrantError::NotFound { plugin_name }) if plugin_name == "updated-plugin"
    ));
    assert!(
        !service
            .consume_ai_call(&updated, 1)
            .await
            .expect("revoked actor quota check"),
        "a revoked actor must not consume AI quota"
    );
}

#[tokio::test]
async fn test_ensure_actor_authenticated_same_source_upgrade_preserves_identity_and_grants() {
    // Arrange
    let Some(database) = boot_database().await else {
        return;
    };
    let service = PluginGrantService::new(database.connection_arc());
    let original = service
        .ensure_actor(
            "upgraded-plugin",
            "sha256:old",
            "repository:trusted/upgraded",
        )
        .await
        .expect("create original actor");
    service
        .update("upgraded-plugin", configured_grants())
        .await
        .expect("grant original actor");

    // Act
    let upgraded = service
        .ensure_actor(
            "upgraded-plugin",
            "sha256:new",
            "repository:trusted/upgraded",
        )
        .await
        .expect("replace authenticated plugin source");

    // Assert
    assert_eq!(upgraded.actor.id, original.actor.id);
    assert_eq!(upgraded.config.permissions, configured_grants().permissions);
    assert_eq!(upgraded.config.ai_daily_call_limit, 3);
    assert_eq!(upgraded.config.ai_max_output_tokens, 2_048);
}

#[tokio::test]
async fn test_ensure_actor_different_source_rotates_identity_clears_grants_and_denies_old_actor() {
    // Arrange
    let Some(database) = boot_database().await else {
        return;
    };
    let service = PluginGrantService::new(database.connection_arc());
    let old_actor = service
        .ensure_actor(
            "replaced-plugin",
            "sha256:trusted",
            "repository:trusted/plugin",
        )
        .await
        .expect("create trusted actor");
    let old_grants = service
        .update("replaced-plugin", configured_grants())
        .await
        .expect("grant trusted actor");

    // Act
    let replacement = service
        .ensure_actor(
            "replaced-plugin",
            "sha256:unrelated",
            "repository:unrelated/plugin",
        )
        .await
        .expect("bind unrelated replacement with default-deny authority");

    // Assert
    assert_ne!(replacement.actor.id, old_actor.actor.id);
    assert!(replacement.config.permissions.is_empty());
    assert_eq!(
        replacement.config.ai_daily_call_limit,
        PluginGrantConfig::default().ai_daily_call_limit
    );
    assert_eq!(
        replacement.config.ai_max_output_tokens,
        PluginGrantConfig::default().ai_max_output_tokens
    );
    assert!(
        !service
            .consume_ai_call(&old_grants, 1)
            .await
            .expect("stale actor quota check"),
        "the replaced actor ID must not redeem its stale AI grant snapshot"
    );
}

#[tokio::test]
async fn test_ensure_actor_revoked_reinstall_rotates_identity_and_clears_grants() {
    // Arrange
    let Some(database) = boot_database().await else {
        return;
    };
    let service = PluginGrantService::new(database.connection_arc());
    let original = service
        .ensure_actor(
            "reinstalled-plugin",
            "sha256:first",
            "repository:trusted/reinstalled",
        )
        .await
        .expect("create original actor");
    service
        .update("reinstalled-plugin", configured_grants())
        .await
        .expect("grant original actor");
    service
        .revoke_actor("reinstalled-plugin")
        .await
        .expect("revoke original actor");

    // Act
    let reinstalled = service
        .ensure_actor(
            "reinstalled-plugin",
            "sha256:first",
            "repository:trusted/reinstalled",
        )
        .await
        .expect("reinstall plugin");

    // Assert
    assert_ne!(reinstalled.actor.id, original.actor.id);
    assert!(reinstalled.actor.active);
    assert!(reinstalled.config.permissions.is_empty());
    assert_eq!(
        reinstalled.config.ai_daily_call_limit,
        PluginGrantConfig::default().ai_daily_call_limit
    );
    assert_eq!(
        reinstalled.config.ai_max_output_tokens,
        PluginGrantConfig::default().ai_max_output_tokens
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_consume_ai_call_concurrent_requests_allow_exact_daily_limit() {
    // Arrange
    let Some(database) = boot_database().await else {
        return;
    };
    let service = PluginGrantService::new(database.connection_arc());
    service
        .ensure_actor("quota-plugin", "sha256:quota", "repository:trusted/quota")
        .await
        .expect("create quota actor");
    let grants = Arc::new(
        service
            .update("quota-plugin", configured_grants())
            .await
            .expect("configure quota actor"),
    );

    // Act
    let mut requests = Vec::new();
    for _ in 0..24 {
        let service = service.clone();
        let grants = grants.clone();
        requests.push(tokio::spawn(async move {
            service.consume_ai_call(grants.as_ref(), 1).await
        }));
    }
    let mut allowed = 0;
    for request in requests {
        if request
            .await
            .expect("quota task must not panic")
            .expect("quota database operation")
        {
            allowed += 1;
        }
    }

    // Assert
    assert_eq!(allowed, 3, "concurrent requests must not overspend quota");
    assert!(!service
        .consume_ai_call(grants.as_ref(), 1)
        .await
        .expect("exhausted quota check"));
}

#[tokio::test]
async fn test_actor_migration_rolls_back_populated_tables_and_reapplies() {
    use sea_orm::EntityTrait;
    use temps_entities::external_plugin_actors;
    use temps_migrations::{MigrationTrait, Migrator, MigratorTrait, SchemaManager};

    const CONSENT: &str = "m20261108_000001_external_plugin_ai_tools";

    // Exercise rollback at the schema version under test. Later migrations
    // legitimately refer to the actor tables and must keep their foreign keys.
    struct ActorConsentSchema;
    impl MigratorTrait for ActorConsentSchema {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            let mut history = Migrator::migrations();
            let consent = history
                .iter()
                .position(|migration| migration.name() == CONSENT)
                .expect("AI consent migration must be registered");
            history.truncate(consent + 1);
            history
        }
    }
    let database = match TestDatabase::with_custom_migrations::<ActorConsentSchema>().await {
        Ok(database) => database,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping actor migration rollback: {error}");
            return;
        }
        Err(error) => panic!("historical actor migration database: {error}"),
    };
    let db = database.connection_arc();
    let manager = SchemaManager::new(db.as_ref());
    // The grant service reads every current column, so the plugin migrations
    // after the consent schema are applied before it is used, rolled back in
    // reverse with the tables they extend, and applied again at the end.
    let later = || {
        let mut later = Migrator::migrations()
            .into_iter()
            .filter(|migration| {
                migration.name().contains("external_plugin_")
                    && migration.name() >= "m20261127_000002_external_plugin_isolation"
            })
            .collect::<Vec<_>>();
        later.sort_by(|a, b| a.name().cmp(b.name()));
        assert!(
            later.len() >= 4,
            "the later plugin migrations are registered"
        );
        later
    };
    for migration in later() {
        let name = migration.name().to_string();
        migration
            .up(&manager)
            .await
            .unwrap_or_else(|error| panic!("apply {name} after the consent schema: {error}"));
    }
    let service = PluginGrantService::new(db.clone());
    service
        .ensure_actor(
            "rollback-plugin",
            "sha256:rollback",
            "repository:test/rollback",
        )
        .await
        .expect("create actor before rollback");
    let grants = service
        .update("rollback-plugin", configured_grants())
        .await
        .expect("populate grants before rollback");
    assert!(service
        .consume_ai_call(&grants, 1)
        .await
        .expect("populate usage"));
    let migration = Migrator::migrations()
        .into_iter()
        .find(|migration| migration.name() == "m20260916_000001_external_plugin_actors")
        .expect("actor migration must be registered");
    let consent_migration = Migrator::migrations()
        .into_iter()
        .find(|migration| migration.name() == CONSENT)
        .expect("AI consent migration must be registered");
    // Roll back dependent columns before dropping their owning table.
    for migration in later().into_iter().rev() {
        let name = migration.name().to_string();
        migration
            .down(&manager)
            .await
            .unwrap_or_else(|error| panic!("roll back {name} on populated tables: {error}"));
    }
    consent_migration
        .down(&manager)
        .await
        .expect("rollback AI consent before actor tables");
    migration
        .down(&manager)
        .await
        .expect("rollback populated actor migration");
    for table in [
        "external_plugin_actors",
        "external_plugin_grants",
        "external_plugin_ai_usage",
    ] {
        assert!(
            !manager
                .has_table(table)
                .await
                .expect("inspect rolled-back table"),
            "{table} remains after rollback"
        );
    }
    assert!(manager
        .has_table("users")
        .await
        .expect("inspect unrelated table"));
    migration
        .up(&manager)
        .await
        .expect("reapply actor migration");
    consent_migration
        .up(&manager)
        .await
        .expect("reapply AI consent before using the current actor service");
    for migration in later() {
        let name = migration.name().to_string();
        migration
            .up(&manager)
            .await
            .unwrap_or_else(|error| panic!("reapply {name}: {error}"));
    }
    let recreated = service
        .ensure_actor(
            "rollback-plugin",
            "sha256:rollback",
            "repository:test/rollback",
        )
        .await
        .expect("create actor after migration reapplication");
    assert_ne!(recreated.actor.id, grants.actor.id);
    let recreated_id =
        uuid::Uuid::parse_str(&recreated.actor.id).expect("recreated actor has a valid UUID");
    let persisted = external_plugin_actors::Entity::find_by_id(recreated_id)
        .one(db.as_ref())
        .await
        .expect("read recreated actor consent")
        .expect("recreated actor is persisted");
    assert!(!persisted.ai_tools_enabled);
    assert!(recreated.config.permissions.is_empty());
    eprintln!("Actor migration: populated up -> down (all three tables absent, users preserved) -> up passed");
}

fn scope(permission: &str, project_ids: Option<Vec<i32>>) -> PluginPermissionScope {
    PluginPermissionScope {
        permission: permission.into(),
        project_ids,
    }
}

#[tokio::test]
async fn test_update_permission_scopes_persist_are_edited_and_survive_a_client_without_them() {
    let Some(database) = boot_database().await else {
        return;
    };
    let db = database.connection_arc();
    for id in [101, 102] {
        db.execute_unprepared(&format!(
            "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, \
             preset, created_at, updated_at) \
             VALUES ({id}, 'demo-{id}', 'demo-{id}', 'demo', 'example', '.', 'main', 'static', \
             NOW(), NOW())"
        ))
        .await
        .expect("project");
    }
    let service = PluginGrantService::new(db.clone());
    service
        .ensure_actor("scoped-plugin", "sha256:first", "service:scoped")
        .await
        .expect("create plugin actor");
    let fresh = service.get("scoped-plugin").await.expect("grants").config;
    assert_eq!(fresh.api_permissions, Some(vec![]), "nothing by default");
    assert_eq!(fresh.permission_projects, Some(vec![]));

    let save = |api_permissions, permission_projects| {
        let service = service.clone();
        async move {
            service
                .update(
                    "scoped-plugin",
                    PluginGrantConfig {
                        api_permissions,
                        permission_projects,
                        ..configured_grants()
                    },
                )
                .await
        }
    };
    // Different projects for different permissions.
    let api = vec![
        scope("vulnerability_scans:read", Some(vec![101])),
        scope("emails:read", Some(vec![102])),
        scope("domains:read", None),
    ];
    let limits = vec![scope("projects_read", Some(vec![101]))];
    save(Some(api.clone()), Some(limits.clone()))
        .await
        .expect("save scopes");

    // A client that predates scopes sends neither list: both stay.
    save(None, None).await.expect("save without scopes");
    let kept = service.get("scoped-plugin").await.expect("grants").config;
    assert_eq!(kept.api_permissions, Some(api.clone()));
    assert_eq!(kept.permission_projects, Some(limits));

    // Edited, then taken away.
    let edited = vec![scope("vulnerability_scans:read", Some(vec![101, 102]))];
    save(Some(edited.clone()), Some(vec![]))
        .await
        .expect("edit scopes");
    let after = service.get("scoped-plugin").await.expect("grants").config;
    assert_eq!(after.api_permissions, Some(edited.clone()));
    assert_eq!(after.permission_projects, Some(vec![]));

    for (what, api_permissions, permission_projects) in [
        (
            "a permission no plugin may hold",
            Some(vec![scope("api_keys:read", None)]),
            None,
        ),
        (
            "a permission to change",
            Some(vec![scope("projects:write", None)]),
            None,
        ),
        (
            "a permission that does not exist",
            Some(vec![scope("weather:read", None)]),
            None,
        ),
        (
            "a whole-installation permission limited to a project",
            Some(vec![scope("settings:read", Some(vec![101]))]),
            None,
        ),
        (
            "no projects",
            Some(vec![scope("emails:read", Some(vec![]))]),
            None,
        ),
        (
            "a project that does not exist",
            Some(vec![scope("emails:read", Some(vec![999_999]))]),
            None,
        ),
        (
            "the same project twice",
            Some(vec![scope("emails:read", Some(vec![101, 101]))]),
            None,
        ),
        (
            "the same permission twice",
            Some(vec![
                scope("emails:read", None),
                scope("emails:read", Some(vec![101])),
            ]),
            None,
        ),
        (
            "a limit on a permission that has none",
            None,
            Some(vec![scope("ai_generate", Some(vec![101]))]),
        ),
        (
            "a limit that lists no projects",
            None,
            Some(vec![scope("projects_read", None)]),
        ),
    ] {
        assert!(
            matches!(
                save(api_permissions, permission_projects).await,
                Err(GrantError::Invalid { .. })
            ),
            "{what} is refused"
        );
    }
    assert_eq!(
        service
            .get("scoped-plugin")
            .await
            .expect("grants")
            .config
            .api_permissions,
        Some(edited),
        "a refused change changes nothing"
    );
}

#[tokio::test]
async fn test_a_save_decided_on_grants_changed_since_is_refused() {
    let Some(database) = boot_database().await else {
        return;
    };
    let service = PluginGrantService::new(database.connection_arc());
    let actor = service
        .ensure_actor("contested-plugin", "sha256:first", "service:contested")
        .await
        .expect("create plugin actor");
    let read = service.get("contested-plugin").await.expect("grants");

    // Two administrators read the same grants. The first saves.
    let first = service
        .update_for_actor(
            "contested-plugin",
            &actor.actor.id,
            configured_grants(),
            Some(&read.revision),
        )
        .await
        .expect("a save on the current grants");
    assert_ne!(first.revision, read.revision, "a change moves the revision");

    // The second decided on what the first has replaced, and is refused
    // rather than taking the first one's change back.
    let stale = service
        .update_for_actor(
            "contested-plugin",
            &actor.actor.id,
            PluginGrantConfig::default(),
            Some(&read.revision),
        )
        .await;
    assert!(
        matches!(&stale, Err(GrantError::Stale { plugin_name }) if plugin_name == "contested-plugin"),
        "{stale:?}"
    );
    let kept = service.get("contested-plugin").await.expect("grants");
    assert_eq!(kept.config.permissions, configured_grants().permissions);
    assert_eq!(kept.revision, first.revision);

    // Saving what is already granted changes nothing, revision included.
    let same = service
        .update_for_actor(
            "contested-plugin",
            &actor.actor.id,
            configured_grants(),
            Some(&first.revision),
        )
        .await
        .expect("a save on the current grants");
    assert_eq!(same.revision, first.revision);

    // Without a revision, a save replaces whatever is granted, as before.
    let replaced = service
        .update_for_actor(
            "contested-plugin",
            &actor.actor.id,
            PluginGrantConfig::default(),
            None,
        )
        .await
        .expect("a save without a revision");
    assert!(replaced.config.permissions.is_empty());
}
