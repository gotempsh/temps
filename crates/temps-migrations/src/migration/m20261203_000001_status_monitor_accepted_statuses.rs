// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which HTTP statuses count as up for a monitor of a Temps environment.
//!
//! - `status_monitors.accepted_statuses`: a JSON list of codes, classes and
//!   ranges (`["2xx", "401"]`). `NULL` is the default: the application is up
//!   when it answers with any status below 500. Existing monitors get the
//!   default, so one that was degraded because its application answers a 4xx
//!   is up from its next check on; recorded checks are not rewritten. Target
//!   monitors (ADR 108) keep their own `expected_status` in `check_spec` and
//!   may not set this one.
//! - `status_checks.http_status`: the status the application answered on a
//!   check, `NULL` when the check got no answer from it (no connection, an
//!   answer by Temps itself) and for rows recorded before this migration.
//!
//! Both are nullable columns without a default, so only the catalog changes:
//! compressed chunks of `status_checks` are not rewritten, no backfill is
//! needed, and the previous binary keeps working with the new schema.
//!
//! Down drops the settings and the recorded codes: monitors go back to the
//! previous binary's fixed rule.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE status_monitors ADD COLUMN IF NOT EXISTS accepted_statuses JSONB",
        )
        .await?;
        db.execute_unprepared(
            "DO $$ BEGIN \
               IF NOT EXISTS (SELECT 1 FROM pg_constraint \
                              WHERE conname = 'status_monitors_accepted_statuses_environment') THEN \
                 ALTER TABLE status_monitors \
                   ADD CONSTRAINT status_monitors_accepted_statuses_environment \
                   CHECK (accepted_statuses IS NULL OR check_kind = 'environment'); \
               END IF; \
             END $$",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE status_checks ADD COLUMN IF NOT EXISTS http_status SMALLINT",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("ALTER TABLE status_checks DROP COLUMN IF EXISTS http_status")
            .await?;
        db.execute_unprepared(
            "ALTER TABLE status_monitors \
             DROP CONSTRAINT IF EXISTS status_monitors_accepted_statuses_environment, \
             DROP COLUMN IF EXISTS accepted_statuses",
        )
        .await?;
        Ok(())
    }
}
