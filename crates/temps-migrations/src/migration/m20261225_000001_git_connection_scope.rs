// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may use a git connection: `git_provider_connections.scope`.
//!
//! `personal` means only the person who connected it may use it; `team` means
//! everyone on this Temps may, within their permissions. Existing rows are
//! backfilled by what the connection is: a GitHub App installation (a
//! non-blank `installation_id`) or a connection with neither an owner nor a
//! token of its own is the organisation's and becomes `team`; a personal
//! access token or an OAuth grant stays `personal`, so nobody starts acting
//! with someone else's token without its owner choosing to share it.
//!
//! That holds for a token with no recorded owner too. Entering a token on an
//! App installation used to clear its `installation_id` and leave it under the
//! internal user, so the row does not say whose token it is. Entering a token
//! on it again makes that person its owner.
//!
//! The column default is `personal` so a row the previous binary inserts after
//! a rollback is never shared by accident; the current binary sets the scope
//! explicitly on every insert. `team_id` is reserved for sharing with a named
//! team later and stays NULL.
//!
//! The table holds one row per connected account, so the backfill is a single
//! statement.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE git_provider_connections \
             ADD COLUMN IF NOT EXISTS scope TEXT NOT NULL DEFAULT 'personal'",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE git_provider_connections ADD COLUMN IF NOT EXISTS team_id INTEGER NULL",
        )
        .await?;
        db.execute_unprepared(
            r#"
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'git_provider_connections_scope_check'
    ) THEN
        ALTER TABLE git_provider_connections
            ADD CONSTRAINT git_provider_connections_scope_check
            CHECK (scope IN ('personal', 'team'));
    END IF;
END $$;
"#,
        )
        .await?;
        db.execute_unprepared(
            "UPDATE git_provider_connections SET scope = 'team' \
             WHERE NULLIF(btrim(installation_id), '') IS NOT NULL \
                OR (COALESCE(user_id, 0) = 0 \
                    AND NULLIF(access_token, '') IS NULL \
                    AND NULLIF(refresh_token, '') IS NULL)",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE git_provider_connections \
             DROP CONSTRAINT IF EXISTS git_provider_connections_scope_check",
        )
        .await?;
        db.execute_unprepared("ALTER TABLE git_provider_connections DROP COLUMN IF EXISTS team_id")
            .await?;
        db.execute_unprepared("ALTER TABLE git_provider_connections DROP COLUMN IF EXISTS scope")
            .await?;
        Ok(())
    }
}
