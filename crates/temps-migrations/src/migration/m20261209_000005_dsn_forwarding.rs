// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `project_dsns.forward_dsn_encrypted`: another Sentry-compatible DSN this
//! DSN's envelopes are forwarded to, encrypted at rest because it holds the
//! other tracker's key. `NULL`, the default, forwards nothing.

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
                "ALTER TABLE project_dsns ADD COLUMN IF NOT EXISTS forward_dsn_encrypted text;",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE project_dsns DROP COLUMN IF EXISTS forward_dsn_encrypted;",
            )
            .await?;
        Ok(())
    }
}
