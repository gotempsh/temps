// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The message ids a sent email answers.
//!
//! `in_reply_to` and `reference_ids` hold what the `In-Reply-To` and
//! `References` headers were built from, so a resend carries the same
//! headers and the email's page can show them. They are columns of their own,
//! not entries of `headers`, because `headers` accepts only `X-Temps-*` names.
//! Existing emails have neither (`NULL`); no backfill is needed.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE emails
                    ADD COLUMN IF NOT EXISTS in_reply_to text,
                    ADD COLUMN IF NOT EXISTS reference_ids jsonb",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE emails
                    DROP COLUMN IF EXISTS reference_ids,
                    DROP COLUMN IF EXISTS in_reply_to",
            )
            .await?;
        Ok(())
    }
}
