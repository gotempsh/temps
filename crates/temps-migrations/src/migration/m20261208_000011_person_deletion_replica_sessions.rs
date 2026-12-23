// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The request sessions of a deleted person whose ClickHouse request logs
//! are not purged yet (ADR-126 D3). A request log can be linked to a person
//! only through its session; PostgreSQL deletes those with the sessions,
//! and the session ids are kept here so the replica purge can find the same
//! logs after the sessions are gone.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
ALTER TABLE analytics_person_deletions
    ADD COLUMN IF NOT EXISTS replica_sessions_pending INTEGER[] NOT NULL DEFAULT '{}';
"#;

pub(crate) const DOWN_SQL: &str = r#"
ALTER TABLE analytics_person_deletions DROP COLUMN IF EXISTS replica_sessions_pending;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN_SQL).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_column_is_added_and_dropped() {
        assert!(UP_SQL.contains("ADD COLUMN IF NOT EXISTS replica_sessions_pending"));
        assert!(DOWN_SQL.contains("DROP COLUMN IF EXISTS replica_sessions_pending"));
    }
}
