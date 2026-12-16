// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Give every error group a short, per-project sequential number, shown with
//! the project slug as `SLUG-12`, for commits, chats and tickets.
//!
//! - `error_groups.short_id_number`: nullable, so an older binary that does
//!   not set it keeps inserting groups; the trigger below fills it anyway.
//! - `error_group_short_id_counters`: the last number handed out per
//!   project. Numbers are never reused, even after a group is deleted.
//! - A `BEFORE INSERT` trigger allocates the next number from the counter
//!   with one upsert, so every path that creates a group (ingest, split,
//!   tests) gets one, and two concurrent creations in the same project wait
//!   on the counter row instead of reading the same maximum.
//! - Existing groups are numbered per project in `first_seen` order after the
//!   migration commits, by `temps_migrations::backfill_error_group_short_ids`
//!   in committed batches, so no statement rewrites every group while
//!   `ALTER TABLE` still holds its exclusive lock. Each batch locks the
//!   project's counter row first, the same row the trigger takes, so a group
//!   created meanwhile and a backfilled one never share a number. The
//!   one-row `error_group_short_id_backfill` table marks the work as pending
//!   and is dropped when it is done, so a later boot checks one row. The
//!   backfill reads unnumbered groups through a temporary partial index it
//!   builds concurrently and drops when it is done.
//! - `error_groups.resolved_in_release`: the release (a commit SHA, for a
//!   git deployment) a commit message ("Fixes SLUG-12") resolved the group
//!   in. Only an event from that release or a newer one reopens it.
//! - The unique index on `(project_id, short_id_number)` is built
//!   concurrently after boot (`temps_schema`'s post-migration indexes), not
//!   here, where its build would block writes to `error_groups`.
//!
//! `down` drops the trigger, the counters and both columns: the numbers can be
//! recomputed from `first_seen`, but numbers already quoted in commits would
//! change, so a downgrade loses them.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE error_groups ADD COLUMN IF NOT EXISTS short_id_number integer;
             ALTER TABLE error_groups ADD COLUMN IF NOT EXISTS resolved_in_release text;
             CREATE TABLE IF NOT EXISTS error_group_short_id_counters (
                 project_id integer PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
                 last_number integer NOT NULL DEFAULT 0
             );
             CREATE OR REPLACE FUNCTION error_group_assign_short_id() RETURNS trigger
             LANGUAGE plpgsql AS $$
             BEGIN
                 IF NEW.short_id_number IS NULL THEN
                     INSERT INTO error_group_short_id_counters (project_id, last_number)
                     VALUES (NEW.project_id, 1)
                     ON CONFLICT (project_id) DO UPDATE
                         SET last_number = error_group_short_id_counters.last_number + 1
                     RETURNING last_number INTO NEW.short_id_number;
                 END IF;
                 RETURN NEW;
             END $$;
             DROP TRIGGER IF EXISTS error_group_assign_short_id ON error_groups;
             CREATE TRIGGER error_group_assign_short_id BEFORE INSERT ON error_groups
                 FOR EACH ROW EXECUTE FUNCTION error_group_assign_short_id();
             CREATE TABLE IF NOT EXISTS error_group_short_id_backfill (
                 singleton boolean PRIMARY KEY DEFAULT TRUE CHECK (singleton)
             );
             INSERT INTO error_group_short_id_backfill (singleton) VALUES (TRUE)
                 ON CONFLICT DO NOTHING;",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "DROP TRIGGER IF EXISTS error_group_assign_short_id ON error_groups;
                 DROP FUNCTION IF EXISTS error_group_assign_short_id();
                 DROP INDEX IF EXISTS idx_error_groups_project_short_id;
                 DROP INDEX IF EXISTS idx_error_groups_unnumbered;
                 DROP TABLE IF EXISTS error_group_short_id_counters;
                 DROP TABLE IF EXISTS error_group_short_id_backfill;
                 ALTER TABLE error_groups DROP COLUMN IF EXISTS short_id_number;
                 ALTER TABLE error_groups DROP COLUMN IF EXISTS resolved_in_release;",
            )
            .await?;
        Ok(())
    }
}
