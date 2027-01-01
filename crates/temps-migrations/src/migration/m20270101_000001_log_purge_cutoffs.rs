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
//! `log_chunks`, so it is no foreign key. Losing the table on a rollback
//! loses no logs: the previous release adopts such objects as it always did.
//!
//! `down` also withdraws the merges left pending (`log_chunks.deleted_at` in
//! the year 9999 with `merged_from` set), as an unfinished merge is withdrawn:
//! a tombstone, and a request to forget its line index rows. Their sources
//! are still live, so no line is lost, and the previous release, which cannot
//! finish them, removes the object and the row as it does any other.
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
                WITH withdrawn AS (
                    UPDATE log_chunks SET deleted_at = now()
                    WHERE merged_from IS NOT NULL
                      AND deleted_at = '9999-01-01T00:00:00Z'::timestamptz
                    RETURNING seq
                )
                INSERT INTO log_line_forget_backlog (chunk_seq)
                SELECT seq FROM withdrawn
                ON CONFLICT (chunk_seq) DO UPDATE
                    SET requested_at = GREATEST(log_line_forget_backlog.requested_at,
                                                EXCLUDED.requested_at);
                DROP INDEX IF EXISTS idx_log_chunks_merging;
                DROP TABLE IF EXISTS log_purge_cutoffs;
                "#,
            )
            .await?;
        Ok(())
    }
}
