// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A durable outbox for webhook events, and each webhook's progress on each.
//!
//! - `webhook_outbox`: one row per event a producer must not lose. The
//!   producer inserts it in the same transaction as the data it announces,
//!   so a restart between the two cannot drop the event. The dispatcher
//!   claims due rows (`next_attempt_at`), and sets `settled_at` once every
//!   webhook has it or was given up on.
//! - `webhook_outbox_targets`: one row per (event, webhook) the event is
//!   owed to. Delivery succeeds or fails per webhook: one endpoint being
//!   down must neither hold back nor repeat the others. Each attempt is
//!   still recorded in `webhook_deliveries`, under `delivery_id`.
//!
//! New tables only, so the previous binary keeps working against this schema.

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
CREATE TABLE IF NOT EXISTS webhook_outbox (
    id BIGSERIAL PRIMARY KEY,
    -- The event's `id` in every delivery, so a consumer can drop repeats.
    event_id TEXT NOT NULL UNIQUE,
    event_type TEXT NOT NULL,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    -- What the producer announced, in the producer's job shape. Metadata
    -- only: never message bodies or secrets.
    payload JSONB NOT NULL,
    -- Dispatch passes started; a pass past the last backoff step settles it.
    passes INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    settled_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS webhook_outbox_due_idx
    ON webhook_outbox (next_attempt_at) WHERE settled_at IS NULL;
CREATE INDEX IF NOT EXISTS webhook_outbox_settled_idx
    ON webhook_outbox (settled_at) WHERE settled_at IS NOT NULL;

CREATE TABLE IF NOT EXISTS webhook_outbox_targets (
    outbox_id BIGINT NOT NULL REFERENCES webhook_outbox(id) ON DELETE CASCADE,
    webhook_id INTEGER NOT NULL REFERENCES webhooks(id) ON DELETE CASCADE,
    -- Stable id of this event's delivery to this webhook in
    -- webhook_deliveries; NULL until the first attempt is recorded.
    delivery_id INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0,
    -- An attempt got a 2xx.
    delivered_at TIMESTAMPTZ,
    -- Out of attempts, or the webhook stopped listening for this event.
    gave_up_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (outbox_id, webhook_id)
);
CREATE INDEX IF NOT EXISTS webhook_outbox_targets_webhook_idx
    ON webhook_outbox_targets (webhook_id);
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
DROP TABLE IF EXISTS webhook_outbox_targets;
DROP TABLE IF EXISTS webhook_outbox;
"#,
            )
            .await?;
        Ok(())
    }
}
