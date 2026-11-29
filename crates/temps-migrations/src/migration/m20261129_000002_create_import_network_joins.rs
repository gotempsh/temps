// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A record of each network attachment an import makes before its service is
//! registered.
//!
//! A containerized control plane verifies an imported database over the
//! workload network, so the import joins the container to it first. The
//! service row commits only afterwards; a control plane that stops in
//! between used to leave an unregistered database reachable from every
//! workload, with nothing left to say the attachment was the import's. The
//! row is written before the connect (`endpoint_id` empty), completed with the
//! endpoint Docker created, and deleted once the service is registered or the
//! attachment undone. At startup a leftover row is undone only when the
//! container's endpoint on that network is still the one recorded: a later
//! attachment (an operator's) has another endpoint ID and is left alone.
//!
//! A new table with no existing rows: nothing to backfill. `down` drops it,
//! losing only records of imports interrupted before the downgrade.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS import_network_joins (
                    container_id TEXT PRIMARY KEY,
                    network TEXT NOT NULL,
                    endpoint_id TEXT,
                    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
                )",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS import_network_joins")
            .await?;
        Ok(())
    }
}
