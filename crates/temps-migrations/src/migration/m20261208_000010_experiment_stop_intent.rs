// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a stop set out to do (ADR-126 D7): its outcome and whether it
//! serves the control. A stop that fails part way leaves the experiment
//! `stopping`; the safety checker resumes it with this intent once its
//! claim is released or stale, so no environment stays on a variant the
//! stop meant to switch off.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
ALTER TABLE experiments ADD COLUMN IF NOT EXISTS stop_outcome TEXT NULL
    CHECK (stop_outcome IN ('stopped', 'completed'));
ALTER TABLE experiments ADD COLUMN IF NOT EXISTS stop_serve_control BOOLEAN NOT NULL DEFAULT false;
"#;

pub(crate) const DOWN_SQL: &str = r#"
ALTER TABLE experiments DROP COLUMN IF EXISTS stop_serve_control;
ALTER TABLE experiments DROP COLUMN IF EXISTS stop_outcome;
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
    fn the_columns_are_added_and_dropped() {
        assert!(UP_SQL.contains("ADD COLUMN IF NOT EXISTS stop_outcome"));
        assert!(UP_SQL.contains("ADD COLUMN IF NOT EXISTS stop_serve_control"));
        assert!(DOWN_SQL.contains("DROP COLUMN IF EXISTS stop_outcome"));
        assert!(DOWN_SQL.contains("DROP COLUMN IF EXISTS stop_serve_control"));
    }
}
