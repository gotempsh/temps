// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The backup Temps makes before data keys seal anything, values that open with
//! no key and that a person decided about, and that sealing has begun
//! (`temps_config::data_keys`).
//!
//! - `encryption_start_backups` has one row for each time somebody asked for data
//!   keys: at most one is running. The row of the backup in use says where its
//!   file is and what was found in it. The dump leaves these rows out, so a
//!   database restored from it does not know the file and never deletes it.
//! - `encryption_accepted_values` names values by their row and a digest of the
//!   stored text: another text in the same place is not accepted.
//! - `encryption_installation.sealing_began_at` is set once, by the first process
//!   that seals with data keys. From then on the time in `sealing_from` decides
//!   nothing any more, so a clock that is set back cannot bring the installation
//!   key back.
//!
//! `down` refuses once data keys were started, as `m20261226_000001` does.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE encryption_installation
                     ADD COLUMN IF NOT EXISTS sealing_began_at timestamptz;
                 CREATE TABLE IF NOT EXISTS encryption_start_backups (
                     id uuid PRIMARY KEY,
                     state text NOT NULL
                         CHECK (state IN ('running', 'failed', 'kept', 'deleted')),
                     requested_by integer,
                     host text NOT NULL,
                     path text NOT NULL,
                     size_bytes bigint,
                     tables bigint,
                     rows bigint,
                     sealed_values bigint,
                     problem text,
                     own_backup_allowed boolean NOT NULL DEFAULT false,
                     created_at timestamptz NOT NULL DEFAULT now(),
                     updated_at timestamptz NOT NULL DEFAULT now(),
                     finished_at timestamptz,
                     deleted_at timestamptz
                 );
                 CREATE UNIQUE INDEX IF NOT EXISTS encryption_start_backups_one_running
                     ON encryption_start_backups (state) WHERE state = 'running';
                 CREATE TABLE IF NOT EXISTS encryption_accepted_values (
                     table_name text NOT NULL,
                     column_name text NOT NULL,
                     row_key text NOT NULL,
                     value_digest text NOT NULL,
                     accepted_by integer,
                     accepted_at timestamptz NOT NULL DEFAULT now(),
                     PRIMARY KEY (table_name, column_name, row_key)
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
                     IF to_regclass('encryption_installation') IS NOT NULL THEN
                         LOCK TABLE encryption_installation IN ACCESS EXCLUSIVE MODE;
                         IF EXISTS (SELECT 1 FROM encryption_installation
                                    WHERE to_jsonb(encryption_installation) ->> 'sealing_from'
                                          IS NOT NULL)
                         THEN
                             RAISE EXCEPTION 'cannot undo sealing with data keys: stored values \
                                 are encrypted with them and would become unreadable';
                         END IF;
                     END IF;
                 END $$;
                 DROP TABLE IF EXISTS encryption_accepted_values;
                 DROP TABLE IF EXISTS encryption_start_backups;
                 ALTER TABLE IF EXISTS encryption_installation
                     DROP COLUMN IF EXISTS sealing_began_at;",
            )
            .await?;
        Ok(())
    }
}
