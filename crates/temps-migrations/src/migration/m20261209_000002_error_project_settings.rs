// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-project error tracking settings, one row per project that changed
//! one, starting with auto-resolve.
//!
//! - `auto_resolve_after_hours`: resolve an unresolved issue that has had no
//!   event for this many hours (1 hour to 30 days); `NULL`, the default, is
//!   off. A row only exists once a project changes a setting, so the
//!   background pass reads the few projects that opted in.
//! - The pass finds a project's inactive unresolved issues through an index
//!   on `error_groups (project_id, status, last_seen)`, which is not built
//!   here: a plain `CREATE INDEX` in this transaction would stop every write
//!   to `error_groups` for the whole scan. `temps_schema` builds it
//!   concurrently after boot, with the other indexes of busy tables.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS error_project_settings (
                     project_id integer PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
                     auto_resolve_after_hours integer
                         CHECK (auto_resolve_after_hours BETWEEN 1 AND 720),
                     created_at timestamptz NOT NULL DEFAULT NOW(),
                     updated_at timestamptz NOT NULL DEFAULT NOW()
                 );",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "DROP TABLE IF EXISTS error_project_settings;",
            )
            .await?;
        Ok(())
    }
}
