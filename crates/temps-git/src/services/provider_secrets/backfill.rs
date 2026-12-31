// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Encrypts the Git provider credentials an earlier release stored as plain
//! text.
//!
//! It runs on every start, in the background. Once nothing is left to encrypt
//! it reads the table and writes nothing. Only plain text is ever replaced: a
//! value that is encrypted and does not open is reported and left as it is,
//! because the key that opens it may come back.

use std::sync::Arc;

use sea_orm::{
    sea_query::{Expr, LockType},
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, Statement, TransactionTrait,
};
use serde::Serialize;
use serde_json::Value;
use temps_core::{AuditLogger, AuditOperation, EncryptionService};
use temps_entities::git_providers;
use thiserror::Error;

use super::{map_secrets, open_value, seal_value, ProviderSecretError, ENCRYPTED_PREFIX};

const TABLE: &str = "git_providers";

/// How long to wait for a row someone is editing before leaving it for the
/// next start.
const ROW_LOCK_TIMEOUT: &str = "10s";

/// `temps setup` stored the webhook secret it made as this many hexadecimal
/// digits. Every other writer encrypts it.
const SETUP_WEBHOOK_SECRET_LENGTH: usize = 64;

#[derive(Debug, Error)]
pub enum CredentialBackfillError {
    #[error("Database error while {operation} to encrypt Git provider credentials stored as plain text: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },
    #[error(
        "Git provider credentials stored as plain text were left as they are: this server's \
         encryption key was not seen to open what is already encrypted in the database. \
         Encrypting with it could make readable values unreadable. Start the server with the \
         encryption key the stored values were saved with"
    )]
    KeyNotRecorded,
}

/// Why one provider was left as it was. Never carries a value.
#[derive(Debug, Error)]
enum RowError {
    #[error("database error while {operation}: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },
    #[error(transparent)]
    Secret(#[from] ProviderSecretError),
}

fn row_error(operation: &'static str) -> impl FnOnce(DbErr) -> RowError {
    move |source| RowError::Database { operation, source }
}

/// What one run did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CredentialBackfillSummary {
    /// Providers whose plain credentials are now encrypted.
    pub encrypted: u64,
    /// Providers with an encrypted value that does not open. It is unchanged.
    pub unreadable: u64,
    /// Providers left as they were because of an error. The next start tries
    /// again.
    pub failed: u64,
}

/// Audit record of a run that encrypted something. The actor is the server
/// itself; it carries counts only.
#[derive(Debug, Clone, Serialize)]
struct LegacyGitCredentialsEncryptedAudit {
    encrypted: u64,
    failed: u64,
}

