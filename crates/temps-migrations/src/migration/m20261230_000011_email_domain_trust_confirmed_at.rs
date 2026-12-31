// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `email_domains.trust_confirmed_at`: when an administrator put a sender
//! domain into use whose provider cannot check who controls it (SMTP).
//!
//! Existing rows start NULL and there is no backfill: nobody recorded who
//! verified them. A verified SMTP domain without a time keeps its status and
//! keeps sending, and is reported as needing review until an administrator
//! confirms it. On providers that check DNS records (SES, Scaleway) the
//! column stays NULL and means nothing.
//!
//! A confirmation holds only while the domain stays `verified`. Changing the
//! provider's connection sets its domains back to `pending`, and a release
//! from before this column does that without clearing it: the time would
//! survive a downgrade and count for a connection nobody confirmed. A trigger
//! clears it with the status instead, whichever release writes the row. A
//! recheck that ends in `verified` leaves it alone.
//!
//! `down` drops the trigger and the column and forgets the confirmations, so
//! upgrading again asks for a review again.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"ALTER TABLE email_domains
                     ADD COLUMN IF NOT EXISTS trust_confirmed_at timestamptz;

                 CREATE OR REPLACE FUNCTION email_domains_trust_needs_verified()
                 RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     NEW.trust_confirmed_at := NULL;
                     RETURN NEW;
                 END $$;

                 DROP TRIGGER IF EXISTS email_domains_trust_needs_verified ON email_domains;
                 CREATE TRIGGER email_domains_trust_needs_verified
                     BEFORE INSERT OR UPDATE OF status, trust_confirmed_at ON email_domains
                     FOR EACH ROW
                     WHEN (NEW.status <> 'verified' AND NEW.trust_confirmed_at IS NOT NULL)
                     EXECUTE FUNCTION email_domains_trust_needs_verified();"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"DROP TRIGGER IF EXISTS email_domains_trust_needs_verified ON email_domains;
                 DROP FUNCTION IF EXISTS email_domains_trust_needs_verified();
                 ALTER TABLE email_domains DROP COLUMN IF EXISTS trust_confirmed_at;"#,
            )
            .await?;
        Ok(())
    }
}
