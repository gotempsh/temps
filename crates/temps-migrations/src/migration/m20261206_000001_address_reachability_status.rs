// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "Can visitors get to it?" becomes a status of its own, beside the uptime
//! monitor's "does the app answer?".
//!
//! - `reachability_transitions`: one row each time an address of an
//!   environment changes between `reachable` and `not_reachable`, with the
//!   state it left (`from_state`, `NULL` the first time it was judged). The
//!   newest row of an address is its current state, which is how the server
//!   knows after a restart that a route which was reachable broke, and raises
//!   one alarm for it. Only addresses a way in was set up for are recorded,
//!   and the service keeps the newest row of each plus 90 days of history, so
//!   the table grows with changes, not with checks. It starts empty: nothing
//!   was recorded before this migration, so there is nothing to backfill.
//! - `status_page_monitors.counts_unreachable`: whether a component on a
//!   public status page shows an outage while visitors cannot reach its
//!   environment. A managed monitor used to probe the address visitors use and
//!   so reported a broken route as down; it now asks this server's own proxy
//!   whether the app answers. Which monitors probed which way was never
//!   stored, so the column is `true` for every managed environment monitor
//!   already on a page (their pages keep showing a broken route as an outage
//!   until their owner decides otherwise) and `false` for everything else.
//!   `status_page_monitors` holds one row per component of a status page, so
//!   the backfill touches a handful of rows.
//!
//! Both changes are additive: the previous binary ignores the table and the
//! column. Down drops them; the transition history is not restored by a
//! later `up`.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS reachability_transitions ( \
               id BIGSERIAL PRIMARY KEY, \
               environment_id INTEGER NOT NULL REFERENCES environments(id) ON DELETE CASCADE, \
               address TEXT NOT NULL, \
               way_in TEXT, \
               from_state TEXT CHECK (from_state IN ('reachable', 'not_reachable')), \
               state TEXT NOT NULL CHECK (state IN ('reachable', 'not_reachable')), \
               reason TEXT NOT NULL, \
               at TIMESTAMPTZ NOT NULL DEFAULT now() \
             )",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS idx_reachability_transitions_latest \
             ON reachability_transitions (environment_id, address, at DESC, id DESC)",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE status_page_monitors \
             ADD COLUMN IF NOT EXISTS counts_unreachable BOOLEAN NOT NULL DEFAULT false",
        )
        .await?;
        db.execute_unprepared(
            "UPDATE status_page_monitors spm SET counts_unreachable = true \
             FROM status_monitors sm \
             WHERE sm.id = spm.monitor_id AND sm.is_managed AND sm.check_kind = 'environment' \
               AND NOT spm.counts_unreachable",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE status_page_monitors DROP COLUMN IF EXISTS counts_unreachable",
        )
        .await?;
        db.execute_unprepared("DROP TABLE IF EXISTS reachability_transitions")
            .await?;
        Ok(())
    }
}
