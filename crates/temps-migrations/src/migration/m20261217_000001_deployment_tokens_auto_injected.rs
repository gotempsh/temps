// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Mark the deployment token the deploy pipeline mints and injects as
//! `TEMPS_API_TOKEN`.
//!
//! Before this column the pipeline reused any active token with no expiry
//! that grants `events:write`, whoever created it, and minted a fresh
//! full-access token whenever none qualified. Revoking the injected token,
//! giving it an expiry or narrowing it below `events:write` therefore did
//! not last: the next deploy minted a replacement. With the column the
//! pipeline looks only at the token it injects and respects its state.
//!
//! Existing rows default to `false`. The backfill marks, per project and
//! environment (the project-wide scope included), the newest token the
//! pipeline minted: no creator, no sandbox and the name it gives them
//! (`Auto-generated project token`, `Auto-generated for environment <id>`,
//! with an optional ` (n)` suffix). That is the one deploys were using:
//! older releases minted a replacement only when the previous one had become
//! unusable. The superseded ones and every user-created token keep `false`,
//! so the console does not present them as injected, and deleting the token
//! in use lets the next deploy mint a new one instead of picking up an older
//! row. `deployment_tokens` holds a handful of rows per project, so one
//! `UPDATE` after the metadata-only `ADD COLUMN` is enough.
//!
//! `down` drops the column; the previous binary never reads it.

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
                 AND (name LIKE 'Auto-generated project token%' \
                      OR name LIKE 'Auto-generated for environment %') \
               ORDER BY project_id, environment_id, created_at DESC, id DESC)",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE deployment_tokens DROP COLUMN IF EXISTS auto_injected")
            .await?;
        Ok(())
    }
}
