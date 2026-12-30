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
//!   without this record the sweep would bring deleted mail back. A trigger
//!   writes it on every deletion too: when only the binary is rolled back,
//!   the older release stores and deletes mail without recording it.
//! - `email_inbound_missed`: messages it found, waiting for the worker. Not
//!   receipts, which an older binary would read as notifications and give up.
//!
//! For a domain that already receives, `swept_through` starts at the last
//! time a message was processed. Mail stored after that was certainly never
//! taken in (which covers the downtime of the upgrade itself); of older
//! objects nobody can tell a missed message from one that was deleted.
//!
//! Additive only, so the previous binary keeps working against this schema.
//! Rolling back is refused while found messages wait: `swept_through` would
//! start after them the next time, and they would be lost.

use sea_orm::TransactionTrait;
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
    recipients JSONB NOT NULL DEFAULT '[]',
    PRIMARY KEY (inbound_domain_id, ses_message_id)
);
CREATE INDEX IF NOT EXISTS email_inbound_handled_arrived_idx
    ON email_inbound_handled (inbound_domain_id, arrived_at);

CREATE OR REPLACE FUNCTION email_inbound_remember_deleted() RETURNS trigger AS $$
BEGIN
    -- Not when the domain itself goes, which deletes its messages.
    INSERT INTO email_inbound_handled AS h
        (inbound_domain_id, ses_message_id, arrived_at, recipients)
    SELECT d.id, OLD.ses_message_id, OLD.received_at, jsonb_build_array(OLD.recipient)
    FROM email_inbound_domains d WHERE d.id = OLD.inbound_domain_id
    ON CONFLICT (inbound_domain_id, ses_message_id) DO UPDATE
        SET recipients = h.recipients || excluded.recipients
        WHERE NOT h.recipients @> excluded.recipients;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;
DROP TRIGGER IF EXISTS email_inbound_remember_deleted ON email_inbound_messages;
CREATE TRIGGER email_inbound_remember_deleted
    AFTER DELETE ON email_inbound_messages
    FOR EACH ROW EXECUTE FUNCTION email_inbound_remember_deleted();

CREATE TABLE IF NOT EXISTS email_inbound_missed (
    id BIGSERIAL PRIMARY KEY,
    inbound_domain_id INTEGER NOT NULL
        REFERENCES email_inbound_domains(id) ON DELETE CASCADE,
    ses_message_id TEXT NOT NULL,
    s3_key TEXT NOT NULL,
    stored_at TIMESTAMPTZ NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (inbound_domain_id, ses_message_id)
);
"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let has_queue = manager.has_table("email_inbound_missed").await?;
        // The lock lasts until the tables are gone, also when the caller has no
        // transaction of its own.
        let tx = manager.get_connection().begin().await?;
        if has_queue {
            // Nothing is added between the check and the drop.
            tx.execute_unprepared("LOCK TABLE email_inbound_missed IN ACCESS EXCLUSIVE MODE")
                .await?;
            // The worker gives up after 5 failed passes; those messages are
            // not taken in whatever happens here. Kept in sync with
            // `temps_email_inbound::services::MAX_RECEIPT_ATTEMPTS`.
            let waiting = tx
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Postgres,
                    "SELECT count(*) AS waiting FROM email_inbound_missed \
                     WHERE failures < 5"
                        .to_owned(),
                ))
                .await?
                .map(|row| row.try_get::<i64>("", "waiting"))
                .transpose()?
                .unwrap_or(0);
            if waiting > 0 {
                return Err(DbErr::Migration(format!(
                    "email_inbound_missed still lists {waiting} received message(s) waiting to be \
                     taken in; let Temps finish them (the domain's health check shows how many \
                     are left) before rolling back this migration"
                )));
            }
        }
        tx.execute_unprepared(
            r#"
DROP TRIGGER IF EXISTS email_inbound_remember_deleted ON email_inbound_messages;
DROP FUNCTION IF EXISTS email_inbound_remember_deleted();
DROP TABLE IF EXISTS email_inbound_missed;
DROP TABLE IF EXISTS email_inbound_handled;
DROP TABLE IF EXISTS email_inbound_recovery;
"#,
        )
        .await?;
        tx.commit().await
    }
}
