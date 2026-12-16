// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The final ClickHouse sweep of a person deletion (ADR-126 D3). The proxy
//! keeps a visitor's database id cached for up to an hour after resolving
//! it, so it can still write request logs under a deleted visitor's id
//! after the job purged the replica. The job keeps the ids it purged and
//! purges them once more when that cache can no longer hold them.
//! Existing rows get empty lists and no sweep: they completed before the
//! sweep existed.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
ALTER TABLE analytics_person_deletions
    ADD COLUMN IF NOT EXISTS replica_sweep_visitors INTEGER[] NOT NULL DEFAULT '{}',
    ADD COLUMN IF NOT EXISTS replica_sweep_sessions INTEGER[] NOT NULL DEFAULT '{}',
    ADD COLUMN IF NOT EXISTS replica_sweep_after TIMESTAMPTZ;
CREATE INDEX IF NOT EXISTS idx_analytics_person_deletions_sweep_due
    ON analytics_person_deletions (replica_sweep_after)
    WHERE replica_sweep_after IS NOT NULL;
"#;

pub(crate) const DOWN_SQL: &str = r#"
DROP INDEX IF EXISTS idx_analytics_person_deletions_sweep_due;
ALTER TABLE analytics_person_deletions
    DROP COLUMN IF EXISTS replica_sweep_after,
    DROP COLUMN IF EXISTS replica_sweep_sessions,
    DROP COLUMN IF EXISTS replica_sweep_visitors;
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
    fn the_columns_and_index_are_added_and_dropped() {
        for column in [
            "replica_sweep_visitors",
            "replica_sweep_sessions",
            "replica_sweep_after",
        ] {
            assert!(UP_SQL.contains(&format!("ADD COLUMN IF NOT EXISTS {column}")));
            assert!(DOWN_SQL.contains(&format!("DROP COLUMN IF EXISTS {column}")));
        }
        assert!(UP_SQL.contains("idx_analytics_person_deletions_sweep_due"));
        assert!(DOWN_SQL.contains("DROP INDEX IF EXISTS idx_analytics_person_deletions_sweep_due"));
    }
}
