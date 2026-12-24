// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `projects.allowed_capabilities` against a real PostgreSQL: the migration,
//! the service SQL, the CHECK constraint that refuses anything outside the
//! allow-list even for a direct write, and the down migration. And the same
//! for `projects.read_only_root_paths` and `projects.refuse_root_images`,
//! which have no constraint.

use std::sync::Arc;

use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use temps_migrations::{Migrator, MigratorTrait, SchemaManager};
use temps_projects::services::container_security::{
    ContainerSecurityError, ContainerSecurityService,
};
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
use temps_workload::{ContainerCapability, ReadOnlyRoot};

const MIGRATION: &str = "m20261122_000001_add_allowed_capabilities_to_projects";
const ROOT_MIGRATION: &str = "m20261224_000003_project_read_only_root";
const REFUSE_MIGRATION: &str = "m20261224_000020_project_refuse_root_images";

async fn column_exists(db: &DatabaseConnection, column: &str) -> Result<bool, sea_orm::DbErr> {
    Ok(db
        .query_one(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT 1 FROM information_schema.columns WHERE table_name = 'projects' \
                 AND column_name = '{column}' AND table_schema = current_schema()"
            ),
        ))
        .await?
        .is_some())
}

#[tokio::test]
async fn allowed_capabilities_migration_service_constraint_and_rollback() {
    let database = match TestDatabase::new().await {
        Ok(database) => database,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!(
                "Skipping container security database test: container runtime unavailable: {error}"
            );
            return;
        }
        Err(error) => panic!("Cannot prepare isolated container security database: {error}"),
    };
    let db = database.db.as_ref();
    // Only the columns the migration and the service touch.
    db.execute_unprepared(
        "CREATE TABLE projects (id INTEGER PRIMARY KEY, is_deleted BOOLEAN NOT NULL DEFAULT false, \
         updated_at TIMESTAMPTZ NOT NULL DEFAULT now()); \
         INSERT INTO projects (id) VALUES (6), (7); \
         INSERT INTO projects (id, is_deleted) VALUES (8, true)",
    )
    .await
    .expect("projects table");
    let named = |name: &str| {
        Migrator::migrations()
            .into_iter()
            .find(|migration| migration.name() == name)
            .expect("the migration is registered")
    };
    let migration = named(MIGRATION);
    let root_migration = named(ROOT_MIGRATION);
    let refuse_migration = named(REFUSE_MIGRATION);
    let manager = SchemaManager::new(db);
    migration.up(&manager).await.expect("migration up");
    // Idempotent: a re-run after a partial apply does not fail.
    migration.up(&manager).await.expect("migration up again");
    root_migration.up(&manager).await.expect("root up");
    root_migration.up(&manager).await.expect("root up again");
    refuse_migration.up(&manager).await.expect("refuse up");
    refuse_migration
        .up(&manager)
        .await
        .expect("refuse up again");

    let service = ContainerSecurityService::new(database.db.clone() as Arc<DatabaseConnection>);
    let existing = service.get(7).await.expect("read");
    assert!(
        existing.allowed_capabilities.is_empty(),
        "existing projects default to fully hardened"
    );
    assert_eq!(
        existing.read_only_root, None,
        "existing projects keep a writable root filesystem"
    );
    assert!(
        !existing.refuse_root_images,
        "existing projects keep deploying images that run as root"
    );

    let nbs = vec!["NET_BIND_SERVICE".to_string()];
    let change = service
        .update_allowed_capabilities(7, &nbs, &[], true)
        .await
        .expect("allow NET_BIND_SERVICE");
    assert!(change.previous.is_empty());
    assert_eq!(
        service
            .get(7)
            .await
            .expect("read back")
            .allowed_capabilities,
        vec![ContainerCapability::NetBindService]
    );

    // A stale editor cannot undo it.
    assert!(matches!(
        service
            .update_allowed_capabilities(7, &[], &[], false)
            .await,
        Err(ContainerSecurityError::Conflict { project_id: 7, .. })
    ));
    // A deleted project is not found.
    assert!(matches!(
        service.get(8).await,
        Err(ContainerSecurityError::NotFound { project_id: 8 })
    ));

    // The CHECK constraint refuses anything else, whoever writes it.
    for forbidden in ["SYS_ADMIN", "ALL", "NET_RAW"] {
        let result = db
            .execute_unprepared(&format!(
                "UPDATE projects SET allowed_capabilities = ARRAY['{forbidden}'] WHERE id = 7"
            ))
            .await;
        assert!(result.is_err(), "{forbidden} must violate the constraint");
    }
    assert_eq!(
        service
            .get(7)
            .await
            .expect("unchanged")
            .allowed_capabilities,
        vec![ContainerCapability::NetBindService]
    );

    // Removing it needs no acknowledgement.
    service
        .update_allowed_capabilities(7, &[], &nbs, false)
        .await
        .expect("back to fully hardened");
    assert!(service
        .get(7)
        .await
        .expect("read")
        .allowed_capabilities
        .is_empty());

    // Read-only with no extra folder is not the same as writable.
    let root = |paths: &[&str]| ReadOnlyRoot::parse(paths).expect("valid folders");
    let data = vec!["/data".to_string()];
    service
        .update_read_only_root(7, Some(&[]), None)
        .await
        .expect("read-only");
    assert_eq!(
        service.get(7).await.expect("read").read_only_root,
        Some(root(&[]))
    );
    assert!(matches!(
        service.update_read_only_root(7, Some(&data), None).await,
        Err(ContainerSecurityError::Conflict { project_id: 7, .. })
    ));
    service
        .update_read_only_root(7, Some(&data), Some(&[]))
        .await
        .expect("a writable folder");
    assert_eq!(
        service.get(7).await.expect("read").read_only_root,
        Some(root(&["/data"]))
    );
    service
        .update_read_only_root(7, None, Some(&data))
        .await
        .expect("writable again");
    assert_eq!(service.get(7).await.expect("read").read_only_root, None);

    // Refusing root images changes this project only, and only once.
    for (id, refuse, changes) in [
        (7, true, true),
        (7, true, false),
        (7, false, true),
        (7, true, true),
        (8, true, false),
    ] {
        assert_eq!(
            service
                .update_refuse_root_images(id, refuse)
                .await
                .expect("refuse root images"),
            changes,
            "project {id}, refuse {refuse}"
        );
    }
    assert!(service.get(7).await.expect("read").refuse_root_images);
    assert!(!service.get(6).await.expect("read").refuse_root_images);

    refuse_migration.down(&manager).await.expect("refuse down");
    root_migration.down(&manager).await.expect("root down");
    migration.down(&manager).await.expect("migration down");
    for column in [
        "allowed_capabilities",
        "read_only_root_paths",
        "refuse_root_images",
    ] {
        assert!(
            !column_exists(db, column)
                .await
                .expect("information_schema is readable"),
            "down drops {column}"
        );
    }
}
