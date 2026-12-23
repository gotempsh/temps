// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! When a person last changed an error group's status.
//!
//! Auto-resolve leaves a group alone for its window after someone reopened
//! it by hand. That guard lives on the group row and is written in the same
//! statement as the status, so a background pass can never see the reopened
//! status without it. `NULL` means no manual change since this column was
//! added; automatic changes (auto-resolve, regressions) never set it.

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
                "ALTER TABLE error_groups ADD COLUMN IF NOT EXISTS status_changed_at TIMESTAMPTZ",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE error_groups DROP COLUMN IF EXISTS status_changed_at")
            .await?;
        Ok(())
    }
}
