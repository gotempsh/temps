// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `restore_runs.login_rules`: where an in-place restore stands with the access
//! rules of the project logins.
//!
//! The replay of a whole-server PostgreSQL dump removes those rules, and Temps
//! rebuilds them once it ended. When Docker cannot say that it ended, or Temps
//! restarts meanwhile, the rules still have to be rebuilt later. `removed` means
//! that the replay may still be running, so the service takes no other in-place
//! restore; `not_rebuilt` that it ended but the rules are missing. NULL, also for
//! every run that exists when this runs, means nothing is left to do.
//!
//! The partial index holds only the runs with something left to do, which a
//! background task reads every minute. `restore_runs` has a row per restore, so
//! building it is immediate.
//!
//! Additive: the previous binary ignores the column. `down` drops it, and rules
//! still to be rebuilt are then only rebuilt by the next restore or deployment.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE restore_runs ADD COLUMN IF NOT EXISTS login_rules TEXT
                     CONSTRAINT restore_runs_login_rules_check
                     CHECK (login_rules IN ('removed', 'not_rebuilt'));
                 CREATE INDEX IF NOT EXISTS idx_restore_runs_login_rules
                     ON restore_runs (source_service_id) WHERE login_rules IS NOT NULL;",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "DROP INDEX IF EXISTS idx_restore_runs_login_rules;
                 ALTER TABLE restore_runs DROP COLUMN IF EXISTS login_rules;",
            )
            .await?;
        Ok(())
    }
}
