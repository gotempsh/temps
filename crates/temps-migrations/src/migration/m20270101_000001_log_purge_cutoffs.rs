// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `log_purge_cutoffs`: for each project whose container logs were purged, or
//! expired by retention, the time before which every stored chunk that ended
//! was deleted.
//!
//! Reconciliation gives an object of the log store that no `log_chunks` row
//! names a row again, since a database restored from a backup has lost it.
//! The rows a purge tombstones are removed an hour later, and from then on
//! nothing told such an object from one whose lines were purged, so those
//! lines came back. The cutoff outlives the tombstones.
//!
//! No row (every existing project) means nothing is known to be deleted, as
//! before. `project_id` is 0 for the logs of external services, as in
//! `log_chunks`, so it is no foreign key.
//!
//! `down` destroys nothing that a later upgrade needs:
//!
//! * The table stays if it holds a cutoff. The previous release does not read
//!   it, and dropping it would let purged logs back in after the next upgrade.
//! * A merge left pending (`log_chunks.deleted_at` in the year 9999 with
//!   `merged_from` set) is handed over as the previous release leaves its own:
//!   live, with `merged_from` set. That release finishes or withdraws it. A
//!   source whose object is lost may have its lines only there, so it is not
//!   tombstoned.
//! * The row of one that reconciliation made, whose id is not in its object's
//!   name, is removed and its object kept. It may hold lines of chunks no row
//!   names, and the previous release would have its garbage collection delete
//!   it if a source expired.
//!
//! The index on unfinished merges is replaced by one that also covers pending
//! merges (`idx_log_chunks_merging`), which
//! `temps_schema::run_post_migration_indexes` builds. The previous release
//! builds its own again after a rollback.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                CREATE TABLE IF NOT EXISTS log_purge_cutoffs (
                    project_id INTEGER PRIMARY KEY,
                    purged_before TIMESTAMPTZ NOT NULL,
                    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
                );
                DROP INDEX IF EXISTS idx_log_chunks_unfinished_merges;
                "#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                WITH unadopted AS (
                    DELETE FROM log_chunks
                    WHERE merged_from IS NOT NULL
                      AND deleted_at = '9999-01-01T00:00:00Z'::timestamptz
                      AND strpos(storage_key, replace(id::text, '-', '')) = 0
                    RETURNING seq
                )
                INSERT INTO log_line_forget_backlog (chunk_seq)
                SELECT seq FROM unadopted
                ON CONFLICT (chunk_seq) DO UPDATE
                    SET requested_at = GREATEST(log_line_forget_backlog.requested_at,
                                                EXCLUDED.requested_at);
                UPDATE log_chunks SET deleted_at = NULL
                WHERE merged_from IS NOT NULL
                  AND deleted_at = '9999-01-01T00:00:00Z'::timestamptz;
                DROP INDEX IF EXISTS idx_log_chunks_merging;
                DO $$ BEGIN
                    -- Nested, not AND: the inner query names the table, so it
                    -- may only be planned once the table is known.
                    IF to_regclass('log_purge_cutoffs') IS NOT NULL THEN
                        IF NOT EXISTS (SELECT 1 FROM log_purge_cutoffs) THEN
                            DROP TABLE log_purge_cutoffs;
                        END IF;
                    END IF;
                END $$;
                "#,
            )
            .await?;
        Ok(())
    }
}
