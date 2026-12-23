// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a plugin may read is granted per platform permission and per project.
//!
//! `api_permissions` holds the platform read permissions granted to a plugin,
//! each for every project or for the listed ones:
//! `[{"permission": "vulnerability_scans:read", "project_ids": [7, 9]}]`, with
//! `null` in place of the list for every project.
//!
//! `permission_projects` has the same shape and limits a permission that is
//! already in `permissions` (`projects_read`, `api_read`, ...) to the listed
//! projects. A permission it does not name keeps reaching every project.
//!
//! Both start empty, so an existing grant keeps exactly what it had: nothing
//! widens and nothing narrows.
//!
//! `down` takes every limited permission away before it drops the limits. The
//! previous binary knows no such limit and would otherwise read every project
//! with it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE external_plugin_grants \
                 ADD COLUMN IF NOT EXISTS api_permissions JSONB NOT NULL DEFAULT '[]', \
                 ADD COLUMN IF NOT EXISTS permission_projects JSONB NOT NULL DEFAULT '[]'",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager
            .has_column("external_plugin_grants", "permission_projects")
            .await?
        {
            return Ok(());
        }
        let db = manager.get_connection();
        db.execute_unprepared(
            "UPDATE external_plugin_grants SET permissions = ARRAY( \
                 SELECT granted FROM unnest(permissions) AS granted \
                 WHERE NOT EXISTS ( \
                     SELECT 1 FROM jsonb_array_elements(permission_projects) AS limited \
                     WHERE limited->>'permission' = granted)) \
             WHERE jsonb_array_length(permission_projects) > 0",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE external_plugin_grants \
             DROP COLUMN IF EXISTS permission_projects, \
             DROP COLUMN IF EXISTS api_permissions",
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

    async fn read(db: &DatabaseConnection, actor: &str, columns: &str) -> sea_orm::QueryResult {
        db.query_one(Statement::from_string(
            sea_orm::DbBackend::Postgres,
            format!("SELECT {columns} FROM external_plugin_grants WHERE actor_id = '{actor}'"),
        ))
        .await
        .unwrap()
        .unwrap()
    }

    async fn permissions(db: &DatabaseConnection, actor: &str) -> Vec<String> {
        read(db, actor, "permissions")
            .await
            .try_get("", "permissions")
            .unwrap()
    }

    #[tokio::test]
    async fn existing_grants_keep_what_they_had_and_a_limit_never_widens_on_the_way_down() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping external plugin read permission migration: database unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        // The table as earlier migrations leave it, reduced to what this one
        // touches.
        db.execute_unprepared(
            "CREATE TABLE external_plugin_grants (
                 actor_id TEXT PRIMARY KEY,
                 permissions TEXT[] NOT NULL DEFAULT '{}'
             );
             INSERT INTO external_plugin_grants (actor_id, permissions) VALUES
                 ('untouched', ARRAY['api_read', 'projects_read']),
                 ('limited', ARRAY['api_read', 'projects_read', 'ai_generate']);",
        )
        .await
        .unwrap();

        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        // Idempotent.
        Migration.up(&manager).await.unwrap();

        for actor in ["untouched", "limited"] {
            for column in ["api_permissions", "permission_projects"] {
                let value: String = read(&db, actor, &format!("{column}::text AS value"))
                    .await
                    .try_get("", "value")
                    .unwrap();
                assert_eq!(value, "[]", "{actor} {column}");
            }
        }
        assert_eq!(
            permissions(&db, "untouched").await,
            ["api_read", "projects_read"]
        );

        db.execute_unprepared(
            r#"UPDATE external_plugin_grants
               SET api_permissions = '[{"permission": "vulnerability_scans:read", "project_ids": null}]',
                   permission_projects = '[{"permission": "projects_read", "project_ids": [7]}]'
               WHERE actor_id = 'limited'"#,
        )
        .await
        .unwrap();

        Migration.down(&manager).await.unwrap();
        // Idempotent.
        Migration.down(&manager).await.unwrap();

        assert_eq!(
            permissions(&db, "untouched").await,
            ["api_read", "projects_read"]
        );
        // `projects_read` was limited to one project, so the previous binary
        // must not find it without that limit.
        assert_eq!(
            permissions(&db, "limited").await,
            ["api_read", "ai_generate"]
        );

        // And up again on what is left.
        Migration.up(&manager).await.unwrap();
        assert_eq!(
            permissions(&db, "limited").await,
            ["api_read", "ai_generate"]
        );
    }
}
