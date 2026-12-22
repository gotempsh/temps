// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `network_policy_settings.project_isolation` (ADR-020 WS-3.2): what the
//! nodes do about traffic between workloads of different projects.
//!
//! `off` (the default, today's behaviour), `observe` (listed, passes) or
//! `enforce` (refused). On the settings row next to the other instance-wide
//! network policy setting: it configures the instance, and what each node
//! makes of it follows from the node's own `network_policy_mode`.
//!
//! A binary rolled back past this migration reads the row without the column
//! and inserts one relying on the default, so it is `NOT NULL DEFAULT`.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub const UP_SQL: &str = "\
    ALTER TABLE network_policy_settings \
    ADD COLUMN IF NOT EXISTS project_isolation TEXT NOT NULL DEFAULT 'off' \
        CONSTRAINT network_policy_settings_project_isolation_valid \
        CHECK (project_isolation IN ('off', 'observe', 'enforce'))";

pub const DOWN_SQL: &str =
    "ALTER TABLE network_policy_settings DROP COLUMN IF EXISTS project_isolation";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(UP_SQL)
            .await
            .map(|_| ())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DOWN_SQL)
            .await
            .map(|_| ())
    }
}
