// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `projects.refuse_root_images`: whether a deployment of an image that runs
//! as root is refused.
//!
//! `false`, the value of every existing and new project, only warns, as
//! before. A column with a constant default is a catalog-only change. The
//! previous binary does not read it, so after a rollback such an image runs
//! again.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE projects \
                 ADD COLUMN IF NOT EXISTS refuse_root_images BOOLEAN NOT NULL DEFAULT false",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE projects DROP COLUMN IF EXISTS refuse_root_images")
            .await?;
        Ok(())
    }
}
