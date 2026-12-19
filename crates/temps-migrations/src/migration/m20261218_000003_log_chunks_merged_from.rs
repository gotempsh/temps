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
//!
//! `down` refuses while a live merged chunk still has its sources recorded.
//! The column is the only record that the merged chunk and those sources
//! hold the same lines; without it both stay live as unrelated chunks, and
//! the next compaction merges them together and stores every line twice.
//! The check and the drop run under one `ACCESS EXCLUSIVE` lock, so no merge
//! can record new sources in between. Run a compaction pass with this
//! release to finish or withdraw those merges, then roll back.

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
        // The refusal and the drop are one statement, so they stay atomic
        // even when called outside a migration transaction.
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                DO $$ BEGIN
                    LOCK TABLE log_chunks IN ACCESS EXCLUSIVE MODE;
                    -- Nested, not AND: the inner query names the column,
                    -- so it may only be planned once the column is known.
                    IF EXISTS (SELECT 1 FROM information_schema.columns
                               WHERE table_schema = current_schema()
                                 AND table_name = 'log_chunks'
                                 AND column_name = 'merged_from') THEN
                        IF EXISTS (SELECT 1 FROM log_chunks
                                   WHERE deleted_at IS NULL AND merged_from IS NOT NULL) THEN
                            RAISE EXCEPTION 'Cannot drop log_chunks.merged_from while a live merged log chunk has unretired sources: it is the only record that they hold the same lines, and compaction would merge them together. Run a log compaction pass on this release to finish or withdraw those merges, then roll back';
                        END IF;
                    END IF;
                    DROP INDEX IF EXISTS idx_log_chunks_unfinished_merges;
                    ALTER TABLE log_chunks DROP COLUMN IF EXISTS merged_from;
                END $$;
                "#,
            )
            .await?;
        Ok(())
    }
}
