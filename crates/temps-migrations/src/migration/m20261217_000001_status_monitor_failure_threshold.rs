// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Adds `status_monitors.failure_threshold`: NULL keeps one failed check per outage, so existing rows and the previous binary are unaffected.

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
                              WHERE conname = 'status_monitors_failure_threshold_range') THEN \
                 ALTER TABLE status_monitors \
                   ADD CONSTRAINT status_monitors_failure_threshold_range \
                   CHECK (failure_threshold IS NULL OR failure_threshold BETWEEN 2 AND 10); \
               END IF; \
             END $$",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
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
