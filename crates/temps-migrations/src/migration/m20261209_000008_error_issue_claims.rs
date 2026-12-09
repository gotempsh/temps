// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A durable claim on opening an issue for an error group.
//!
//! A row is written before the provider is asked to open the issue and
//! removed once the issue is linked, in the same transaction as the link.
//! One claim per project and group: a second server, or this one after a
//! restart, sees the claim and looks for the issue (by the marker in its
//! body) instead of opening another.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS error_group_issue_claims (
                     project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                     error_group_id INTEGER NOT NULL REFERENCES error_groups(id) ON DELETE CASCADE,
                     claimed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                     CONSTRAINT error_group_issue_claims_project_group_key
                         UNIQUE (project_id, error_group_id)
                 );",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS error_group_issue_claims;")
            .await?;
        Ok(())
    }
}
