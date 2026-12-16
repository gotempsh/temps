// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-project thresholds of the N+1 query detector, on the project's
//! error-tracking settings row:
//!
//! - `n_plus_one_min_repeats`: iterations in a row that make a loop an N+1
//!   (2 to 100, default 5);
//! - `n_plus_one_min_total_ms`: the loop's queries must add up to this many
//!   milliseconds (0 to 60,000, default 50), so fast batches are not
//!   reported.
//!
//! A project without a row uses the defaults.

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
                "ALTER TABLE error_project_settings
                     ADD COLUMN IF NOT EXISTS n_plus_one_min_repeats integer NOT NULL DEFAULT 5
                         CHECK (n_plus_one_min_repeats BETWEEN 2 AND 100),
                     ADD COLUMN IF NOT EXISTS n_plus_one_min_total_ms integer NOT NULL DEFAULT 50
                         CHECK (n_plus_one_min_total_ms BETWEEN 0 AND 60000);",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE error_project_settings
                     DROP COLUMN IF EXISTS n_plus_one_min_repeats,
                     DROP COLUMN IF EXISTS n_plus_one_min_total_ms;",
            )
            .await?;
        Ok(())
    }
}
