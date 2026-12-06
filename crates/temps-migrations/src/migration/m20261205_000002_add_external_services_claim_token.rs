// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Give a cluster's lifecycle claim (`stopping`, `starting`, `restarting`)
//! its own identity and heartbeat.
//!
//! A claim used to be just the status, aged by `updated_at`. Two problems
//! followed. A holder that stalled past the stale window could not tell
//! that another action had taken its claim over, because the status read
//! the same, so its refresh or release wrote over the new holder's claim.
//! And any write to the row (a health result, a settings save) stamps
//! `updated_at`, which moved a claim's age.
//!
//! - `claim_token`: written with a fresh value by every claim and takeover,
//!   and cleared on release. A holder refreshes and releases only while the
//!   row still carries its own token.
//! - `claim_heartbeat_at`: when the holder last refreshed. A claim is judged
//!   abandoned by this, never by `updated_at`.
//!
//! Both are nullable and need no backfill. A claim left by an older binary
//! has neither, and is aged by `updated_at` as before. An older binary
//! ignores both columns, so a rollback keeps working. `down` drops them;
//! nothing durable is lost, since a claim only lives for one action.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE external_services \
                 ADD COLUMN IF NOT EXISTS claim_token uuid NULL, \
                 ADD COLUMN IF NOT EXISTS claim_heartbeat_at timestamptz NULL",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE external_services \
                 DROP COLUMN IF EXISTS claim_heartbeat_at, \
                 DROP COLUMN IF EXISTS claim_token",
            )
            .await?;
        Ok(())
    }
}
