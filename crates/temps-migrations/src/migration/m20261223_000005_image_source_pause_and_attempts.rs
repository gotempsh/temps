// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Why an image source is paused, and which deployment its last attempt
//! became (ADR-140 D10 to D13).
//!
//! Nullable columns on `environment_image_sources` only, so a binary that does
//! not know them keeps reading and writing the table.
//!
//! `acknowledged_deployment_id` separates what a person has already seen from
//! what happened since: only a rollback newer than it pauses the source. An
//! existing row starts at the newest deployment of its environment, so
//! upgrading does not pause a source over a rollback made before it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        db.execute_unprepared(
            r#"
            ALTER TABLE environment_image_sources
                ADD COLUMN IF NOT EXISTS pause_reason text NULL,
                ADD COLUMN IF NOT EXISTS paused_at timestamptz NULL,
                ADD COLUMN IF NOT EXISTS paused_by_deployment_id integer NULL
                    REFERENCES deployments(id) ON DELETE SET NULL,
                ADD COLUMN IF NOT EXISTS acknowledged_deployment_id integer NULL,
                ADD COLUMN IF NOT EXISTS attempt_id uuid NULL,
                ADD COLUMN IF NOT EXISTS attempt_baseline_deployment_id integer NULL,
                ADD COLUMN IF NOT EXISTS failure_notified_at timestamptz NULL;

            UPDATE environment_image_sources s
            SET acknowledged_deployment_id = COALESCE(
                (SELECT max(d.id) FROM deployments d
                 WHERE d.environment_id = s.environment_id), 0)
            WHERE s.acknowledged_deployment_id IS NULL;

            UPDATE environment_image_sources
            SET pause_reason = 'manual', paused_at = updated_at
            WHERE paused = true AND pause_reason IS NULL;
            "#,
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // A source paused after a rollback stays paused: `paused` itself is
        // not one of these columns.
        db.execute_unprepared(
            r#"
            ALTER TABLE environment_image_sources
                DROP COLUMN IF EXISTS failure_notified_at,
                DROP COLUMN IF EXISTS attempt_baseline_deployment_id,
                DROP COLUMN IF EXISTS attempt_id,
                DROP COLUMN IF EXISTS acknowledged_deployment_id,
                DROP COLUMN IF EXISTS paused_by_deployment_id,
                DROP COLUMN IF EXISTS paused_at,
                DROP COLUMN IF EXISTS pause_reason;
            "#,
        )
        .await?;

        Ok(())
    }
}
