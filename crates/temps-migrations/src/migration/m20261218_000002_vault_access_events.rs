// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `vault_access_events`: one row per request a sandbox made through the
//! credential proxy (ADR-130 §4).
//!
//! The data plane emits an audit event for every brokered, refused or
//! tunnelled request. Until now the control plane reduced each batch to one
//! log line of counts; this table keeps the events, resolved to the sandbox,
//! project, access session, grant, service and vault they belong to.
//!
//! - **No foreign keys.** The log is history: deleting a sandbox, a session or
//!   a vault must not delete what it did. `consumer_id` is the deterministic
//!   `consumer_sandbox_<id>` ADR-131 uses, so an old row still says who it was.
//! - **Idempotent writes.** `(event_id, at)` is unique (TimescaleDB requires
//!   the partition column in every unique index), and the writer inserts with
//!   `ON CONFLICT DO NOTHING`, so a retried batch does not double-count.
//! - **No secrets.** There is no column for headers, bodies or query strings;
//!   `path` is the request path without its query, and `detail` holds only an
//!   allowlist of keys the writer copies (reason, request and credential IDs,
//!   rate-limit figures).
//! - **Bounded.** A hypertable with one-day chunks and a 30-day retention
//!   policy. Both are guarded on the extension, so plain PostgreSQL still gets
//!   a working (unpartitioned, unexpiring) table.
//!
//! `down` drops the table and the history in it: it is a log with a 30-day
//! lifetime, and nothing else references it.

use sea_orm::DatabaseBackend;
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.get_database_backend() != DatabaseBackend::Postgres {
            return Ok(());
        }
        let db = manager.get_connection();
        db.execute_unprepared(
            r#"
CREATE TABLE IF NOT EXISTS vault_access_events (
    at          TIMESTAMPTZ NOT NULL,
    event_id    TEXT        NOT NULL,
    action      TEXT        NOT NULL,
    outcome     TEXT        NOT NULL,
    consumer_id TEXT,
    project_id  INT4,
    sandbox_id  INT4,
    session_id  TEXT,
    grant_id    TEXT,
    service_id  TEXT,
    vault_id    TEXT,
    method      TEXT,
    host        TEXT,
    path        TEXT,
    status      INT2,
    duration_ms INT8,
    detail      JSONB       NOT NULL DEFAULT '{}'::jsonb
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_vault_access_events_event
    ON vault_access_events (event_id, at);
CREATE INDEX IF NOT EXISTS idx_vault_access_events_vault_at
    ON vault_access_events (vault_id, at DESC);
CREATE INDEX IF NOT EXISTS idx_vault_access_events_consumer_at
    ON vault_access_events (consumer_id, at DESC);
CREATE INDEX IF NOT EXISTS idx_vault_access_events_sandbox_at
    ON vault_access_events (sandbox_id, at DESC);
-- Gap rows show in every scoped view: the scoped queries read them apart,
-- through this index, instead of scanning the whole history for them.
CREATE INDEX IF NOT EXISTS idx_vault_access_events_gaps_at
    ON vault_access_events (at DESC) WHERE action = 'access_log.dropped';
"#,
        )
        .await?;

        db.execute_unprepared(
            r#"
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'timescaledb') THEN
        RAISE NOTICE 'timescaledb extension not installed; vault_access_events stays a plain table';
        RETURN;
    END IF;
    -- The default (at DESC) index serves the unfiltered, newest-first list.
    PERFORM create_hypertable(
        'vault_access_events', 'at',
        chunk_time_interval => INTERVAL '1 day',
        if_not_exists       => TRUE
    );
    PERFORM add_retention_policy('vault_access_events', INTERVAL '30 days', if_not_exists => TRUE);
END $$;
"#,
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.get_database_backend() != DatabaseBackend::Postgres {
            return Ok(());
        }
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS vault_access_events CASCADE")
            .await?;
        Ok(())
    }
}
