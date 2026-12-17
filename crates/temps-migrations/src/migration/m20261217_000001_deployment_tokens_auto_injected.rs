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
//! Existing rows default to `false`. The backfill marks the tokens the
//! pipeline minted: no creator, no sandbox and the name it gives them
//! (`Auto-generated project token`, `Auto-generated for environment <id>`,
//! with an optional ` (n)` suffix). A user-created token keeps `false`.
//! `deployment_tokens` holds a handful of rows per project, so one `UPDATE`
//! after the metadata-only `ADD COLUMN` is enough.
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
        db.execute_unprepared(
            "UPDATE deployment_tokens SET auto_injected = true \
             WHERE created_by IS NULL \
               AND sandbox_id IS NULL \
               AND (name LIKE 'Auto-generated project token%' \
                    OR name LIKE 'Auto-generated for environment %')",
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
