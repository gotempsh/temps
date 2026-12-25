// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `deployments.resolved_image`: the image reference with the digest a
//! deployment runs (`registry/repository@sha256:…`). `image_name` keeps the
//! reference that was asked for, tag included. `NULL` for deployments made
//! before this column, and for images built or uploaded here, which have no
//! registry digest.
//!
//! The previous binary ignores the column and deploys by `image_name`, as it
//! always did.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE deployments ADD COLUMN IF NOT EXISTS resolved_image TEXT NULL",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE deployments DROP COLUMN IF EXISTS resolved_image")
            .await?;
        Ok(())
    }
}
