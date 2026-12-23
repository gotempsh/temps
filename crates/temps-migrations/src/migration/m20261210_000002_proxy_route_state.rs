// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Route changes a separate proxy process has applied.
//!
//! In the split topology (`temps serve --role=console` plus `temps proxy`)
//! the proxy reloads its routes in its own process. Retiring a replica used
//! to wait only for the reload of the process that retired it, then stop the
//! container, while the separate proxy could still be routing to it: it
//! learns of the change only from a PostgreSQL `NOTIFY`, which is not
//! replayed to a session that was reconnecting.
//!
//! - `route_change_seq` numbers route changes. Code that retires replicas
//!   takes the next value after its change has committed.
//! - `proxy_route_state` has one row per running `temps proxy` process: the
//!   highest change it has applied (read from the sequence before the reload
//!   that applied it) and a heartbeat. Retiring a replica waits until every
//!   process with a recent heartbeat has applied its change, and each proxy
//!   compares its applied change with the sequence every few seconds, so a
//!   missed `NOTIFY` is recovered without waiting for the idle reload.
//!
//! Additive: a new sequence and a new table, nothing existing changes. An
//! install with no separate proxy process never writes a row, so retiring a
//! replica there waits for nothing more than before. Rows are per process
//! and disposable; `down` drops both objects.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "CREATE SEQUENCE IF NOT EXISTS route_change_seq AS BIGINT START WITH 1 MINVALUE 1",
        )
        .await?;
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS proxy_route_state (
                process_id UUID PRIMARY KEY,
                hostname TEXT NOT NULL,
                pid BIGINT NOT NULL,
                applied_change BIGINT NOT NULL DEFAULT 0,
                started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                heartbeat_at TIMESTAMPTZ NOT NULL DEFAULT now()
            )",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("DROP TABLE IF EXISTS proxy_route_state")
            .await?;
        db.execute_unprepared("DROP SEQUENCE IF EXISTS route_change_seq")
            .await?;
        Ok(())
    }
}
