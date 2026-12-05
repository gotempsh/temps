// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Make every worker fetch its DNS zone again once, after the upgrade that
//! narrows internal names to each node's own proxy (ADR-104 D9).
//!
//! A worker long-polls `GET /internal/nodes/{id}/dns/changes?since=N` and gets
//! nothing while `dns_generation.current` equals the generation it applied.
//! The narrowing is applied when the zone is served, not when it is written:
//! it changes what a worker should hold without changing any record. Without
//! a bump, a worker already at the current generation would keep its old
//! multi-A answers (and the 403s they cause) until something else in the
//! zone changed, which on a quiet cluster may be never.
//!
//! Data only: `current` goes up by one, which every reader of the counter
//! treats as "the zone may have changed". No schema change, so an older
//! binary reads the table as before. `down` does nothing: the counter must
//! never go backwards, since agents compare it with what they applied.

use sea_orm_migration::prelude::*;

/// The statement `up` runs, for the migration test.
pub const BUMP_DNS_GENERATION: &str =
    "UPDATE dns_generation SET current = current + 1, updated_at = now() WHERE id = 1";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(BUMP_DNS_GENERATION)
            .await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // Deliberately nothing: lowering the counter would make agents that
        // already applied the bumped value skip the next real change.
        Ok(())
    }
}
