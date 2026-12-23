// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Mark the deployment token the deploy pipeline mints and injects as
//! `TEMPS_API_TOKEN`.
//!
//! Before this column the pipeline reused any active token with no expiry
//! that grants `events:write`, whoever had created it, and minted a fresh
//! full-access token whenever none qualified. Revoking the injected token,
//! giving it an expiry or narrowing it below `events:write` therefore did
//! not last: the next deploy minted a replacement. With the column the
//! pipeline looks only at the token it injects and respects its state.
//!
//! Existing rows default to `false`. The backfill marks, per project and
//! environment (the project-wide scope included), the newest token the
//! pipeline minted: a `dt_` token with no creator and no sandbox that is
//! bound to an environment, whatever its name, expiry, permissions or state.
//! The pipeline is the only thing that mints such a token: every other
//! creator-less kind is project-wide (an agent workflow run's
//! `workflow-run-*` and, in older releases, a workspace session's
//! `workspace-session-*`) or is not a `dt_` token (a CI build's carries the
//! `tbr_` prefix), and a token created through the API records who created
//! it. An environment, a creator and a prefix cannot be edited, so renaming
//! the token, giving it an expiry or narrowing it does not hide it.
//!
//! A project-wide token carries no such marker, so one is recognised by the
//! name the pipeline gave it (`Auto-generated project token`, optionally
//! ` (n)`), whatever its state, or, renamed, by still being permanent (no
//! expiry) and not having one of the names above. A renamed project-wide
//! token that was also given an expiry is not recognised and is left as it
//! is; deploys use, or mint, their environment's own token, which current
//! releases always bind to the environment. Older releases
//! minted a replacement only when the previous one had become unusable, so
//! the newest is the one deploys were using; the superseded ones, and every
//! user-created or sandbox token, keep `false`. Marking only one lets
//! deleting the token in use mint a new one instead of picking up an older
//! row, and the console does not show the others as injected.
//!
//! A partial unique index then allows one injected token per project and
//! environment, so two deployments racing to mint one cannot both succeed:
//! the loser retries and reuses the winner's. `deployment_tokens` holds a
//! handful of rows per project, so the `UPDATE` and the index build after
//! the metadata-only `ADD COLUMN` are cheap.
//!
//! `down` drops the index and the column; the previous binary never reads
//! them.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE deployment_tokens \
             ADD COLUMN IF NOT EXISTS auto_injected boolean NOT NULL DEFAULT false",
        )
        .await?;
        // `DISTINCT ON` treats NULL environment ids as one group, so the
        // project-wide scope gets its one newest token like each environment.
        db.execute_unprepared(
            "UPDATE deployment_tokens SET auto_injected = true \
             WHERE id IN ( \
               SELECT DISTINCT ON (project_id, environment_id) id \
               FROM deployment_tokens \
               WHERE created_by IS NULL \
                 AND sandbox_id IS NULL \
                 AND left(token_prefix, 3) = 'dt_' \
                 AND (environment_id IS NOT NULL \
                      OR name LIKE 'Auto-generated project token%' \
                      OR name LIKE 'Auto-generated for environment %' \
                      OR (expires_at IS NULL \
                          AND name NOT LIKE 'workflow-run-%' \
                          AND name NOT LIKE 'workspace-session-%' \
                          AND name NOT LIKE 'ci-build-%')) \
               ORDER BY project_id, environment_id, created_at DESC, id DESC)",
        )
        .await?;
        db.execute_unprepared(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_deployment_tokens_one_injected_per_scope \
             ON deployment_tokens (project_id, COALESCE(environment_id, 0)) \
             WHERE auto_injected",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("DROP INDEX IF EXISTS idx_deployment_tokens_one_injected_per_scope")
            .await?;
        db.execute_unprepared("ALTER TABLE deployment_tokens DROP COLUMN IF EXISTS auto_injected")
            .await?;
        Ok(())
    }
}
