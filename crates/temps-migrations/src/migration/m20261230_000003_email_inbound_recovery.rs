// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Taking in received mail whose SES notification never arrived.
//!
//! SES stores each message in the bucket and announces it once through SNS,
//! which gives up after about an hour. A sweep lists the bucket and hands
//! what Temps never saw to the ingest worker. It needs to remember three
//! things, all kept here:
//!
//! - `email_inbound_recovery`: per receiving domain, up to which arrival time
//!   the bucket was compared (`swept_through`), where an unfinished scan
//!   stopped, and what it found.
//! - `email_inbound_handled`: messages Temps finished with. Deleting a
//!   received message leaves its object in the bucket until it expires, so
//!   without this record the sweep would bring deleted mail back.
//! - `email_inbound_receipts.s3_key`: set on a receipt the sweep created from
//!   a stored object; its details are read from that object.
//!
//! For a domain that already receives, `swept_through` starts at the last
//! time a message was processed. Mail stored after that was certainly never
//! taken in (which covers the downtime of the upgrade itself); of older
//! objects nobody can tell a missed message from one that was deleted.
//!
//! Additive only, so the previous binary keeps working against this schema.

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
CREATE TABLE IF NOT EXISTS email_inbound_recovery (
    inbound_domain_id INTEGER PRIMARY KEY
        REFERENCES email_inbound_domains(id) ON DELETE CASCADE,
    swept_through TIMESTAMPTZ NOT NULL,
    -- An unfinished scan: when it started and the last key it looked at.
    scan_started_at TIMESTAMPTZ,
    scan_after_key TEXT,
    last_swept_at TIMESTAMPTZ,
    last_error TEXT,
    recovered_messages BIGINT NOT NULL DEFAULT 0,
    last_recovered_at TIMESTAMPTZ
);
INSERT INTO email_inbound_recovery (inbound_domain_id, swept_through)
SELECT id, COALESCE(last_received_at, created_at) FROM email_inbound_domains
ON CONFLICT (inbound_domain_id) DO NOTHING;

CREATE TABLE IF NOT EXISTS email_inbound_handled (
    inbound_domain_id INTEGER NOT NULL
        REFERENCES email_inbound_domains(id) ON DELETE CASCADE,
    ses_message_id TEXT NOT NULL,
    arrived_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (inbound_domain_id, ses_message_id)
);
CREATE INDEX IF NOT EXISTS email_inbound_handled_arrived_idx
    ON email_inbound_handled (inbound_domain_id, arrived_at);

ALTER TABLE email_inbound_receipts ADD COLUMN IF NOT EXISTS s3_key TEXT;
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
DELETE FROM email_inbound_receipts WHERE s3_key IS NOT NULL;
ALTER TABLE email_inbound_receipts DROP COLUMN IF EXISTS s3_key;
DROP TABLE IF EXISTS email_inbound_handled;
DROP TABLE IF EXISTS email_inbound_recovery;
"#,
            )
            .await?;
        Ok(())
    }
}
