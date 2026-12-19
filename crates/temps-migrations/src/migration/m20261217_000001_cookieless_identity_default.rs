// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! New projects start cookieless (ADR 109 D3, its open question on the
//! default).
//!
//! In `persistent` mode the proxy sets `_temps_visitor_id` (365 days) and
//! `_temps_sid` (30 minutes) on every page it serves, before any consent
//! banner can ask and whether or not the site loads the analytics script. A
//! project nobody configured should not do that, so the column default
//! becomes `cookieless`: the operator who wants visitor profiles, retention
//! and replay across days opts into `persistent` per project.
//!
//! Only the default changes. Existing rows keep the mode they have, so an
//! upgrade switches no running site's tracking and loses no profiles. A
//! metadata-only `ALTER COLUMN ... SET DEFAULT`: no row is rewritten, and the
//! previous binary keeps working against this schema (it never inserts the
//! column, it reads whatever is stored).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE projects ALTER COLUMN analytics_identity_mode SET DEFAULT 'cookieless';",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Projects created while this was applied stay cookieless: they were
        // created that way, and switching them would start setting cookies
        // on sites whose operators never asked for it.
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE projects ALTER COLUMN analytics_identity_mode SET DEFAULT 'persistent';",
            )
            .await?;
        Ok(())
    }
}
