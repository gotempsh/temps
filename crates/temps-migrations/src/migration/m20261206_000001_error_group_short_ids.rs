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
//! - Existing groups are numbered per project in `first_seen` order, one
//!   project per statement, and each counter starts after its project's
//!   highest number.
//! - `error_groups.resolved_in_release`: the release (a commit SHA, for a
//!   git deployment) a commit message ("Fixes SLUG-12") resolved the group
//!   in. Only an event from that release or a newer one reopens it.
//! - A unique index on `(project_id, short_id_number)` backs the counter.
//!   `error_groups` holds one row per issue, not per event, and migrations
//!   run before ingest starts, so the build blocks nothing.
//!
//! `down` drops the trigger, the counters and both columns: the numbers can be
//! recomputed from `first_seen`, but numbers already quoted in commits would
//! change, so a downgrade loses them.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DbBackend, Statement};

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
                 FOR EACH ROW EXECUTE FUNCTION error_group_assign_short_id();",
        )
        .await?;

        // Backfill one project at a time, so no statement touches more than
        // one project's groups.
        let projects = db
            .query_all(Statement::from_string(
                DbBackend::Postgres,
                "SELECT DISTINCT project_id FROM error_groups WHERE short_id_number IS NULL",
            ))
            .await?;
        for row in projects {
            let project_id: i32 = row.try_get("", "project_id")?;
            db.execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE error_groups g SET short_id_number = numbered.n + offset_by.base \
                 FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY first_seen, id) AS n \
                       FROM error_groups WHERE project_id = $1 AND short_id_number IS NULL) numbered, \
                      (SELECT COALESCE(MAX(short_id_number), 0) AS base \
                       FROM error_groups WHERE project_id = $1) offset_by \
                 WHERE g.id = numbered.id",
                [project_id.into()],
            ))
            .await?;
            db.execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "INSERT INTO error_group_short_id_counters (project_id, last_number) \
                 SELECT $1, COALESCE(MAX(short_id_number), 0) FROM error_groups WHERE project_id = $1 \
                 ON CONFLICT (project_id) DO UPDATE \
                 SET last_number = GREATEST(error_group_short_id_counters.last_number, EXCLUDED.last_number)",
                [project_id.into()],
            ))
            .await?;
        }

        db.execute_unprepared(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_error_groups_project_short_id \
             ON error_groups (project_id, short_id_number)",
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
                 DROP TABLE IF EXISTS error_group_short_id_counters;
                 ALTER TABLE error_groups DROP COLUMN IF EXISTS short_id_number;
                 ALTER TABLE error_groups DROP COLUMN IF EXISTS resolved_in_release;",
            )
            .await?;
        Ok(())
    }
}
