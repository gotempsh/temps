// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a doubt remembers every value there was when it began, and where there
//! are values nobody can judge.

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
                     ADD COLUMN IF NOT EXISTS remembers_all boolean NOT NULL DEFAULT FALSE,
                     ADD COLUMN IF NOT EXISTS not_judged jsonb NOT NULL DEFAULT '[]'",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE encryption_key_doubts
                     DROP COLUMN IF EXISTS remembers_all,
                     DROP COLUMN IF EXISTS not_judged",
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row from before these columns remembers only some values, and running the
    /// migration again leaves what was noted since alone.
    #[tokio::test]
    async fn a_doubt_there_is_does_not_remember_all() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping a_doubt_there_is_does_not_remember_all: database unavailable");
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
        let remembers_all = || async {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Postgres,
                "SELECT remembers_all FROM encryption_key_doubts",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<bool>("", "remembers_all")
            .unwrap()
        };

        Migration.up(&manager).await.unwrap();
        assert!(!remembers_all().await);

        db.execute_unprepared("UPDATE encryption_key_doubts SET remembers_all = TRUE")
            .await
            .unwrap();
        Migration.up(&manager).await.unwrap();
        assert!(remembers_all().await);

        Migration.down(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        assert!(!manager
            .has_column("encryption_key_doubts", "remembers_all")
            .await
            .unwrap());
        test.cleanup().await;
    }
}
