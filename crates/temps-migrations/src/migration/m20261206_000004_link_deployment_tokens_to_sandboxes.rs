// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A deployment token can belong to one sandbox: the `TEMPS_API_TOKEN` a
//! workspace attached to a project gets, so its app reaches the AI gateway
//! and the project's other token-scoped APIs while it is built.
//!
//! - `deployment_tokens.sandbox_id`, nullable: every existing token, and
//!   every token minted for a deployment or by a user, keeps `NULL`. A
//!   column, not a table of its own, because the deploy path must tell a
//!   sandbox's token apart in the query that picks the token it reuses, and
//!   a token belongs to at most one sandbox.
//! - A sandbox is never hard-deleted while it runs, only marked
//!   `destroyed`, which foreign keys do not see. A row trigger revokes its
//!   tokens (inactive, expired now) in the transaction that marks it, on
//!   every path that destroys one: a request, the retention, a node
//!   eviction, a failed create. A hard delete removes them with it.
//! - `down` revokes every sandbox's token before it drops the column:
//!   without it, a live workspace's token could no longer be told apart
//!   from a deployment's (and reused by a deploy), nor revoked with its
//!   workspace. Workspaces then get a new token when created again.
//! - Rolling back to a binary without this column: it ignores the column
//!   and the trigger keeps revoking. Its deploy path does not exclude
//!   sandbox tokens when it looks for one to reuse, so a deploy made by
//!   that binary could pick a workspace's token; upgrade again before
//!   destroying workspaces.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = r#"
ALTER TABLE deployment_tokens
    ADD COLUMN IF NOT EXISTS sandbox_id INTEGER REFERENCES sandboxes(id) ON DELETE CASCADE;

-- The trigger's lookup; nearly every token has no sandbox.
CREATE INDEX IF NOT EXISTS idx_deployment_tokens_sandbox_id
    ON deployment_tokens (sandbox_id)
    WHERE sandbox_id IS NOT NULL;

CREATE OR REPLACE FUNCTION deployment_tokens_revoke_for_destroyed_sandbox()
RETURNS trigger AS $$
BEGIN
    UPDATE deployment_tokens
       SET is_active = FALSE,
           expires_at = NOW(),
           updated_at = NOW()
     WHERE sandbox_id = NEW.id
       AND is_active;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS deployment_tokens_sandbox_destroyed ON sandboxes;
CREATE TRIGGER deployment_tokens_sandbox_destroyed
    AFTER UPDATE OF status ON sandboxes
    FOR EACH ROW
    WHEN (NEW.status = 'destroyed' AND OLD.status IS DISTINCT FROM 'destroyed')
    EXECUTE FUNCTION deployment_tokens_revoke_for_destroyed_sandbox();
"#;

const DOWN: &str = r#"
-- Once the column is gone a workspace's token cannot be told apart from a
-- deployment's, nor revoked with its sandbox: revoke every one first.
UPDATE deployment_tokens
   SET is_active = FALSE,
       expires_at = NOW(),
       updated_at = NOW()
 WHERE sandbox_id IS NOT NULL
   AND is_active;
DROP TRIGGER IF EXISTS deployment_tokens_sandbox_destroyed ON sandboxes;
DROP FUNCTION IF EXISTS deployment_tokens_revoke_for_destroyed_sandbox();
DROP INDEX IF EXISTS idx_deployment_tokens_sandbox_id;
ALTER TABLE deployment_tokens DROP COLUMN IF EXISTS sandbox_id;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN).await?;
        Ok(())
    }
}
