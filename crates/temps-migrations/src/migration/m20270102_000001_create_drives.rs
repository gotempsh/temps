// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Drives: a directory backed by a prefix of an S3 source's bucket, which
//! several workloads on several nodes mount at the same time.
//!
//! Two tables, both new, so nothing is backfilled:
//!
//! - `drives`: the resource. It is not owned by one workload (unlike
//!   `workload_volumes`, which belong to one environment or service and live
//!   on one node), so it has its own table. `prefix` is derived by the
//!   server from the source's `bucket_path` and the drive's `public_id`; a
//!   caller never chooses it, so a drive can never expose other data held in
//!   the same bucket. `user_id` becomes NULL when the owner is deleted: the
//!   files stay in the bucket and the drive stays visible to administrators.
//!   The source cannot be deleted while a drive stores its files there.
//! - `drive_attachments`: which workload mounts which drive, where, and
//!   whether read-only. `workload_kind`/`workload_id` are a
//!   `temps_workload::WorkloadRef`, not a foreign key, because the workload
//!   is a row of whichever product owns that kind. A drive cannot be deleted
//!   while it is attached.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS drives (
        id BIGSERIAL PRIMARY KEY,
        public_id TEXT NOT NULL,
        name TEXT NOT NULL,
        user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,
        s3_source_id INTEGER NOT NULL REFERENCES s3_sources(id) ON DELETE RESTRICT,
        prefix TEXT NOT NULL,
        created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
        updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
        CONSTRAINT drives_name_valid CHECK (name ~ '^[a-z0-9][a-z0-9_.-]{1,63}$'),
        CONSTRAINT drives_prefix_valid CHECK (prefix <> '' AND prefix !~ '(^|/)\\.\\.?(/|$)')
    )",
    "CREATE UNIQUE INDEX IF NOT EXISTS drives_public_id ON drives (public_id)",
    "CREATE UNIQUE INDEX IF NOT EXISTS drives_user_name ON drives (user_id, name)",
    "CREATE INDEX IF NOT EXISTS drives_s3_source ON drives (s3_source_id)",
    "CREATE TABLE IF NOT EXISTS drive_attachments (
        id BIGSERIAL PRIMARY KEY,
        drive_id BIGINT NOT NULL REFERENCES drives(id) ON DELETE RESTRICT,
        workload_kind TEXT NOT NULL,
        workload_id BIGINT NOT NULL,
        mount_path TEXT NOT NULL,
        read_only BOOLEAN NOT NULL DEFAULT FALSE,
        created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
        CONSTRAINT drive_attachments_kind_valid
            CHECK (workload_kind IN ('deployment', 'sandbox', 'service', 'function', 'job')),
        CONSTRAINT drive_attachments_path_valid CHECK (mount_path LIKE '/%')
    )",
    "CREATE UNIQUE INDEX IF NOT EXISTS drive_attachments_once
        ON drive_attachments (workload_kind, workload_id, drive_id)",
    "CREATE INDEX IF NOT EXISTS drive_attachments_drive ON drive_attachments (drive_id)",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for statement in UP {
            db.execute_unprepared(statement).await?;
        }
        Ok(())
    }

    /// Drops both tables. The files of every drive stay in their bucket;
    /// only the record of which prefix was which drive is lost.
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("DROP TABLE IF EXISTS drive_attachments")
            .await?;
        db.execute_unprepared("DROP TABLE IF EXISTS drives").await?;
        Ok(())
    }
}
