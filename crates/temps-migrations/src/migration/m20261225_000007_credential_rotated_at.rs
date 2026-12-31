// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! When the secret of an API key or a project token was last rotated.
//!
//! The server points out credentials nobody used for a while. One that was
//! never used counts from the moment its secret was made. That is the
//! creation, or the last rotation: rotating clears `last_used_at`, because a
//! use of the old secret says nothing about the new one. `updated_at` cannot
//! stand in for it, since renaming a key or changing its expiry moves it too,
//! and would hide a key nobody uses for another warning period.
//!
//! Nullable with no backfill: `NULL` means never rotated, or rotated before
//! this column existed, and such a credential counts from its creation.
//! `down` drops the columns; the previous release does not read them.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS rotated_at timestamptz; \
                 ALTER TABLE deployment_tokens ADD COLUMN IF NOT EXISTS rotated_at timestamptz",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE api_keys DROP COLUMN IF EXISTS rotated_at; \
                 ALTER TABLE deployment_tokens DROP COLUMN IF EXISTS rotated_at",
            )
            .await?;
        Ok(())
    }
}
