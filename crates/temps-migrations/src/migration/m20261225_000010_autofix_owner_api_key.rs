// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The API key an autofix owner acted through.
//!
//! Autofix works with no request behind it, as whoever asked for it. When they
//! asked through an API key, the key and the address it was used from are kept
//! next to them, so the work can be held to that key each time it runs.
//!
//! Nullable with no backfill: `NULL` means a signed-in user, or a row written
//! before these columns existed. `owner_access_recorded` tells the two apart on
//! settings: it starts `false` and every save sets it. An incident lasts
//! minutes to hours, so it has no such marker.
//!
//! No foreign key on the key: deleting it must leave work that can no longer
//! act, not work without the key's limits. For the same reason `down` pauses the
//! projects whose owner used a key, and stops their open incidents, before it
//! drops the columns: the previous release does not know about the key.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE project_autofix_settings \
                     ADD COLUMN IF NOT EXISTS owner_api_key_id INTEGER, \
                     ADD COLUMN IF NOT EXISTS owner_api_key_source VARCHAR(45), \
                     ADD COLUMN IF NOT EXISTS owner_access_recorded BOOLEAN NOT NULL DEFAULT FALSE; \
                 ALTER TABLE autofix_incidents \
                     ADD COLUMN IF NOT EXISTS owner_api_key_id INTEGER, \
                     ADD COLUMN IF NOT EXISTS owner_api_key_source VARCHAR(45)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "UPDATE project_autofix_settings SET paused = TRUE, updated_at = now() \
                     WHERE owner_api_key_id IS NOT NULL; \
                 UPDATE autofix_incidents \
                     SET status = 'stopped', closed_at = now(), updated_at = now() \
                     WHERE owner_api_key_id IS NOT NULL \
                       AND status IN ('open', 'working', 'awaiting_review'); \
                 ALTER TABLE project_autofix_settings \
                     DROP COLUMN IF EXISTS owner_api_key_id, \
                     DROP COLUMN IF EXISTS owner_api_key_source, \
                     DROP COLUMN IF EXISTS owner_access_recorded; \
                 ALTER TABLE autofix_incidents \
                     DROP COLUMN IF EXISTS owner_api_key_id, \
                     DROP COLUMN IF EXISTS owner_api_key_source",
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    #[test]
    fn is_registered() {
        assert!(crate::migration::Migrator::migrations()
            .iter()
            .any(|migration| migration.name() == "m20261225_000010_autofix_owner_api_key"));
    }

    #[tokio::test]
    async fn existing_rows_are_kept_and_down_leaves_no_key_without_its_limits() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping autofix owner API key migration: database unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "CREATE TABLE project_autofix_settings(project_id integer PRIMARY KEY, \
                 paused boolean NOT NULL, owner_user_id integer, updated_at timestamptz);
             CREATE TABLE autofix_incidents(id integer PRIMARY KEY, status text NOT NULL, \
                 owner_user_id integer NOT NULL, closed_at timestamptz, updated_at timestamptz);
             INSERT INTO project_autofix_settings VALUES (1, false, 7, now()), (2, false, 7, now());
             INSERT INTO autofix_incidents VALUES (1, 'open', 7), (2, 'open', 7), (3, 'merged', 7)",
        )
        .await
        .unwrap();
        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();

        let count = |sql: &str| {
            let query = Statement::from_string(
                DatabaseBackend::Postgres,
                format!("SELECT count(*) AS n FROM {sql}"),
            );
            let db = db.clone();
            async move {
                let row = db.query_one(query).await.unwrap().unwrap();
                row.try_get::<i64>("", "n").unwrap()
            }
        };
        assert_eq!(
            count(
                "project_autofix_settings WHERE NOT paused AND owner_user_id = 7 \
                 AND owner_api_key_id IS NULL AND NOT owner_access_recorded"
            )
            .await,
            2,
            "settings from before keep working and say nothing was recorded"
        );

        db.execute_unprepared(
            "UPDATE project_autofix_settings SET owner_api_key_id = 9, \
                 owner_api_key_source = '2001:db8::7', owner_access_recorded = true \
                 WHERE project_id = 1;
             UPDATE autofix_incidents SET owner_api_key_id = 9 WHERE id IN (1, 3)",
        )
        .await
        .unwrap();
        Migration.down(&manager).await.unwrap();
        for (table, column) in [
            ("project_autofix_settings", "owner_api_key_id"),
            ("project_autofix_settings", "owner_access_recorded"),
            ("autofix_incidents", "owner_api_key_id"),
        ] {
            assert!(!manager.has_column(table, column).await.unwrap(), "{table}.{column}");
        }
        // Only what acted through a key stops.
        for (rows, sql) in [
            (1, "project_autofix_settings WHERE paused AND project_id = 1"),
            (1, "project_autofix_settings WHERE NOT paused AND project_id = 2"),
            (1, "autofix_incidents WHERE status = 'stopped' AND closed_at IS NOT NULL AND id = 1"),
            (1, "autofix_incidents WHERE status = 'open' AND id = 2"),
            (1, "autofix_incidents WHERE status = 'merged' AND id = 3"),
        ] {
            assert_eq!(count(sql).await, rows, "{sql}");
        }
    }
}
