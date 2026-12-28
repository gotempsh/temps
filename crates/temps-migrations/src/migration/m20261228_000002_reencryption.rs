// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sealing stored values with data keys, and how far it has got
//! (`temps_config::reencryption`).
//!
//! `encryption_data_keys.active_from` says from when on a key seals new values.
//! It lies a little in the future when the key is stored, so every running
//! process has opened the key before the first value names it.
//! `encryption_installation.sealing_from` says the same of the installation, apart
//! from the keys: a key that is gone or not active any more is then an error, and
//! not an installation that has not started.
//!
//! `encryption_progress` has one row per encrypted column. What stands between
//! the work and its end is in it for an administrator to find: `unreadable_rows`
//! are the rows with a value that opens with no key, and `unregistered` marks a
//! column with sealed values that no list of columns has. `old_format_found` is
//! what a later look over finished work found sealed with the installation key. No
//! backfill: nothing is sealed again before an administrator asks for it.
//!
//! `down` refuses while a value may be sealed with a data key: going down and up
//! again would forget that the installation started, and new values would be
//! sealed with the installation key.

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
                     ADD COLUMN IF NOT EXISTS sealing_from timestamptz,
                     ADD COLUMN IF NOT EXISTS reencryption_pass integer NOT NULL DEFAULT 0,
                     ADD COLUMN IF NOT EXISTS reencryption_checked_pass integer NOT NULL DEFAULT 0,
                     ADD COLUMN IF NOT EXISTS reencrypted_at timestamptz,
                     ADD COLUMN IF NOT EXISTS checked_at timestamptz,
                     ADD COLUMN IF NOT EXISTS old_format_found jsonb NOT NULL DEFAULT '[]',
                     ADD COLUMN IF NOT EXISTS old_format_found_at timestamptz;
                 CREATE TABLE IF NOT EXISTS encryption_progress (
                     table_name text NOT NULL,
                     column_name text NOT NULL,
                     cursor text,
                     total bigint,
                     looked_at bigint NOT NULL DEFAULT 0,
                     resealed bigint NOT NULL DEFAULT 0,
                     unreadable bigint NOT NULL DEFAULT 0,
                     unreadable_rows jsonb NOT NULL DEFAULT '[]',
                     unregistered boolean NOT NULL DEFAULT false,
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
                "DO $$ BEGIN
                     IF to_regclass('encryption_data_keys') IS NULL THEN
                         RETURN;
                     END IF;
                     LOCK TABLE encryption_data_keys, encryption_installation
                         IN ACCESS EXCLUSIVE MODE;
                     IF EXISTS (SELECT 1 FROM encryption_data_keys WHERE purpose <> 'derivation')
                         OR EXISTS (SELECT 1 FROM encryption_installation
                                    WHERE to_jsonb(encryption_installation) ->> 'sealing_from'
                                          IS NOT NULL)
                     THEN
                         RAISE EXCEPTION 'cannot undo sealing with data keys: stored values are \
                             encrypted with them and would become unreadable';
                     END IF;
                 END $$;
                 DROP TABLE IF EXISTS encryption_progress;
                 ALTER TABLE IF EXISTS encryption_installation
                     DROP COLUMN IF EXISTS sealing_from,
                     DROP COLUMN IF EXISTS reencryption_pass,
                     DROP COLUMN IF EXISTS reencryption_checked_pass,
                     DROP COLUMN IF EXISTS reencrypted_at,
                     DROP COLUMN IF EXISTS checked_at,
                     DROP COLUMN IF EXISTS old_format_found,
                     DROP COLUMN IF EXISTS old_format_found_at;
                 ALTER TABLE IF EXISTS encryption_data_keys
                     DROP COLUMN IF EXISTS active_from;",
            )
            .await?;
        Ok(())
    }
}
