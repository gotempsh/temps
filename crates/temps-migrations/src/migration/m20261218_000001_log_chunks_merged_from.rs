// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `log_chunks.merged_from`: the source chunks of a merged chunk whose swap
//! has not finished. Compaction inserts a merged chunk's row with the ids
//! of the chunks it replaces, and clears them in the transaction that
//! retires those chunks. A live row that still has them is a merge that
//! stopped in between (a restart, a lost compaction lock): the next pass
//! finishes or withdraws it instead of merging its lines a second time.
//!
//! `NULL` (every existing row) means the chunk is no unfinished merge. A
//! nullable column without a default is added without rewriting the table,
//! and the previous binary never writes or reads it. No index: a pass looks
//! the column up only among one container's rows.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE log_chunks ADD COLUMN IF NOT EXISTS merged_from UUID[]")
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE log_chunks DROP COLUMN IF EXISTS merged_from")
            .await?;
        Ok(())
    }
}
