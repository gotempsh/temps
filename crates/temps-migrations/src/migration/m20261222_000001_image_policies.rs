// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which images this server may run, and the exact image each deployment runs.
//!
//! - `image_policies` holds one optional row for the whole server
//!   (`environment_id IS NULL`) and one optional row per environment. No row
//!   means no restriction, so an upgrade changes nothing. A table rather than
//!   columns on `environments`: the server-wide row has no environment to
//!   live on, and an environment can only add to it. `revision` starts at 1
//!   and grows with every change, so that a write based on a stale read is
//!   refused.
//! - `deployments.resolved_image` is the image reference with the digest a
//!   deployment runs (`registry/repository@sha256:…`). `image_name` keeps the
//!   reference that was asked for, tag included. `NULL` for deployments made
//!   before this column, and for images built or uploaded here, which have no
//!   registry digest.
//!
//! The previous binary ignores both: after a binary rollback nothing is
//! restricted any more, and the rows are still there for the next upgrade.
//! `down` drops them.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = r#"
CREATE TABLE IF NOT EXISTS image_policies (
    id SERIAL PRIMARY KEY,
    environment_id INTEGER NULL REFERENCES environments(id) ON DELETE CASCADE,
    require_digest BOOLEAN NOT NULL DEFAULT false,
    revision INTEGER NOT NULL DEFAULT 1,
    updated_by INTEGER NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS image_policies_environment
    ON image_policies (environment_id) WHERE environment_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS image_policies_server
    ON image_policies ((environment_id IS NULL)) WHERE environment_id IS NULL;
ALTER TABLE deployments ADD COLUMN IF NOT EXISTS resolved_image TEXT NULL;
"#;

const DOWN: &str = r#"
ALTER TABLE deployments DROP COLUMN IF EXISTS resolved_image;
DROP TABLE IF EXISTS image_policies;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN).await?;
        Ok(())
    }
}
