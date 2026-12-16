// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A `stopping` state for experiments (ADR-126 D7).
//!
//! A stop first claims the experiment by moving it from `running` to
//! `stopping` with `stop_claimed_at`, so two stops never run at once; it
//! records each environment's original rules before changing them, and
//! only then ends as `stopped` or `completed`. A stop that fails part way
//! stays `stopping` with its claim released, and the next stop resumes it.
//! A claim older than five minutes (a crashed process) can be taken over.
//!
//! A `stopping` experiment still owns its flag, so the one-running-per-flag
//! index covers it. Existing rows are unaffected.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
ALTER TABLE experiments DROP CONSTRAINT IF EXISTS experiments_status_check;
ALTER TABLE experiments ADD CONSTRAINT experiments_status_check
    CHECK (status IN ('draft', 'running', 'stopping', 'stopped', 'completed'));
ALTER TABLE experiments ADD COLUMN IF NOT EXISTS stop_claimed_at TIMESTAMPTZ NULL;
DROP INDEX IF EXISTS idx_experiments_one_running_per_flag;
CREATE UNIQUE INDEX IF NOT EXISTS idx_experiments_one_running_per_flag
    ON experiments (flag_id) WHERE status IN ('running', 'stopping');
"#;

pub(crate) const DOWN_SQL: &str = r#"
UPDATE experiments SET status = 'stopped' WHERE status = 'stopping';
DROP INDEX IF EXISTS idx_experiments_one_running_per_flag;
CREATE UNIQUE INDEX IF NOT EXISTS idx_experiments_one_running_per_flag
    ON experiments (flag_id) WHERE status = 'running';
ALTER TABLE experiments DROP COLUMN IF EXISTS stop_claimed_at;
ALTER TABLE experiments DROP CONSTRAINT IF EXISTS experiments_status_check;
ALTER TABLE experiments ADD CONSTRAINT experiments_status_check
    CHECK (status IN ('draft', 'running', 'stopped', 'completed'));
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    /// An experiment caught mid-stop is marked `stopped`; its recorded
    /// original rules stay on it to restore by hand.
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN_SQL).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn down_reverses_up() {
        assert!(UP_SQL.contains("'stopping'"));
        assert!(!DOWN_SQL.contains("'running', 'stopping'"));
        assert!(DOWN_SQL.contains("DROP COLUMN IF EXISTS stop_claimed_at"));
        assert!(DOWN_SQL.contains("WHERE status = 'running';"));
    }

    #[test]
    fn a_stopping_experiment_still_owns_its_flag() {
        assert!(UP_SQL.contains("WHERE status IN ('running', 'stopping')"));
    }
}
