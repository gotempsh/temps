// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The repository webhooks Temps registers at a Git provider.
//!
//! A webhook is created over HTTP and its project is saved in the database, so
//! the two can disagree: a save that fails after the webhook was created
//! leaves it behind, and so does a restart in between. Each row is one webhook
//! and is written *before* the provider is called, so there is always a record
//! to act on:
//!
//! - `staged`: about to be created, or created and waiting for its project's
//!   save. The transaction that saves the project makes it `active`; one that
//!   stays staged belongs to a save that never finished and is removed.
//! - `active`: the webhook its project uses.
//! - `removing`: to be deleted at the provider, retried until that works.
//! - `abandoned`: Temps gave up deleting it; `last_error` says why, and
//!   `reported_at` when administrators received that.
//!
//! A table rather than columns on `projects`: a project can have several at
//! once (the one in use, one being created, old ones being removed), and the
//! ones being removed must outlive the project, so `project_id` has no foreign
//! key. A removed Git connection leaves `connection_id` empty, which says there
//! is no credential left to delete the webhook with.
//!
//! Existing projects need no backfill: a webhook with no row here is recorded
//! from the project's own columns when it is replaced. `down` drops the table;
//! the projects keep the webhook they use, and pending removals are forgotten.
//! So are the IDs of Gitea webhooks, which are only here: after a rollback
//! those have to be deleted in the repository's settings, as before.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
CREATE TABLE IF NOT EXISTS git_webhook_registrations (
    id bigserial PRIMARY KEY,
    project_id integer NOT NULL,
    connection_id integer REFERENCES git_provider_connections(id) ON DELETE SET NULL,
    provider_type text NOT NULL,
    repo_owner text NOT NULL,
    repo_name text NOT NULL,
    url_marker text,
    hook_id text,
    state text NOT NULL,
    attempts integer NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    last_error text,
    reported_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT git_webhook_registrations_state CHECK (
        state IN ('staged', 'active', 'removing', 'abandoned')
    ),
    CONSTRAINT git_webhook_registrations_identified CHECK (
        url_marker IS NOT NULL OR hook_id IS NOT NULL
    )
);
CREATE INDEX IF NOT EXISTS git_webhook_registrations_project_idx
    ON git_webhook_registrations (project_id, state);
CREATE INDEX IF NOT EXISTS git_webhook_registrations_connection_idx
    ON git_webhook_registrations (connection_id);
CREATE INDEX IF NOT EXISTS git_webhook_registrations_due_idx
    ON git_webhook_registrations (next_attempt_at)
    WHERE state IN ('staged', 'removing');
"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS git_webhook_registrations")
            .await?;
        Ok(())
    }
}
