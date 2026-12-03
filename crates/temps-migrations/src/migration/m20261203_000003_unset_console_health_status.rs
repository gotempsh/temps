// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stop reading the 200 the console stored as a choice.
//!
//! The project's deployment settings had no field for the health status code,
//! yet saving them wrote `health.status: 200` every time. Left in place it
//! would keep those projects on "only 200", which nobody chose. This removes
//! it, which makes the code unset and gives the probe the default (any
//! response below 500) from the next deployment on.
//!
//! Only a project's `health` object the console can have written is touched:
//! status 200, 3 retries, and the fixed timing it writes for a probe type
//! whose timing it does not show. Every other code, an object with any other
//! value in those fields, and every environment override (which the console
//! never wrote) keep their status. An object identical to the console's that
//! came from the API is indistinguishable and is unset too; setting
//! `accepted_statuses` to `["200"]` restores it.
//!
//! Down changes nothing: the previous binary reads an unset status as 200,
//! which is what was removed.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "UPDATE projects \
                 SET deployment_config = deployment_config #- '{health,status}' \
                 WHERE deployment_config->'health' @> '{\"status\": 200, \"retries\": 3}'::jsonb \
                   AND (deployment_config->'health'->>'type' IN ('tcp', 'exec') \
                        OR deployment_config->'health' @> '{\"timeout\": 5, \"interval\": 30}'::jsonb)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}
