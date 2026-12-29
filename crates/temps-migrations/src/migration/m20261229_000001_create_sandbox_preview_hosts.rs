// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The sandbox ports whose preview address someone with access asked for.
//!
//! On-demand TLS (ADR-018) issues certificates only for hostnames the proxy
//! knows. A preview hostname (`ws-<id>-<port>.<domain>`) has no route: any of
//! its 65535 ports parses, so its shape alone must never lead to a certificate
//! order. A row here is written when an authenticated caller gets a preview
//! URL or link for that exact port, and is what makes the hostname eligible.
//!
//! A table, not a column on `sandboxes`: the proxy reads it on every route
//! reload, and an insert must announce one (existing rows need no backfill;
//! a sandbox's next preview link writes its row).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
CREATE TABLE IF NOT EXISTS sandbox_preview_hosts (
    sandbox_id integer NOT NULL REFERENCES sandboxes (id) ON DELETE CASCADE,
    port integer NOT NULL CHECK (port BETWEEN 1 AND 65535),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (sandbox_id, port)
);

-- Row-level: asking again for a known port inserts nothing, and must not make
-- every proxy reload its routes.
DROP TRIGGER IF EXISTS sandbox_preview_hosts_changes_trigger ON sandbox_preview_hosts;
CREATE TRIGGER sandbox_preview_hosts_changes_trigger
AFTER INSERT ON sandbox_preview_hosts
FOR EACH ROW
EXECUTE FUNCTION notify_route_table_change();

-- A destroyed sandbox's previews stop being eligible at once. The rows stay:
-- they are how the renewal knows whose certificates to leave alone.
CREATE OR REPLACE FUNCTION sandbox_preview_hosts_sandbox_destroyed()
RETURNS trigger AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM sandbox_preview_hosts WHERE sandbox_id = NEW.id) THEN
        PERFORM pg_notify('route_table_changes', 'sandbox_preview_hosts');
    END IF;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS sandbox_preview_hosts_sandbox_destroyed ON sandboxes;
CREATE TRIGGER sandbox_preview_hosts_sandbox_destroyed
AFTER UPDATE OF status ON sandboxes
FOR EACH ROW
WHEN (NEW.status = 'destroyed' AND OLD.status IS DISTINCT FROM 'destroyed')
EXECUTE FUNCTION sandbox_preview_hosts_sandbox_destroyed();
"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
DROP TRIGGER IF EXISTS sandbox_preview_hosts_sandbox_destroyed ON sandboxes;
DROP FUNCTION IF EXISTS sandbox_preview_hosts_sandbox_destroyed();
DROP TABLE IF EXISTS sandbox_preview_hosts;
"#,
            )
            .await?;
        Ok(())
    }
}
