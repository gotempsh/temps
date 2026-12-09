// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Person deletion jobs retry with backoff and purge the ClickHouse replica
//! after the PostgreSQL batch commits (ADR-126 D3):
//!
//! - `retry_after`: a failed pass waits before the next attempt, doubling
//!   each time, so a transient outage does not burn every attempt at once;
//! - `replica_pending`: visitors deleted from PostgreSQL whose ClickHouse
//!   copies are not purged yet, recorded in the batch's own transaction so
//!   a crash or a ClickHouse failure resumes the purge on the next pass.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
ALTER TABLE analytics_person_deletions
    ADD COLUMN IF NOT EXISTS retry_after TIMESTAMPTZ NULL,
    ADD COLUMN IF NOT EXISTS replica_pending INTEGER[] NOT NULL DEFAULT '{}';
"#;

pub(crate) const DOWN_SQL: &str = r#"
ALTER TABLE analytics_person_deletions
    DROP COLUMN IF EXISTS replica_pending,
    DROP COLUMN IF EXISTS retry_after;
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
    fn both_columns_are_added_and_dropped() {
        for column in ["retry_after", "replica_pending"] {
            assert!(UP_SQL.contains(&format!("ADD COLUMN IF NOT EXISTS {column}")));
            assert!(DOWN_SQL.contains(&format!("DROP COLUMN IF EXISTS {column}")));
        }
    }
}
