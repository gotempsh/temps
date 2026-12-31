// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `notification_providers.use_for_account_email`: whether password reset and
//! email verification mail may go through this provider.
//!
//! Account emails used to go through every enabled `email` provider, so
//! whoever could add one could receive other people's reset links. From this
//! migration on they use only providers an administrator marked, and none
//! other.
//!
//! Every row starts `false`, existing ones included. A provider that was
//! already there may have been added by someone who should not receive reset
//! links, so the upgrade trusts none of them: password reset and email
//! verification stay off until an administrator marks one, and the console
//! tells administrators so.
//!
//! `down` drops the column; the previous binary never read it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(
            "ALTER TABLE notification_providers \
             ADD COLUMN IF NOT EXISTS use_for_account_email boolean NOT NULL DEFAULT false",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE notification_providers DROP COLUMN IF EXISTS use_for_account_email",
            )
            .await?;
        Ok(())
    }
}
