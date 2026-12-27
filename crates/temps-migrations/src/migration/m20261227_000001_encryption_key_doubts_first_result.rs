// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the first key that did not fit opened, so that an unclear result is not
//! decided by what is saved after it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE encryption_key_doubts
                     ADD COLUMN IF NOT EXISTS first_opened integer NOT NULL DEFAULT 0,
                     ADD COLUMN IF NOT EXISTS first_tried integer NOT NULL DEFAULT 0;
                 UPDATE encryption_key_doubts
                     SET first_opened = values_opened, first_tried = values_tried
                     WHERE first_tried = 0",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE encryption_key_doubts
                     DROP COLUMN IF EXISTS first_opened,
                     DROP COLUMN IF EXISTS first_tried",
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row written before these columns: its counts are the first ones, and
    /// running the migration again leaves what was noted since alone.
    #[tokio::test]
    async fn a_doubt_there_is_keeps_its_counts() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping a_doubt_there_is_keeps_its_counts: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection();
        let manager = SchemaManager::new(db);
        super::super::m20261226_000002_encryption_key_doubts::Migration
            .up(&manager)
            .await
            .unwrap();
        db.execute_unprepared(
            "INSERT INTO encryption_key_doubts
                 (id, key_refs, judged_by, unopened_columns, values_opened, values_tried)
                 VALUES (1, '[\"local:a\"]', '[]', '[\"secrets.value\"]', 1, 5)",
        )
        .await
        .unwrap();
        let first = || async {
            let row = db
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DbBackend::Postgres,
                    "SELECT first_opened, first_tried FROM encryption_key_doubts",
                ))
                .await
                .unwrap()
                .unwrap();
            (
                row.try_get::<i32>("", "first_opened").unwrap(),
                row.try_get::<i32>("", "first_tried").unwrap(),
            )
        };

        Migration.up(&manager).await.unwrap();
        assert_eq!(first().await, (1, 5));

        db.execute_unprepared(
            "UPDATE encryption_key_doubts SET values_opened = 10, values_tried = 14",
        )
        .await
        .unwrap();
        Migration.up(&manager).await.unwrap();
        assert_eq!(first().await, (1, 5));

        Migration.down(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        assert!(!manager
            .has_column("encryption_key_doubts", "first_tried")
            .await
            .unwrap());
        test.cleanup().await;
    }
}
