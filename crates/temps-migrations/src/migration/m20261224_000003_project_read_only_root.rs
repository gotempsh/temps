// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `projects.read_only_root_paths`: whether a project's containers run with
//! a read-only root filesystem, and which folders stay writable.
//!
//! NULL, the value of every existing and new project, is a writable root
//! filesystem, as before. Adding a nullable column is a catalog-only change.
//! The previous binary does not read it, so after a rollback the containers
//! it creates are writable again.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE projects ADD COLUMN IF NOT EXISTS read_only_root_paths text[]",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE projects DROP COLUMN IF EXISTS read_only_root_paths")
            .await?;
        Ok(())
    }
}
