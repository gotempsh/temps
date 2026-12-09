// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Why an error alert fire was not delivered.
//!
//! A fire used to be recorded as sent before anything was sent, so the rule
//! page said "Sent" with no notification provider configured. A fire is now
//! recorded unsent and updated with the delivery's result: sent, or not sent
//! with the reason (no provider configured, or the provider's error).
//! Existing fires keep their value and have no reason.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE error_alert_fires ADD COLUMN IF NOT EXISTS notification_error TEXT",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE error_alert_fires DROP COLUMN IF EXISTS notification_error",
            )
            .await?;
        Ok(())
    }
}
