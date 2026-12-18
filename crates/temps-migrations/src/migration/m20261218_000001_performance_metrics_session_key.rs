// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The session a Speed sample was measured in, kept when its session row did
//! not exist yet.
//!
//! A page's first sample can arrive before the page view's ingest creates the
//! `request_sessions` row, so its `session_id` foreign key stays NULL. Its
//! late CLS/INP update names that session, and has to find this page's sample
//! rather than the visitor's sample from an earlier session. `session_key`
//! holds the session id the request carried, only for such a sample, so the
//! update can match it on any server and after a restart.
//!
//! The sample keeps its visitor link (the Speed ingest creates the visitor's
//! row when it is missing), so deleting a person deletes the sample and this
//! value with it. A nullable `ADD COLUMN` rewrites no row, and the previous
//! binary keeps working against this schema (it never writes the column).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE performance_metrics ADD COLUMN IF NOT EXISTS session_key TEXT NULL;",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE performance_metrics DROP COLUMN IF EXISTS session_key;",
            )
            .await?;
        Ok(())
    }
}
