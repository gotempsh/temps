// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! When stopped-sandbox retention started counting on this instance.
//!
//! The retention (`agent_sandbox.stopped_sandbox_retention_days`, 7 days by
//! default) destroys ephemeral sandboxes stopped for longer than the period.
//! Without a starting point, the first pass after the upgrade that introduced
//! it would destroy every ephemeral sandbox already stopped for more than a
//! week, with no warning and no chance to change the setting first. The one
//! row written here records when this migration ran: a sandbox is never
//! destroyed before a full retention period has passed since then, so every
//! sandbox existing at the upgrade gets the whole period from it. On a fresh
//! install the row is the install time, which changes nothing.
//!
//! `clock_timestamp()`, not `now()`: an upgrade runs its pending migrations
//! in one transaction, and `now()` is when that transaction began, which a
//! long earlier migration would move before this one.
//!
//! A single-row table rather than a column on `sandboxes`: the starting point
//! is one instant for the whole instance, not per sandbox. `down` drops the
//! table; the only thing lost is that instant.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS sandbox_retention_clock (
                    id integer PRIMARY KEY DEFAULT 1 CHECK (id = 1),
                    started_at timestamptz NOT NULL DEFAULT clock_timestamp()
                );
                INSERT INTO sandbox_retention_clock (id) VALUES (1)
                ON CONFLICT (id) DO NOTHING",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS sandbox_retention_clock")
            .await?;
        Ok(())
    }
}
