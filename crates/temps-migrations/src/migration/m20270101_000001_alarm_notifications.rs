// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The notifications alarms owe, and what became of each.
//!
//! One row per notification: an alarm fired, its severity was raised, or it
//! resolved. The row is written in the same statement or transaction as the
//! change it announces, so a restart between the two loses nothing, and it is
//! sent again until a destination accepts it or its attempts run out.
//!
//! A table rather than columns on `alarms`, because one alarm can owe several
//! and their order matters. Alarms that were open before this migration have
//! no row: their recovery is sent to whoever the routes select, as before.
//!
//! A new table only, so the previous binary keeps working against this schema.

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
CREATE TABLE IF NOT EXISTS alarm_notifications (
    id BIGSERIAL PRIMARY KEY,
    alarm_id INTEGER NOT NULL REFERENCES alarms(id) ON DELETE CASCADE,
    -- Every alarm this one notification is about, alarm_id included.
    alarm_ids INTEGER[] NOT NULL,
    -- Those of them it named when it was delivered. NULL: all.
    sent_alarm_ids INTEGER[],
    -- Where the alarm happened. No foreign keys: deleting the project or the
    -- environment clears the alarm's own, and only these tell it from one
    -- that never had any.
    project_id INTEGER,
    environment_id INTEGER,
    -- The Temps Cloud account linked when the alarm fired, the only one that
    -- is told. Empty: none was linked. NULL: not known yet.
    cloud_account TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('fired', 'raised', 'resolved')),
    -- Notifications that share it are sent in the order of their ids.
    order_key TEXT NOT NULL,
    -- The same in every attempt, so a destination can drop repeats.
    notification_id TEXT NOT NULL UNIQUE,
    -- The alarm's severity when this was written, then when it was sent.
    severity TEXT NOT NULL,
    -- Provider types left out. NULL: whoever raised the alarm decides.
    excluded_kinds JSONB,
    -- Title, message and metadata of a notification about several alarms.
    -- NULL: written from the alarm.
    content JSONB,
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN
        ('pending', 'delivered', 'failed', 'no_destination', 'throttled', 'dropped')),
    attempts INTEGER NOT NULL DEFAULT 0,
    -- Whether it was held back as a repeat of a similar one.
    held_back BOOLEAN NOT NULL DEFAULT FALSE,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- Who is sending it, and until when nobody else may.
    claim UUID,
    claimed_until TIMESTAMPTZ,
    -- The destinations that accepted it.
    destinations JSONB NOT NULL DEFAULT '[]'::jsonb,
    last_error TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    settled_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS alarm_notifications_due_idx
    ON alarm_notifications (next_attempt_at) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS alarm_notifications_order_idx
    ON alarm_notifications (order_key, id) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS alarm_notifications_settled_idx
    ON alarm_notifications (settled_at) WHERE settled_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS alarm_notifications_alarm_idx
    ON alarm_notifications (alarm_id);
CREATE INDEX IF NOT EXISTS alarm_notifications_alarms_idx
    ON alarm_notifications USING GIN (alarm_ids);
"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS alarm_notifications")
            .await?;
        Ok(())
    }
}
