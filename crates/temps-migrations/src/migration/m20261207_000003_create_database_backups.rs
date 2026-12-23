// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Backups of one project's own database on a shared server.
//!
//! Several projects can each have their own database on one PostgreSQL or
//! MariaDB service. The whole-server backups in `backups` hold every one of
//! those databases, so they cannot be handed to one project's members. These
//! three tables hold logical dumps of a single database instead, owned by the
//! project whose link gives it that database:
//!
//! - `database_backup_schedules`: how often a project's database is dumped
//!   and how long each dump is kept. One per project, service and database.
//!   `authorized_project_ids` are the other projects sharing the database
//!   whose permission was checked when the schedule was made; a run is
//!   refused once the database is shared with any project outside them.
//! - `database_backups`: one dump each, stored in the instance's backup
//!   storage (`s3_sources`). At most one is pending or running per database
//!   (partial unique index), so two runs never dump the same database at once.
//! - `database_restores`: a dump loaded into a database on the same server,
//!   by default a new one. At most one is pending or running per target
//!   database.
//!
//! Separate tables rather than rows in `backups`: a whole-server restore
//! reads `backups`, and a single-database dump must never be offered there.
//! New tables only, so the previous binary runs against this schema.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS database_backup_schedules (
                id serial PRIMARY KEY,
                project_id integer NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                service_id integer NOT NULL REFERENCES external_services(id) ON DELETE CASCADE,
                database_name varchar(255) NOT NULL,
                cron_expression varchar(255) NOT NULL,
                retention_days integer NOT NULL CHECK (retention_days > 0),
                enabled boolean NOT NULL DEFAULT true,
                authorized_project_ids integer[] NOT NULL DEFAULT ARRAY[]::integer[],
                next_run_at timestamptz,
                last_run_at timestamptz,
                created_by integer,
                created_at timestamptz NOT NULL DEFAULT now(),
                updated_at timestamptz NOT NULL DEFAULT now()
            )",
        )
        .await?;
        db.execute_unprepared(
            "CREATE UNIQUE INDEX IF NOT EXISTS database_backup_schedules_target_uidx
                ON database_backup_schedules (project_id, service_id, database_name)",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS database_backup_schedules_due_idx
                ON database_backup_schedules (next_run_at) WHERE enabled",
        )
        .await?;

        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS database_backups (
                id serial PRIMARY KEY,
                project_id integer NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                service_id integer NOT NULL REFERENCES external_services(id) ON DELETE CASCADE,
                database_name varchar(255) NOT NULL,
                engine varchar(32) NOT NULL,
                format varchar(32) NOT NULL,
                status varchar(32) NOT NULL,
                trigger varchar(32) NOT NULL,
                schedule_id integer REFERENCES database_backup_schedules(id) ON DELETE SET NULL,
                s3_source_id integer REFERENCES s3_sources(id) ON DELETE SET NULL,
                s3_key text,
                size_bytes bigint,
                error_message text,
                expires_at timestamptz,
                created_by integer,
                created_at timestamptz NOT NULL DEFAULT now(),
                started_at timestamptz,
                finished_at timestamptz,
                deletion_claimed_at timestamptz
            )",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS database_backups_project_idx
                ON database_backups (project_id, created_at DESC)",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS database_backups_schedule_idx
                ON database_backups (schedule_id, created_at) WHERE schedule_id IS NOT NULL",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS database_backups_expiry_idx
                ON database_backups (expires_at) WHERE expires_at IS NOT NULL",
        )
        .await?;
        // Abandoned deletes, found by retention without reading the history.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS database_backups_deleting_idx
                ON database_backups (deletion_claimed_at) WHERE status = 'deleting'",
        )
        .await?;
        db.execute_unprepared(
            "CREATE UNIQUE INDEX IF NOT EXISTS database_backups_one_active_uidx
                ON database_backups (service_id, database_name)
                WHERE status IN ('pending', 'running')",
        )
        .await?;

        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS database_restores (
                id serial PRIMARY KEY,
                project_id integer NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                service_id integer NOT NULL REFERENCES external_services(id) ON DELETE CASCADE,
                backup_id integer REFERENCES database_backups(id) ON DELETE SET NULL,
                source_database varchar(255) NOT NULL,
                target_database varchar(255) NOT NULL,
                overwrite boolean NOT NULL DEFAULT false,
                status varchar(32) NOT NULL,
                error_message text,
                created_by integer,
                created_at timestamptz NOT NULL DEFAULT now(),
                started_at timestamptz,
                finished_at timestamptz
            )",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS database_restores_project_idx
                ON database_restores (project_id, created_at DESC)",
        )
        .await?;
        db.execute_unprepared(
            "CREATE UNIQUE INDEX IF NOT EXISTS database_restores_one_active_uidx
                ON database_restores (service_id, target_database)
                WHERE status IN ('pending', 'running')",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // The dumps themselves stay in the backup storage; only Temps' record
        // of them goes, which is the shape before this migration.
        let db = manager.get_connection();
        db.execute_unprepared("DROP TABLE IF EXISTS database_restores")
            .await?;
        db.execute_unprepared("DROP TABLE IF EXISTS database_backups")
            .await?;
        db.execute_unprepared("DROP TABLE IF EXISTS database_backup_schedules")
            .await?;
        Ok(())
    }
}
