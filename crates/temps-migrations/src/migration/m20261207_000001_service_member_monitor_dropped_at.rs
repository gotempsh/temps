// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `service_members.monitor_dropped_at`: when Temps force-dropped a
//! PostgreSQL HA data member from its pg_auto_failover monitor because the
//! member was lost with its node and the cluster had no writable primary
//! left to elect without it.
//!
//! A dropped member cannot rejoin as it is: its keeper asks the monitor for
//! a node id the monitor no longer knows, and its data directory may hold
//! WAL the new primary never received. The column lets the node recovery
//! keep such a member marked lost when its node returns, instead of putting
//! it back to `running`, and lets the health verdict say what it is.
//!
//! Nullable with no default: existing rows read NULL (never dropped by this
//! release), and the previous binary, which does not select the column,
//! keeps working after a rollback. No backfill: a drop made by an earlier
//! release left no record to backfill from.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE service_members ADD COLUMN IF NOT EXISTS monitor_dropped_at timestamptz NULL",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE service_members DROP COLUMN IF EXISTS monitor_dropped_at")
            .await?;
        Ok(())
    }
}
