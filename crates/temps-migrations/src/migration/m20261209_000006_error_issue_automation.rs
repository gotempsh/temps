// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Open a git issue automatically when an alert rule fires, and the issue
//! template a project's issues are opened with.
//!
//! On `error_alert_rules`:
//! - `open_issue`: when the rule fires, also open an issue for the group in
//!   the project's repository (once per group);
//! - `min_event_count`: the rule fires only for a group with at least this
//!   many events;
//! - `min_level`: the rule fires only for an event at this level or a
//!   more severe one (`fatal`, `error`, `warning`, `info`, `debug`).
//!
//! On `error_project_settings`, applied to every issue opened from a group,
//! by a person or by a rule: `issue_title_prefix`, `issue_labels` and
//! `issue_body_footer`.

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
                "ALTER TABLE error_alert_rules
                     ADD COLUMN IF NOT EXISTS open_issue boolean NOT NULL DEFAULT FALSE,
                     ADD COLUMN IF NOT EXISTS min_event_count integer
                         CHECK (min_event_count BETWEEN 1 AND 1000000),
                     ADD COLUMN IF NOT EXISTS min_level text
                         CHECK (min_level IN ('fatal', 'error', 'warning', 'info', 'debug'));
                 ALTER TABLE error_project_settings
                     ADD COLUMN IF NOT EXISTS issue_title_prefix text,
                     ADD COLUMN IF NOT EXISTS issue_labels text[] NOT NULL DEFAULT '{}',
                     ADD COLUMN IF NOT EXISTS issue_body_footer text;",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE error_project_settings
                     DROP COLUMN IF EXISTS issue_title_prefix,
                     DROP COLUMN IF EXISTS issue_labels,
                     DROP COLUMN IF EXISTS issue_body_footer;
                 ALTER TABLE error_alert_rules
                     DROP COLUMN IF EXISTS open_issue,
                     DROP COLUMN IF EXISTS min_event_count,
                     DROP COLUMN IF EXISTS min_level;",
            )
            .await?;
        Ok(())
    }
}
