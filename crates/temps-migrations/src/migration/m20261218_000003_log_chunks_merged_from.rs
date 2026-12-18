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
//! and the previous binary never writes or reads it.
//!
//! The partial index that lets each compaction run find the containers with
//! an unfinished merge without scanning the table
//! (`idx_log_chunks_unfinished_merges`) is not built here: building it reads
//! every stored chunk, which would hold up startup inside this migration's
//! transaction. `temps_schema::run_post_migration_indexes` builds it
//! `CONCURRENTLY` once the server is up; until then the lookup scans
//! `log_chunks` and finds the same rows. `down` drops it if it was built.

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
            .execute_unprepared("DROP INDEX IF EXISTS idx_log_chunks_unfinished_merges")
            .await?;
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE log_chunks DROP COLUMN IF EXISTS merged_from")
            .await?;
        Ok(())
    }
}
