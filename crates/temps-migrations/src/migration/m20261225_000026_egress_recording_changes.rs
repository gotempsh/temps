// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! When a workload's outbound connections started (or stopped) being
//! recorded.
//!
//! The opt-in is a column on each kind's own row, which says whether it
//! records, not since when. An allow-list proposed from recorded connections
//! is only as good as the time they cover, so that is kept here: one row per
//! workload of any kind, overwritten by each change. A workload that was
//! already recording has no row: its start is unknown, and reported so.
//!
//! No backfill, and no foreign key (`workload_id` names a row of a
//! different table per kind). An older binary ignores the table; a change
//! it makes leaves `enabled` different from the workload's own column, which
//! reads as an unknown start.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS egress_recording_changes ( \
                     workload_kind TEXT NOT NULL, \
                     workload_id BIGINT NOT NULL, \
                     enabled BOOLEAN NOT NULL, \
                     changed_at TIMESTAMPTZ NOT NULL DEFAULT now(), \
                     PRIMARY KEY (workload_kind, workload_id))",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS egress_recording_changes")
            .await?;
        Ok(())
    }
}
