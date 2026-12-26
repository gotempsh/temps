// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sealing stored values with data keys, and how far it has got
//! (`temps_config::reencryption`).
//!
//! `encryption_data_keys.active_from` says from when on a key seals new values.
//! It lies a little in the future when the key is stored, so every running
//! process has opened the key before the first value names it.
//!
//! `encryption_progress` has one row per encrypted column. No backfill: nothing
//! is sealed again before an administrator asks for it.
//!
//! `down` only removes these. `m20261225_000029_encryption_data_keys` is what
//! refuses to go while a value may be sealed with a data key.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE encryption_data_keys
                     ADD COLUMN IF NOT EXISTS active_from timestamptz;
                 ALTER TABLE encryption_installation
                     ADD COLUMN IF NOT EXISTS reencryption_pass integer NOT NULL DEFAULT 0,
                     ADD COLUMN IF NOT EXISTS reencrypted_at timestamptz;
                 CREATE TABLE IF NOT EXISTS encryption_progress (
                     table_name text NOT NULL,
                     column_name text NOT NULL,
                     cursor text,
                     total bigint,
                     looked_at bigint NOT NULL DEFAULT 0,
                     resealed bigint NOT NULL DEFAULT 0,
                     unreadable bigint NOT NULL DEFAULT 0,
                     finished_at timestamptz,
                     updated_at timestamptz NOT NULL DEFAULT now(),
                     PRIMARY KEY (table_name, column_name)
                 );",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "DROP TABLE IF EXISTS encryption_progress;
                 ALTER TABLE IF EXISTS encryption_installation
                     DROP COLUMN IF EXISTS reencryption_pass,
                     DROP COLUMN IF EXISTS reencrypted_at;
                 ALTER TABLE IF EXISTS encryption_data_keys
                     DROP COLUMN IF EXISTS active_from;",
            )
            .await?;
        Ok(())
    }
}
