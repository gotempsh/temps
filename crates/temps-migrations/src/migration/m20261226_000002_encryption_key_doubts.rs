// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One row while the server's encryption key does not open the stored secrets
//! (`temps_config::installation_key_doubt`). It keeps the values that showed it,
//! so what is encrypted with that key later is not taken as proof that it is
//! the right one.
//!
//! No backfill: the next start judges the key. Without the table an older
//! release goes on as before.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS encryption_key_doubts (
                     id integer PRIMARY KEY CHECK (id = 1),
                     key_refs jsonb NOT NULL,
                     judged_by jsonb NOT NULL,
                     unopened_columns jsonb NOT NULL,
                     values_opened integer NOT NULL,
                     values_tried integer NOT NULL,
                     noted_at timestamptz NOT NULL DEFAULT now(),
                     last_start_at timestamptz NOT NULL DEFAULT now()
                 )",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS encryption_key_doubts")
            .await?;
        Ok(())
    }
}
