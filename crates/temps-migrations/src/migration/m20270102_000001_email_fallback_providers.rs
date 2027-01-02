// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Fallback email providers of a sending domain, and what each provider
//! answered to an email.
//!
//! `email_domain_fallbacks` holds the providers tried, in `position` order,
//! when the domain's own (`email_domains.provider_id`) did not send an email.
//! The domain is registered and verified at each of them on its own. A domain
//! without rows here sends as before, so nothing is backfilled.
//!
//! `emails.delivery_attempts` is NULL for emails sent before this migration.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS email_domain_fallbacks ( \
                     domain_id INTEGER NOT NULL REFERENCES email_domains(id) ON DELETE CASCADE, \
                     provider_id INTEGER NOT NULL REFERENCES email_providers(id) ON DELETE CASCADE, \
                     position INTEGER NOT NULL, \
                     status VARCHAR(50) NOT NULL DEFAULT 'pending', \
                     provider_identity_id VARCHAR(255), \
                     dns_records JSONB NOT NULL DEFAULT '[]'::jsonb, \
                     last_verified_at TIMESTAMPTZ, \
                     verification_error TEXT, \
                     trust_confirmed_at TIMESTAMPTZ, \
                     created_at TIMESTAMPTZ NOT NULL DEFAULT now(), \
                     updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), \
                     PRIMARY KEY (domain_id, provider_id) \
                 ); \
                 CREATE INDEX IF NOT EXISTS idx_email_domain_fallbacks_provider \
                     ON email_domain_fallbacks (provider_id); \
                 ALTER TABLE emails ADD COLUMN IF NOT EXISTS delivery_attempts JSONB;",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE emails DROP COLUMN IF EXISTS delivery_attempts; \
                 DROP TABLE IF EXISTS email_domain_fallbacks;",
            )
            .await?;
        Ok(())
    }
}
