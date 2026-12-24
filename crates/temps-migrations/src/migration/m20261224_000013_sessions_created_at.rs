// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Record when a console session was issued, so a user can tell their
//! sessions apart when listing and revoking them.
//!
//! Nullable and without a default: adding it is a catalog-only change that
//! neither rewrites nor scans `sessions`, and the sessions that already exist
//! honestly have no known issue time. New sessions set it in code. `down`
//! drops it and with it the recorded issue times; the previous binary neither
//! reads nor writes the column, so the sessions it issues have none.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE sessions ADD COLUMN IF NOT EXISTS created_at timestamptz",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE sessions DROP COLUMN IF EXISTS created_at")
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    /// Existing sessions keep working with no issue time; `down` removes the
    /// column again.
    #[tokio::test]
    async fn existing_sessions_get_no_issue_time_and_down_restores_the_shape() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping sessions created_at migration: database unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "CREATE TABLE sessions(id integer PRIMARY KEY, user_id integer NOT NULL);
             INSERT INTO sessions VALUES (1, 10);",
        )
        .await
        .unwrap();
        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();
        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT created_at IS NULL AS missing FROM sessions WHERE id = 1",
            ))
            .await
            .unwrap()
            .unwrap();
        assert!(row.try_get::<bool>("", "missing").unwrap());
        Migration.down(&manager).await.unwrap();
        assert!(!manager.has_column("sessions", "created_at").await.unwrap());
    }
}
