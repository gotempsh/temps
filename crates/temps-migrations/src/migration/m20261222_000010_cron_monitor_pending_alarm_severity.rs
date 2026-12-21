// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The severity a cron monitor's failure was recorded at, kept until the
//! alarm sweep raises its alarm. Without it the sweep read the configured
//! severity when it ran, so a severity changed in between rerouted a failure
//! that had already happened.
//!
//! Nullable with no backfill: `NULL` means no failure is waiting, or one
//! recorded by an older build, and the sweep then uses the configured
//! severity, as it always has. `down` drops the column; what it held is only
//! a pending snapshot, so nothing durable is lost.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE cron_monitors ADD COLUMN IF NOT EXISTS pending_alarm_severity TEXT",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE cron_monitors DROP COLUMN IF EXISTS pending_alarm_severity",
            )
            .await?;
        Ok(())
    }
}
