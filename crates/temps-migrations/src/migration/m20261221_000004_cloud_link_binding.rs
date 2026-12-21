// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `cloud_link_binding`: which Temps Cloud link belongs to this database.
//!
//! The Cloud link (its credential and instance identity) lives in the data
//! directory, not in the database, so nothing tied one to the other: a tool
//! given one installation's database and another's data directory would send
//! the first installation's telemetry under the second one's credential. The
//! server records its link's instance identity and origin here whenever it
//! applies the link at startup or completes an enrollment, and the standalone
//! Cloud backfill refuses to send unless the link it loaded matches.
//!
//! Single row (`id = 1`). Empty on existing databases until the server next
//! starts with a linked instance; until then the backfill refuses live sends
//! and says to start the server once. Nothing is backfilled and nothing
//! existing is rewritten. `down` drops the table; the server writes it again
//! on the next start after an upgrade.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS cloud_link_binding (
                    id integer PRIMARY KEY CHECK (id = 1),
                    link_instance_id uuid NOT NULL,
                    backend_url text NOT NULL,
                    recorded_at timestamptz NOT NULL DEFAULT now()
                )",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS cloud_link_binding")
            .await?;
        Ok(())
    }
}
