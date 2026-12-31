// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The severity of a cron monitor's alarms, in two columns:
//!
//! - `alarm_severity`, the configured one. It is not a field of `config`
//!   because the previous release refuses a configuration with a field it does
//!   not know: after a rollback, of the binary alone or with this migration,
//!   such a monitor would reject its check-ins, never detect a missed run and
//!   break its project's list. `NULL` is the default, `warning`.
//! - `pending_alarm_severity`, the one a failure was recorded at, kept until
//!   the alarm sweep raises its alarm. Without it the sweep read the
//!   configured severity when it ran, so a severity changed in between
//!   rerouted a failure that had already happened. `NULL` means no failure is
//!   waiting, or one recorded by an older build, and the sweep then uses the
//!   configured severity.
//!
//! Both are nullable with no backfill. `down` drops them: the previous release
//! raises every cron alarm as a warning, and monitors are back at that default
//! after a new upgrade.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE cron_monitors \
                 ADD COLUMN IF NOT EXISTS alarm_severity TEXT, \
                 ADD COLUMN IF NOT EXISTS pending_alarm_severity TEXT",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE cron_monitors \
                 DROP COLUMN IF EXISTS alarm_severity, \
                 DROP COLUMN IF EXISTS pending_alarm_severity",
            )
            .await?;
        Ok(())
    }
}
