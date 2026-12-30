// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Files attached to sent emails.
//!
//! `emails.attachments` describes them (name, type, size, checksum) and stays
//! as long as the email does. The content is only needed to resend an email
//! that was captured instead of delivered, so it lives in its own table and
//! only for such emails: deleted once the email is delivered, and after a
//! week in any case. Keeping it out of `emails` also keeps every list and
//! detail query from reading it.
//!
//! `EXTERNAL` storage because attached files (PDF, images, archives) are
//! almost always compressed already; trying again only costs CPU.
//! Existing emails have no attachments (`NULL`); no backfill is needed.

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
ALTER TABLE emails ADD COLUMN IF NOT EXISTS attachments jsonb;

CREATE TABLE IF NOT EXISTS email_attachment_contents (
    email_id uuid NOT NULL REFERENCES emails (id) ON DELETE CASCADE,
    position integer NOT NULL CHECK (position >= 0),
    content bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (email_id, position)
);
ALTER TABLE email_attachment_contents ALTER COLUMN content SET STORAGE EXTERNAL;
CREATE INDEX IF NOT EXISTS idx_email_attachment_contents_created_at
    ON email_attachment_contents (created_at);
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
DROP TABLE IF EXISTS email_attachment_contents;
ALTER TABLE emails DROP COLUMN IF EXISTS attachments;
"#,
            )
            .await?;
        Ok(())
    }
}
