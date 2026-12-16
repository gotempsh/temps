// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Receiving email through AWS SES.
//!
//! - `email_inbound_domains`: a verified sending domain that also receives.
//!   One SES receipt rule per domain catches every address on it; the rows
//!   record the AWS resources setup created (bucket, SNS topic, rule) and
//!   whether the active rule set belongs to Temps. Temps never edits a rule
//!   set it did not create (`rule_set_owned_by_temps = false`).
//! - `email_inbound_addresses`: the addresses that keep mail, each owned by a
//!   project. Adding one needs no AWS call.
//! - `email_inbound_messages` / `email_inbound_attachments`: parsed mail.
//!   The raw message stays in the user's own S3 bucket (setup puts a
//!   lifecycle rule on it), so Temps stores headers, capped bodies and the
//!   object's location, never the attachment bytes.
//! - `email_inbound_unrouted`: metadata only (no body) for mail to an
//!   address nobody set up, kept 7 days to answer "why didn't my mail
//!   arrive?".
//! - `email_inbound_probes`: round-trip tests started from the health page.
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
CREATE TABLE IF NOT EXISTS email_inbound_domains (
    id SERIAL PRIMARY KEY,
    provider_id INTEGER NOT NULL REFERENCES email_providers(id) ON DELETE CASCADE,
    domain_id INTEGER NOT NULL REFERENCES email_domains(id) ON DELETE CASCADE,
    domain TEXT NOT NULL,
    region TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    last_error TEXT,
    -- What the user must change in their rule set (a rule that stops mail
    -- first, a rule name already taken), kept until setup reads the rules
    -- again; separate from last_error, which a later failed step replaces.
    rule_problem TEXT,
    rule_set_name TEXT,
    rule_name TEXT NOT NULL,
    rule_set_owned_by_temps BOOLEAN NOT NULL DEFAULT false,
    bucket TEXT,
    topic_arn TEXT,
    subscription_confirmed_at TIMESTAMPTZ,
    retention_days INTEGER NOT NULL DEFAULT 30 CHECK (retention_days BETWEEN 1 AND 365),
    -- From this time on, write retention_days to the bucket again: a
    -- retention change failed after asking S3 for another value.
    retention_reconcile_at TIMESTAMPTZ,
    last_received_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS email_inbound_domains_domain_id_key
    ON email_inbound_domains (domain_id);
CREATE UNIQUE INDEX IF NOT EXISTS email_inbound_domains_domain_key
    ON email_inbound_domains (lower(domain));
CREATE UNIQUE INDEX IF NOT EXISTS email_inbound_domains_topic_arn_key
    ON email_inbound_domains (topic_arn) WHERE topic_arn IS NOT NULL;
CREATE INDEX IF NOT EXISTS email_inbound_domains_reconcile_idx
    ON email_inbound_domains (retention_reconcile_at)
    WHERE retention_reconcile_at IS NOT NULL;

CREATE TABLE IF NOT EXISTS email_inbound_addresses (
    id SERIAL PRIMARY KEY,
    inbound_domain_id INTEGER NOT NULL REFERENCES email_inbound_domains(id) ON DELETE CASCADE,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    local_part TEXT NOT NULL,
    name TEXT,
    deliver_suspicious BOOLEAN NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS email_inbound_addresses_local_part_key
    ON email_inbound_addresses (inbound_domain_id, local_part);
CREATE INDEX IF NOT EXISTS email_inbound_addresses_project_idx
    ON email_inbound_addresses (project_id);

CREATE TABLE IF NOT EXISTS email_inbound_messages (
    id UUID PRIMARY KEY,
    inbound_domain_id INTEGER NOT NULL REFERENCES email_inbound_domains(id) ON DELETE CASCADE,
    address_id INTEGER REFERENCES email_inbound_addresses(id) ON DELETE SET NULL,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    recipient TEXT NOT NULL,
    plus_tag TEXT,
    ses_message_id TEXT NOT NULL,
    message_id_header TEXT,
    in_reply_to TEXT,
    from_address TEXT NOT NULL,
    from_name TEXT,
    reply_to TEXT,
    to_addresses JSONB NOT NULL DEFAULT '[]'::jsonb,
    cc_addresses JSONB NOT NULL DEFAULT '[]'::jsonb,
    subject TEXT,
    text_body TEXT,
    html_body TEXT,
    body_truncated BOOLEAN NOT NULL DEFAULT false,
    s3_bucket TEXT NOT NULL,
    s3_key TEXT NOT NULL,
    size_bytes BIGINT NOT NULL,
    spam_verdict TEXT,
    virus_verdict TEXT,
    spf_verdict TEXT,
    dkim_verdict TEXT,
    dmarc_verdict TEXT,
    received_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS email_inbound_messages_ses_recipient_key
    ON email_inbound_messages (ses_message_id, recipient);
CREATE INDEX IF NOT EXISTS email_inbound_messages_project_received_idx
    ON email_inbound_messages (project_id, received_at DESC);
CREATE INDEX IF NOT EXISTS email_inbound_messages_address_received_idx
    ON email_inbound_messages (address_id, received_at DESC);
CREATE INDEX IF NOT EXISTS email_inbound_messages_domain_received_idx
    ON email_inbound_messages (inbound_domain_id, received_at);
-- The catch-up cursor (`after`) walks messages in storing order.
CREATE INDEX IF NOT EXISTS email_inbound_messages_created_idx
    ON email_inbound_messages (created_at, id);

CREATE TABLE IF NOT EXISTS email_inbound_attachments (
    id SERIAL PRIMARY KEY,
    message_id UUID NOT NULL REFERENCES email_inbound_messages(id) ON DELETE CASCADE,
    part_index INTEGER NOT NULL,
    filename TEXT,
    content_type TEXT NOT NULL,
    content_id TEXT,
    size_bytes BIGINT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS email_inbound_attachments_message_idx
    ON email_inbound_attachments (message_id);

CREATE TABLE IF NOT EXISTS email_inbound_unrouted (
    id BIGSERIAL PRIMARY KEY,
    inbound_domain_id INTEGER NOT NULL REFERENCES email_inbound_domains(id) ON DELETE CASCADE,
    ses_message_id TEXT NOT NULL,
    recipient TEXT NOT NULL,
    from_address TEXT NOT NULL,
    subject TEXT,
    spam_verdict TEXT,
    virus_verdict TEXT,
    received_at TIMESTAMPTZ NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS email_inbound_unrouted_ses_recipient_key
    ON email_inbound_unrouted (ses_message_id, recipient);
CREATE INDEX IF NOT EXISTS email_inbound_unrouted_domain_received_idx
    ON email_inbound_unrouted (inbound_domain_id, received_at DESC);

CREATE TABLE IF NOT EXISTS email_inbound_probes (
    id UUID PRIMARY KEY,
    inbound_domain_id INTEGER NOT NULL REFERENCES email_inbound_domains(id) ON DELETE CASCADE,
    recipient TEXT NOT NULL,
    provider_message_id TEXT,
    sent_at TIMESTAMPTZ,
    received_at TIMESTAMPTZ,
    error TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS email_inbound_probes_domain_idx
    ON email_inbound_probes (inbound_domain_id, created_at DESC);

-- Receipt rule sets Temps created, per AWS account and region. A set is
-- Temps' to change only when it matches the record here by name and by the
-- creation time AWS reports (aws_created_at): a set with the same name that
-- Temps did not create, or that replaced Temps' set, belongs to the user.
-- aws_created_at and confirmed_at are the confirmed identity, set together
-- when a creation is recorded. claim_token and claimed_at are the setup run
-- creating the set right now (or interrupted doing so): only that run
-- confirms or drops its claim, and taking a claim never touches the
-- confirmed identity, which only a confirmed creation replaces.
CREATE TABLE IF NOT EXISTS email_inbound_rule_sets (
    id SERIAL PRIMARY KEY,
    account_id TEXT NOT NULL,
    region TEXT NOT NULL,
    name TEXT NOT NULL,
    aws_created_at TIMESTAMPTZ,
    confirmed_at TIMESTAMPTZ,
    claim_token UUID,
    claimed_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS email_inbound_rule_sets_account_region_name_key
    ON email_inbound_rule_sets (account_id, region, name);

-- SES receipt notifications accepted from SNS and not yet processed. The
-- webhook answers 200 only after the row is stored; the worker deletes it
-- once the mail is stored, so a restart never loses a receipt. attempts
-- counts passes started, failures the passes that ended with an error: a
-- pass cut short by a restart is not a failure and is picked up again.
CREATE TABLE IF NOT EXISTS email_inbound_receipts (
    id BIGSERIAL PRIMARY KEY,
    topic_arn TEXT NOT NULL,
    sns_message_id TEXT NOT NULL,
    body TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS email_inbound_receipts_sns_message_key
    ON email_inbound_receipts (sns_message_id);
CREATE INDEX IF NOT EXISTS email_inbound_receipts_pending_idx
    ON email_inbound_receipts (updated_at) WHERE failures < 5;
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
DROP TABLE IF EXISTS email_inbound_receipts;
DROP TABLE IF EXISTS email_inbound_rule_sets;
DROP TABLE IF EXISTS email_inbound_probes;
DROP TABLE IF EXISTS email_inbound_unrouted;
DROP TABLE IF EXISTS email_inbound_attachments;
DROP TABLE IF EXISTS email_inbound_messages;
DROP TABLE IF EXISTS email_inbound_addresses;
DROP TABLE IF EXISTS email_inbound_domains;
"#,
            )
            .await?;
        Ok(())
    }
}
