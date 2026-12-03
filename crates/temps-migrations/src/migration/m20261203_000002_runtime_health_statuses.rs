// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which HTTP status codes a runtime probe accepts, and which it got.
//!
//! - `runtime_health_revisions.accepted_statuses`: the JSON list of codes,
//!   classes and ranges a deployment's HTTP probe accepts; `[]` is the
//!   default, any response below 500. `NULL` on a revision stored before this
//!   migration, whose one code in `configuration` still applies (or the
//!   default, when nothing was configured for it). A column rather than a
//!   `configuration` key because the previous binary refuses unknown keys
//!   there and must keep working with this schema.
//! - `runtime_health_assignments.http_status`: the code the latest accepted
//!   check was answered with, `NULL` without an answer.
//! - `runtime_health_assignments.detail`: that check in words when the code is
//!   why it is not healthy ("HTTP 401, accepted 2xx"). Never output of the
//!   application.
//!
//! All are nullable columns without a default, so only the catalog changes and
//! no backfill is needed.
//!
//! Down drops them: probes go back to the one code in `configuration`, which
//! for a list is the 2xx code nodes compare with.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE runtime_health_revisions \
                     ADD COLUMN IF NOT EXISTS accepted_statuses JSONB \
                         CHECK (jsonb_typeof(accepted_statuses) = 'array'); \
                 ALTER TABLE runtime_health_assignments \
                     ADD COLUMN IF NOT EXISTS http_status SMALLINT, \
                     ADD COLUMN IF NOT EXISTS detail TEXT CHECK (length(detail) <= 512)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE runtime_health_assignments \
                     DROP COLUMN IF EXISTS detail, \
                     DROP COLUMN IF EXISTS http_status; \
                 ALTER TABLE runtime_health_revisions \
                     DROP COLUMN IF EXISTS accepted_statuses",
            )
            .await?;
        Ok(())
    }
}
