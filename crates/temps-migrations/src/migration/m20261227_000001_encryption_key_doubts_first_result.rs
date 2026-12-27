// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the first key that did not fit opened, so that an unclear result is not
//! decided by what is saved after it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE encryption_key_doubts
                     ADD COLUMN IF NOT EXISTS first_opened integer NOT NULL DEFAULT 0,
                     ADD COLUMN IF NOT EXISTS first_tried integer NOT NULL DEFAULT 0;
                 UPDATE encryption_key_doubts
                     SET first_opened = values_opened, first_tried = values_tried
                     WHERE first_tried = 0",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE encryption_key_doubts
                     DROP COLUMN IF EXISTS first_opened,
                     DROP COLUMN IF EXISTS first_tried",
            )
            .await?;
        Ok(())
    }
}
