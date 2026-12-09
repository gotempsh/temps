// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! ProGuard and R8 mapping files a project uploaded (ADR 111, D7), by the
//! UUID its Android or JVM builds name in their events. One per UUID; the
//! service keeps the newest 100 per project.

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
                "CREATE TABLE IF NOT EXISTS proguard_mappings (
                     id bigserial PRIMARY KEY,
                     project_id integer NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                     uuid uuid NOT NULL,
                     name text NOT NULL DEFAULT '',
                     data bytea NOT NULL,
                     size_bytes bigint NOT NULL CHECK (size_bytes BETWEEN 1 AND 52428800),
                     checksum text NOT NULL,
                     created_at timestamptz NOT NULL DEFAULT NOW(),
                     UNIQUE (project_id, uuid)
                 );
                 CREATE INDEX IF NOT EXISTS idx_proguard_mappings_project_created
                     ON proguard_mappings (project_id, created_at DESC);",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS proguard_mappings;")
            .await?;
        Ok(())
    }
}
