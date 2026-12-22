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
//! This only adds the column, nullable and without a default, so it changes
//! the catalog and touches no row. Every request that authenticates with a
//! deployment token reads and writes this table, the table also keeps a row
//! per CI build and workflow run, and `ALTER TABLE` locks it against both
//! until the whole upgrade commits, so nothing here may depend on its size.
//!
//! `NULL` means that a release which does not know the column wrote the row,
//! and that nobody has decided yet whether it is the injected one. That holds
//! for every existing row and for those a previous binary still running
//! against this schema inserts, which this change does not affect. Two things
//! decide, both through `temps_entities::deployment_tokens::settle_injected_tokens`,
//! which documents how a token is recognised:
//!
//! - The token service settles a project before it reads, changes or mints
//!   its injected token, so no deploy can mistake a revoked token nobody has
//!   looked at yet for a missing one and mint a replacement.
//! - Post-migration maintenance settles the other projects in the
//!   background, one short transaction each
//!   ([`crate::settle_injected_deployment_tokens`]). It keeps no cursor: a row
//!   that is still `NULL` is what is left to do, so an interrupted run resumes
//!   by running again.
//!
//! Maintenance also builds `idx_deployment_tokens_one_injected_per_scope`,
//! the partial unique index allowing one injected token per project and
//! environment, `CONCURRENTLY`, which is illegal inside this transaction.
//! Until it exists the token service's per-project lock keeps two deployments
//! from both minting one.
//!
//! `down` drops the index and the column; the previous binary never reads
//! them.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE deployment_tokens ADD COLUMN IF NOT EXISTS auto_injected boolean",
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
