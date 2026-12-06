// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Person deletion jobs (ADR-126 D3).
//!
//! Deleting a person removes every visitor that carries their `user_id`,
//! those visitors' events and replays. That can be many rows on compressed
//! hypertables, so it runs as a background job in committed batches and the
//! request only queues it. One row per request records what was asked for,
//! how far the job got and why it failed, so a data-subject request can be
//! shown to be done.
//!
//! The row never stores the user id it deletes: `user_id_sha256` is enough to
//! find visitors identified later, and keeping the id would keep the very
//! personal data the request asked to remove. `visitor_ids` is the set
//! resolved when the request was made.
//!
//! A new table, so existing rows are unaffected and no backfill is needed.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS analytics_person_deletions (
    id               SERIAL PRIMARY KEY,
    project_id       INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    subject_kind     TEXT NOT NULL CHECK (subject_kind IN ('user_id', 'visitor')),
    user_id_sha256   TEXT NULL,
    visitor_ids      INTEGER[] NOT NULL DEFAULT '{}',
    status           TEXT NOT NULL DEFAULT 'pending'
                     CHECK (status IN ('pending', 'running', 'completed', 'failed')),
    visitors_deleted INTEGER NOT NULL DEFAULT 0,
    events_deleted   BIGINT NOT NULL DEFAULT 0,
    replays_deleted  INTEGER NOT NULL DEFAULT 0,
    attempts         INTEGER NOT NULL DEFAULT 0,
    last_error       TEXT NULL,
    lease_until      TIMESTAMPTZ NULL,
    requested_by     INTEGER NULL REFERENCES users(id) ON DELETE SET NULL,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at       TIMESTAMPTZ NULL,
    completed_at     TIMESTAMPTZ NULL,
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((subject_kind = 'user_id') = (user_id_sha256 IS NOT NULL))
);

CREATE INDEX IF NOT EXISTS idx_analytics_person_deletions_project_created
    ON analytics_person_deletions (project_id, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_analytics_person_deletions_open
    ON analytics_person_deletions (created_at)
    WHERE status IN ('pending', 'running');
"#;

pub(crate) const DOWN_SQL: &str = r#"
DROP INDEX IF EXISTS idx_analytics_person_deletions_open;
DROP INDEX IF EXISTS idx_analytics_person_deletions_project_created;
DROP TABLE IF EXISTS analytics_person_deletions;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    /// Drops the job history. The deletions it records already happened and
    /// cannot be undone; only the record of them is lost.
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN_SQL).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_job_row_cannot_hold_a_user_id_in_clear() {
        assert!(UP_SQL.contains("user_id_sha256"));
        assert!(!UP_SQL.contains(" user_id "));
        assert!(UP_SQL.contains("ON DELETE CASCADE"));
    }

    #[test]
    fn down_removes_everything_up_creates() {
        for name in [
            "analytics_person_deletions",
            "idx_analytics_person_deletions_open",
            "idx_analytics_person_deletions_project_created",
        ] {
            assert!(UP_SQL.contains(name), "{name}");
            assert!(DOWN_SQL.contains(name), "{name}");
        }
    }
}
