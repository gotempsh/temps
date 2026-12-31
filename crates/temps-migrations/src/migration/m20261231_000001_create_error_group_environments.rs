// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The environments each error group was seen in.
//!
//! A group is one bug of a project, whatever environment it happens in, and
//! `error_groups.environment_id` only says where it was seen first. This
//! table says everywhere it was seen, so filtering by an environment and an
//! alert rule limited to one do not have to scan `error_events`. Ingest adds
//! the row in the transaction that stores the first event of the pair.
//!
//! The backfill takes the pairs of the stored events, and each group's first
//! environment, whose events may be gone. It marks them `backfilled`: an
//! alert rule that announces new issues treats them as already known, so the
//! upgrade announces nothing. `announced` marks a group split from one that
//! such a rule had announced there. `error_events` is a hypertable compressed by
//! project, group and environment, so the pass reads those columns and the
//! time, never the event payloads of compressed chunks.
//!
//! The foreign keys come last. Adding one locks the table it references
//! until this migration's transaction ends, and ingest writes to
//! `error_groups`: it only waits for the check of the backfilled pairs, not
//! for the pass over the events.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS error_group_environments ( \
                 error_group_id INTEGER NOT NULL, \
                 environment_id INTEGER NOT NULL, \
                 first_seen TIMESTAMPTZ NOT NULL, \
                 backfilled BOOLEAN NOT NULL DEFAULT FALSE, \
                 announced BOOLEAN NOT NULL DEFAULT FALSE, \
                 PRIMARY KEY (error_group_id, environment_id))",
        )
        .await?;
        // An event can name a group or environment that no longer exists, or
        // that is another project's: such a pair is left out.
        db.execute_unprepared(
            "INSERT INTO error_group_environments \
                 (error_group_id, environment_id, first_seen, backfilled) \
             SELECT s.error_group_id, s.environment_id, s.first_seen, TRUE \
             FROM ( \
                 SELECT project_id, error_group_id, environment_id, MIN(timestamp) AS first_seen \
                 FROM error_events \
                 WHERE environment_id IS NOT NULL \
                 GROUP BY project_id, error_group_id, environment_id) s \
             JOIN error_groups g ON g.id = s.error_group_id AND g.project_id = s.project_id \
             JOIN environments e ON e.id = s.environment_id AND e.project_id = s.project_id \
             ON CONFLICT DO NOTHING",
        )
        .await?;
        db.execute_unprepared(
            "INSERT INTO error_group_environments \
                 (error_group_id, environment_id, first_seen, backfilled) \
             SELECT id, environment_id, first_seen, TRUE FROM error_groups \
             WHERE environment_id IS NOT NULL \
             ON CONFLICT DO NOTHING",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS idx_error_group_environments_environment \
             ON error_group_environments (environment_id, error_group_id)",
        )
        .await?;
        // A group or environment deleted during the pass would fail the
        // foreign keys. No other can go once the tables are locked.
        db.execute_unprepared("LOCK TABLE error_groups, environments IN SHARE ROW EXCLUSIVE MODE")
            .await?;
        db.execute_unprepared(
            "DELETE FROM error_group_environments p \
             WHERE NOT EXISTS (SELECT 1 FROM error_groups g WHERE g.id = p.error_group_id) \
                OR NOT EXISTS (SELECT 1 FROM environments e WHERE e.id = p.environment_id)",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE error_group_environments \
             ADD CONSTRAINT error_group_environments_error_group_id_fkey \
                 FOREIGN KEY (error_group_id) REFERENCES error_groups(id) ON DELETE CASCADE, \
             ADD CONSTRAINT error_group_environments_environment_id_fkey \
                 FOREIGN KEY (environment_id) REFERENCES environments(id) ON DELETE CASCADE",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Derived from the stored events: running `up` again rebuilds it.
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS error_group_environments")
            .await?;
        Ok(())
    }
}
