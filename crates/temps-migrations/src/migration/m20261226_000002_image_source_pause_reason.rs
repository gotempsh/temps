// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Why an image source is paused (ADR-140 D13).
//!
//! One nullable column. `NULL` on a paused source means a person paused it,
//! which is what every source paused before this column was; a binary that
//! does not know the column keeps reading and writing the table.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE environment_image_sources \
                 ADD COLUMN IF NOT EXISTS pause_reason text NULL;",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // A source paused after a rollback stays paused: only the reason goes.
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE environment_image_sources DROP COLUMN IF EXISTS pause_reason;",
            )
            .await?;
        Ok(())
    }
}
