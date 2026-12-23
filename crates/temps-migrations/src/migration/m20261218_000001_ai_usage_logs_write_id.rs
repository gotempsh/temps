// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Give each AI gateway usage row the id it was written under.
//!
//! A usage row the database refused is kept and written again later, after
//! retries and across restarts. A write whose insert committed but whose
//! reply was lost must not be written twice, so every row carries an id fixed
//! when its request finished, and a repeated write inserts only when no row
//! with that id and timestamp exists.
//!
//! The column is nullable with no default, so adding it does not rewrite the
//! table and needs no backfill. It is not indexed: a repeated write looks the
//! id up together with the row's exact timestamp, which the timestamp index
//! (and, on TimescaleDB, the chunk holding that time) already narrows to a
//! handful of rows. Rows written before it, or by an earlier binary after a
//! rollback, stay NULL.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE ai_usage_logs ADD COLUMN IF NOT EXISTS write_id TEXT")
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE ai_usage_logs DROP COLUMN IF EXISTS write_id")
            .await?;
        Ok(())
    }
}
