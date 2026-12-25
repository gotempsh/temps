// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a recorded address was open from the internet.
//!
//! Temps now opens an address from its own server when DNS points it at a
//! private network, and calls it reachable there. A public address that DNS
//! moves inside is a break for its visitors even while it opens on that
//! network, so the alarm has to know that the address was public once:
//! `reachability_transitions.extent` says so (`internet`) on the row that
//! holds an address's current state.
//!
//! Nullable, with no backfill: `NULL` is "recorded before this version".
//! Such a row is marked the next time its address is judged reachable from
//! the internet, and until then it raises no new alarm, so an upgrade does
//! not announce addresses that were moved inside long ago. Additive: the
//! previous binary ignores the column.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE reachability_transitions \
                 ADD COLUMN IF NOT EXISTS extent TEXT \
                 CHECK (extent IN ('internet', 'network', 'this_computer'))",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE reachability_transitions DROP COLUMN IF EXISTS extent")
            .await?;
        Ok(())
    }
}
