// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Record when a console session was last used, so a session can end after a
//! period without use and a user can tell an abandoned session from a live one.
//!
//! `DEFAULT now()` is evaluated once, when the column is added, so this is a
//! catalog-only change: `sessions` is neither rewritten nor scanned, and every
//! existing session counts as used at the moment of the upgrade rather than
//! long ago. A release without this column omits it on insert and gets the
//! same default. `down` drops it; the previous binary never reads it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE sessions ADD COLUMN IF NOT EXISTS last_seen_at timestamptz \
                 NOT NULL DEFAULT now()",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE sessions DROP COLUMN IF EXISTS last_seen_at")
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    /// Sessions from before the upgrade, and ones an older release issues
    /// after it, count as just used.
    #[tokio::test]
    async fn existing_sessions_count_as_used_now_and_down_restores_the_shape() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping sessions last_seen_at migration: database unavailable");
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
        // What a release that does not know the column does.
        db.execute_unprepared("INSERT INTO sessions(id, user_id) VALUES (2, 10)")
            .await
            .unwrap();
        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT count(*) AS recent FROM sessions \
                 WHERE last_seen_at > now() - interval '5 minutes'",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get::<i64>("", "recent").unwrap(), 2);
        Migration.down(&manager).await.unwrap();
        assert!(!manager
            .has_column("sessions", "last_seen_at")
            .await
            .unwrap());
    }
}