impl AuditOperation for LegacyGitCredentialsEncryptedAudit {
    fn operation_type(&self) -> String {
        "LEGACY_GIT_PROVIDER_CREDENTIALS_ENCRYPTED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        "temps-server (startup)"
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

pub struct GitCredentialBackfill {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    audit: Arc<dyn AuditLogger>,
}

impl GitCredentialBackfill {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        audit: Arc<dyn AuditLogger>,
    ) -> Self {
        Self {
            db,
            encryption,
            audit,
        }
    }

    /// Encrypt what is stored as plain text, one committed row at a time,
    /// returning between rows once `stopping` says so. Safe to run again, and
    /// on several control planes at once.
    ///
    /// A row that fails is logged, counted and passed over. An error means the
    /// run could not go on; what it encrypted before stays and is reported.
    pub async fn run_until(
        &self,
        stopping: &(dyn Fn() -> bool + Sync),
    ) -> Result<CredentialBackfillSummary, CredentialBackfillError> {
        let mut summary = CredentialBackfillSummary::default();
        let outcome = self.encrypt_rows(stopping, &mut summary).await;
        self.report(&summary).await;
        outcome.map(|()| summary)
    }

    async fn encrypt_rows(
        &self,
        stopping: &(dyn Fn() -> bool + Sync),
        summary: &mut CredentialBackfillSummary,
    ) -> Result<(), CredentialBackfillError> {
        let database =
            |operation| move |source| CredentialBackfillError::Database { operation, source };
        // An installation has a handful of them.
        let providers = git_providers::Entity::find()
            .order_by_asc(git_providers::Column::Id)
            .all(self.db.as_ref())
            .await
            .map_err(database("listing providers"))?;
        let mut plain = Vec::new();
        for provider in &providers {
            let unreadable = super::open_readable(&self.encryption, &provider.auth_config).1;
            if !unreadable.is_empty() {
                summary.unreadable += 1;
                tracing::error!(
                    table = TABLE,
                    provider_id = provider.id,
                    fields = ?unreadable,
                    "Stored Git provider credentials do not open with the server's encryption \
                     key. They are unchanged. Start the server with the key they were encrypted \
                     with, or enter them again"
                );
            }
            if has_plain(&provider.auth_config)
                || provider
                    .webhook_secret
                    .as_deref()
                    .is_some_and(is_plain_webhook_secret)
            {
                plain.push(provider.id);
            }
        }
        if plain.is_empty() {
            return Ok(());
        }
        // With a key that is not known to be the right one, what is readable
        // now would no longer be once the right key is back.
        if !temps_config::installation_key_is_recorded(self.db.as_ref(), &self.encryption)
            .await
            .map_err(database("reading whether the encryption key is recorded"))?
        {
            return Err(CredentialBackfillError::KeyNotRecorded);
        }
        for id in plain {
            if stopping() {
                return Ok(());
            }
            match self.encrypt_row(id).await {
                Ok(true) => summary.encrypted += 1,
                // Someone else replaced or deleted it meanwhile.
                Ok(false) => {}
                // Without a database every remaining row would fail too.
                Err(RowError::Database {
                    operation,
                    source: source @ (DbErr::ConnectionAcquire(_) | DbErr::Conn(_)),
                }) => return Err(CredentialBackfillError::Database { operation, source }),
                Err(error) => {
                    summary.failed += 1;
                    tracing::error!(
                        table = TABLE,
                        provider_id = id,
                        %error,
                        "Could not encrypt Git provider credentials stored as plain text; they \
                         are unchanged and the next start tries again"
                    );
                }
            }
        }
        Ok(())
    }

    /// Encrypt what is plain in one row. `false` when nothing is any more.
    ///
    /// The row is read under its lock, so an edit under way is waited for and
    /// wins, and one that comes later waits for this commit. The old value is
    /// not compared in the `UPDATE`: a bound plain-text value can end up in
    /// PostgreSQL's statement log.
    async fn encrypt_row(&self, id: i32) -> Result<bool, RowError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(row_error("starting a transaction"))?;
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT set_config('lock_timeout', $1, true)",
            [ROW_LOCK_TIMEOUT.into()],
        ))
        .await
        .map_err(row_error("limiting the wait for the row"))?;
        let Some(provider) = git_providers::Entity::find_by_id(id)
            .lock(LockType::NoKeyUpdate)
            .one(&txn)
            .await
            .map_err(row_error("locking the row"))?
        else {
            return Ok(false);
        };

        let auth_config = self.encrypt_plain(&provider.auth_config)?;
        let webhook_secret = match provider.webhook_secret.as_deref() {
            Some(secret) if is_plain_webhook_secret(secret) => {
                Some(self.encrypt_webhook_secret(secret)?)
            }
            unchanged => unchanged.map(str::to_string),
        };
        if auth_config == provider.auth_config && webhook_secret == provider.webhook_secret {
            return Ok(false);
        }
        // Not through the active model, which would set `updated_at`: the
        // provider itself does not change.
        git_providers::Entity::update_many()
            .col_expr(git_providers::Column::AuthConfig, Expr::value(auth_config))
            .col_expr(
                git_providers::Column::WebhookSecret,
                Expr::value(webhook_secret),
            )
            .filter(git_providers::Column::Id.eq(id))
            .exec(&txn)
            .await
            .map_err(row_error("storing the encrypted credentials"))?;
        txn.commit()
            .await
            .map_err(row_error("committing the encrypted credentials"))?;
        Ok(true)
    }

    /// `config` with its secrets behind the prefix, each new value opened again
    /// and compared, and those that have it already as they are.
    fn encrypt_plain(&self, config: &Value) -> Result<Value, ProviderSecretError> {
        map_secrets(config, |field, value| {
            if value.starts_with(ENCRYPTED_PREFIX) {
                return Ok(value.to_string());
            }
            // `temps setup` encrypted its token without the prefix.
            let plain = open_value(&self.encryption, field, value)?;
            let sealed = seal_value(&self.encryption, field, &plain)?;
            if open_value(&self.encryption, field, &sealed)? != plain {
                return Err(ProviderSecretError::ReadBackDiffers { field });
            }
            Ok(sealed)
        })
    }

    fn encrypt_webhook_secret(&self, secret: &str) -> Result<String, ProviderSecretError> {
        let field = "webhook_secret";
        let sealed = self
            .encryption
            .encrypt_string(secret)
            .map_err(|source| ProviderSecretError::Encrypt { field, source })?;
        match self.encryption.decrypt_string(&sealed) {
            Ok(opened) if opened == secret => Ok(sealed),
            Ok(_) => Err(ProviderSecretError::ReadBackDiffers { field }),
            Err(source) => Err(ProviderSecretError::Unreadable { field, source }),
        }
    }

    async fn report(&self, summary: &CredentialBackfillSummary) {
        let CredentialBackfillSummary {
            encrypted, failed, ..
        } = *summary;
        if encrypted == 0 {
            return;
        }
        tracing::info!(
            encrypted,
            failed,
            "Encrypted Git provider credentials that were stored as plain text"
        );
        let record = LegacyGitCredentialsEncryptedAudit { encrypted, failed };
        if let Err(error) = self.audit.create_audit_log(&record).await {
            tracing::error!(
                encrypted,
                %error,
                "Failed to write the audit record for encrypting Git provider credentials"
            );
        }
    }
}

fn has_plain(config: &Value) -> bool {
    let mut found = false;
    // A copy, since the visitor may change what it visits.
    super::for_each_secret(&mut config.clone(), |_, value| {
        found |= !value.starts_with(ENCRYPTED_PREFIX);
    });
    found
}

/// An encrypted value is base64 of random bytes: that all of it is lowercase
/// hexadecimal, at this length, does not happen.
fn is_plain_webhook_secret(value: &str) -> bool {
    value.len() == SETUP_WEBHOOK_SECRET_LENGTH
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests;
