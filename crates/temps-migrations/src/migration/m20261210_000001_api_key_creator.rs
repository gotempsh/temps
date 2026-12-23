// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Record who created a key for another user. The creator ID is historical
//! attribution and survives removal of the creator. Existing keys need no backfill.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS created_by_user_id integer",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE api_keys DROP COLUMN IF EXISTS created_by_user_id")
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    #[tokio::test]
    async fn api_key_creator_column_preserves_existing_keys() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping API key creator migration: database unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "CREATE TABLE api_keys(id integer PRIMARY KEY, user_id integer NOT NULL);
             INSERT INTO api_keys VALUES (1, 7)",
        )
        .await
        .unwrap();
        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        let legacy = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT user_id, created_by_user_id FROM api_keys WHERE id = 1",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(legacy.try_get::<i32>("", "user_id").unwrap(), 7);
        assert_eq!(
            legacy.try_get::<Option<i32>>("", "created_by_user_id").unwrap(),
            None
        );
        Migration.down(&manager).await.unwrap();
        assert!(!manager.has_column("api_keys", "created_by_user_id").await.unwrap());
    }
}
