// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What was done, once per server, about names of uploaded images that Temps
//! did not give (`temps_docker_housekeeping::services::uploaded_image_names`).
//!
//! One row per server, 0 for the control plane. `completed_at` is what makes
//! it once: a server without a completed row is tried again. There is no
//! foreign key to `nodes`, because the control plane has no row there; a row
//! of a removed worker is not shown.
//!
//! No backfill: a server without a row has not been looked at yet.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS image_name_cleanups (
                     node_id integer PRIMARY KEY,
                     completed_at timestamptz,
                     last_error text,
                     removed jsonb NOT NULL DEFAULT '[]'::jsonb,
                     removed_count integer NOT NULL DEFAULT 0,
                     kept jsonb NOT NULL DEFAULT '[]'::jsonb,
                     kept_count integer NOT NULL DEFAULT 0,
                     pending jsonb NOT NULL DEFAULT '[]'::jsonb,
                     created_at timestamptz NOT NULL DEFAULT now(),
                     updated_at timestamptz NOT NULL DEFAULT now()
                 )",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS image_name_cleanups")
            .await?;
        Ok(())
    }
}
