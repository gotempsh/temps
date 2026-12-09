// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `dns_providers.record_scope`: the names a DNS provider may write, for an
//! operator who lets Temps manage only part of a zone ("delegated
//! subdomain"): with `{apps.example.com}`, Temps creates, changes and
//! deletes records at `apps.example.com` and under it, and nothing else in
//! `example.com`, whatever its token could do.
//!
//! Nullable with no default: existing providers read NULL and keep managing
//! their whole zones, as before. The previous binary does not select the
//! column, so a rollback keeps working (it then writes anywhere in the zone
//! again, as it always did). No backfill.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE dns_providers ADD COLUMN IF NOT EXISTS record_scope text[] NULL",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE dns_providers DROP COLUMN IF EXISTS record_scope")
            .await?;
        Ok(())
    }
}
