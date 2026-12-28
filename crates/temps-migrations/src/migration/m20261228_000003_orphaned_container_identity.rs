// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `orphaned_service_containers.container_id`: Docker's ID of the container a
//! removal left on a lost node.
//!
//! The clean-up found that container by its name alone, and a name can belong
//! to another container by the time the node is back. Docker never gives an ID
//! twice, so the node's agent compares it before it deletes anything.
//!
//! Nullable, with no backfill: the members these records came from are deleted,
//! and their IDs with them. A record without an ID is cleaned up by name, as
//! before. Additive: the previous binary ignores the column. Down drops it, and
//! the clean-ups still pending go by name again.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE orphaned_service_containers ADD COLUMN IF NOT EXISTS container_id TEXT",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE orphaned_service_containers DROP COLUMN IF EXISTS container_id",
            )
            .await?;
        Ok(())
    }
}
