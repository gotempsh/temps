// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Waiting for several failed checks in a row before a monitor opens an outage.
//!
//! - `status_monitors.failure_threshold`: NULL keeps one failed check per
//!   outage, so existing rows and the previous binary are unaffected.
//! - `status_checks.checked_subject`: a fingerprint of the target a check ran
//!   against, so failures of a replaced target do not count towards an outage
//!   of the new one. NULL for rows saved before this migration or by the
//!   previous binary; such a check counts for whichever target is current.
//!
//! Both are nullable columns without a default, so only the catalog changes:
//! compressed chunks of `status_checks` are not rewritten and no backfill is
//! needed.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE status_monitors ADD COLUMN IF NOT EXISTS failure_threshold INTEGER",
        )
        .await?;
        db.execute_unprepared(
            "DO $$ BEGIN \
               IF NOT EXISTS (SELECT 1 FROM pg_constraint \
                              WHERE conname = 'status_monitors_failure_threshold_range' \
                                AND conrelid = 'status_monitors'::regclass) THEN \
                 ALTER TABLE status_monitors \
                   ADD CONSTRAINT status_monitors_failure_threshold_range \
                   CHECK (failure_threshold IS NULL OR failure_threshold BETWEEN 2 AND 10); \
               END IF; \
             END $$",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE status_checks ADD COLUMN IF NOT EXISTS checked_subject BIGINT",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE status_checks DROP COLUMN IF EXISTS checked_subject")
            .await?;
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE status_monitors \
                 DROP CONSTRAINT IF EXISTS status_monitors_failure_threshold_range, \
                 DROP COLUMN IF EXISTS failure_threshold",
            )
            .await?;
        Ok(())
    }
}
