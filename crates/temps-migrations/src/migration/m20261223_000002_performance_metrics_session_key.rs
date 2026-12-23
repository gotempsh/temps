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
//! value with it. A visitor can also go without its samples: visitor
//! retention deletes the row and `ON DELETE SET NULL` only unlinks them.
//! A sample with no visitor is out of an erasure's reach, so a trigger clears
//! `session_key` whenever `visitor_id` becomes (or is written as) NULL, in the
//! same statement as the foreign-key action, on every path that removes a
//! visitor. A nullable `ADD COLUMN` rewrites no row, every existing value is
//! NULL so there is nothing to backfill, and the previous binary keeps working
//! against this schema (it never writes the column).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"ALTER TABLE performance_metrics ADD COLUMN IF NOT EXISTS session_key TEXT NULL;

                 CREATE OR REPLACE FUNCTION performance_metrics_session_key_needs_visitor()
                 RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     NEW.session_key := NULL;
                     RETURN NEW;
                 END $$;

                 DROP TRIGGER IF EXISTS performance_metrics_session_key_needs_visitor
                     ON performance_metrics;
                 CREATE TRIGGER performance_metrics_session_key_needs_visitor
                     BEFORE INSERT OR UPDATE OF visitor_id, session_key ON performance_metrics
                     FOR EACH ROW
                     WHEN (NEW.visitor_id IS NULL AND NEW.session_key IS NOT NULL)
                     EXECUTE FUNCTION performance_metrics_session_key_needs_visitor();"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"DROP TRIGGER IF EXISTS performance_metrics_session_key_needs_visitor
                     ON performance_metrics;
                 DROP FUNCTION IF EXISTS performance_metrics_session_key_needs_visitor();
                 ALTER TABLE performance_metrics DROP COLUMN IF EXISTS session_key;"#,
            )
            .await?;
        Ok(())
    }
}
