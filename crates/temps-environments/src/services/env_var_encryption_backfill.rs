// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Encrypts the environment variables that are still stored as plain text.
//!
//! Values have been encrypted on write since `env_vars.is_encrypted` exists.
//! Rows saved before that were only marked `is_encrypted = false`, and stay
//! readable in the database and its backups until someone edits them. This
//! runs on every start, in the background, and is a single query once no such
//! row is left.
//!
//! The variable does not change: only `value` and `is_encrypted` are written,
//! and the transaction tells the triggers on `env_vars` that this is the same
//! value in another form (see [`REENCRYPTION_SETTING`]), so no history entry
//! is written and no credential check runs again.

use std::sync::Arc;

use sea_orm::{
    sea_query::{Expr, LockType},
    ColumnTrait, ConnectionTrait, DatabaseBackend, DbErr, EntityTrait, FromQueryResult,
    QueryFilter, QueryOrder, QuerySelect, Statement, TransactionTrait,
};
use serde::Serialize;
use temps_core::{AuditLogger, AuditOperation, EncryptionService};
use temps_entities::env_vars;
use thiserror::Error;

/// Transaction-local setting read by the trigger functions of `env_vars`
/// (`m20261225_000032_env_var_reencryption_triggers`): `on` means the value is
/// being stored in another form and did not change.
const REENCRYPTION_SETTING: &str = "temps.env_var_reencryption";

/// Rows listed per query. Only their ids are held in memory.
const BATCH_SIZE: u64 = 100;

/// How long to wait for a row someone is editing before leaving it for the
/// next start.
const ROW_LOCK_TIMEOUT: &str = "10s";

/// Already encrypted values the key is tried on before anything is written:
/// the oldest and the latest few of each kind, so that a key replaced at some
/// point shows, plus the private key of the cluster certificate authority,
/// which nearly every server has.
const ENCRYPTED_SAMPLE_SQL: &str = r#"
(SELECT 'env_vars' AS source, id, value FROM env_vars WHERE is_encrypted ORDER BY id LIMIT 5)
UNION
(SELECT 'env_vars', id, value FROM env_vars WHERE is_encrypted ORDER BY updated_at DESC, id DESC LIMIT 5)
UNION
(SELECT 'secrets', id, value FROM secrets ORDER BY id LIMIT 5)
UNION
(SELECT 'secrets', id, value FROM secrets ORDER BY updated_at DESC, id DESC LIMIT 5)
UNION
(SELECT 'project_group_env_vars', id, value FROM project_group_env_vars ORDER BY id LIMIT 5)
UNION
(SELECT 'project_group_env_vars', id, value FROM project_group_env_vars ORDER BY updated_at DESC, id DESC LIMIT 5)
UNION
(SELECT 'settings', id, data #>> '{multi_node,cluster_ca_key_encrypted}' FROM settings
 WHERE data #>> '{multi_node,cluster_ca_key_encrypted}' IS NOT NULL)
ORDER BY 1, 2
"#;

#[derive(Debug, Error)]
pub enum EnvVarEncryptionBackfillError {
    #[error("Database error while {operation} to encrypt environment variables stored as plain text: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },

    #[error(
        "Environment variables stored as plain text were left as they are: the server's \
         encryption key does not open {} of {checked} values already encrypted in this database \
         ({}). Encrypting with it could make readable values unreadable. Start the server with \
         the encryption key those values were saved with, or save or delete them if that key is \
         lost, then restart",
        .unreadable.len(),
        .unreadable.join(", ")
    )]
    KeyDoesNotOpenStoredValues {
        checked: usize,
        /// Table and row id of each sampled value the key did not open.
        unreadable: Vec<String>,
    },
}

/// Why one variable was left as plain text. Never carries its value.
#[derive(Debug, Error)]
enum RowError {
    #[error("database error while {operation}: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },
    #[error("could not encrypt the value: {0}")]
    Encrypt(#[source] temps_core::EncryptionError),
    #[error("could not read the encrypted value back: {0}")]
    ReadBack(#[source] temps_core::EncryptionError),
    #[error("the encrypted value does not read back as the original")]
    ReadBackDiffers,
}

fn row_error(operation: &'static str) -> impl FnOnce(DbErr) -> RowError {
    move |source| RowError::Database { operation, source }
}

fn is_connection_error(error: &DbErr) -> bool {
    matches!(error, DbErr::ConnectionAcquire(_) | DbErr::Conn(_))
}

/// What one run did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EnvVarEncryptionSummary {
    pub encrypted: u64,
    /// Rows someone else encrypted or deleted after they were listed.
    pub skipped: u64,
    /// Rows left as plain text because of an error. The next start tries again.
    pub failed: u64,
    /// The run ended early because the server is stopping or handing over.
    pub stopped: bool,
}

/// Audit record of a run that encrypted something. The actor is the server
/// itself; it carries counts only.
#[derive(Debug, Clone, Serialize)]
struct LegacyEnvironmentVariablesEncryptedAudit {
    encrypted: u64,
    skipped: u64,
    failed: u64,
}

impl AuditOperation for LegacyEnvironmentVariablesEncryptedAudit {
    fn operation_type(&self) -> String {
        "LEGACY_ENVIRONMENT_VARIABLES_ENCRYPTED".to_string()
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

#[derive(FromQueryResult)]
struct EncryptedSample {
    source: String,
    id: i32,
    value: String,
}

pub struct EnvVarEncryptionBackfill {
    db: Arc<temps_database::DbConnection>,
    encryption_service: Arc<EncryptionService>,
    audit: Arc<dyn AuditLogger>,
}

impl EnvVarEncryptionBackfill {
    pub fn new(
        db: Arc<temps_database::DbConnection>,
        encryption_service: Arc<EncryptionService>,
        audit: Arc<dyn AuditLogger>,
    ) -> Self {
        Self {
            db,
            encryption_service,
            audit,
        }
    }

    /// Encrypt every variable still stored as plain text, one committed row at
    /// a time, returning between rows once `stopping` says so. Safe to run
    /// again, and on several control planes at once.
    ///
    /// A row that fails is logged, counted and passed over. An error means the
    /// run could not go on; what it encrypted before stays and is reported.
    pub async fn run_until(
        &self,
        stopping: &(dyn Fn() -> bool + Sync),
    ) -> Result<EnvVarEncryptionSummary, EnvVarEncryptionBackfillError> {
        let mut summary = EnvVarEncryptionSummary::default();
        let outcome = self.encrypt_rows(stopping, &mut summary).await;
        self.report(&summary).await;
        outcome.map(|()| summary)
    }

    async fn encrypt_rows(
        &self,
        stopping: &(dyn Fn() -> bool + Sync),
        summary: &mut EnvVarEncryptionSummary,
    ) -> Result<(), EnvVarEncryptionBackfillError> {
        let mut key_checked = false;
        // Moves past every listed row, failed ones included, so no row is
        // tried twice in a run.
        let mut after_id = i32::MIN;
        loop {
            if stopping() {
                summary.stopped = true;
                return Ok(());
            }
            let rows = self.plain_text_rows(after_id).await?;
            let Some((last_id, _)) = rows.last().copied() else {
                return Ok(());
            };
            if !key_checked {
                self.check_key().await?;
                key_checked = true;
            }
            for (id, project_id) in rows {
                if stopping() {
                    summary.stopped = true;
                    return Ok(());
                }
                match self.encrypt_row(id).await {
                    Ok(true) => summary.encrypted += 1,
                    Ok(false) => summary.skipped += 1,
                    // Without a database every remaining row would fail too.
                    Err(RowError::Database { operation, source })
                        if is_connection_error(&source) =>
                    {
                        return Err(EnvVarEncryptionBackfillError::Database { operation, source });
                    }
                    Err(error) => {
                        summary.failed += 1;
                        tracing::error!(
                            env_var_id = id,
                            project_id,
                            %error,
                            "Could not encrypt an environment variable stored as plain text; \
                             it is unchanged and the next start tries again"
                        );
                    }
                }
            }
            after_id = last_id;
        }
    }

    async fn plain_text_rows(
        &self,
        after_id: i32,
    ) -> Result<Vec<(i32, i32)>, EnvVarEncryptionBackfillError> {
        env_vars::Entity::find()
            .select_only()
            .column(env_vars::Column::Id)
            .column(env_vars::Column::ProjectId)
            .filter(env_vars::Column::IsEncrypted.eq(false))
            .filter(env_vars::Column::Id.gt(after_id))
            .order_by_asc(env_vars::Column::Id)
            .limit(BATCH_SIZE)
            .into_tuple()
            .all(self.db.as_ref())
            .await
            .map_err(|source| EnvVarEncryptionBackfillError::Database {
                operation: "listing rows",
                source,
            })
    }

    /// Refuse to write with a key that does not open what is already
    /// encrypted: the rows are readable now and would no longer be once the
    /// right key is back.
    async fn check_key(&self) -> Result<(), EnvVarEncryptionBackfillError> {
        let samples = EncryptedSample::find_by_statement(Statement::from_string(
            DatabaseBackend::Postgres,
            ENCRYPTED_SAMPLE_SQL,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(|source| EnvVarEncryptionBackfillError::Database {
            operation: "reading encrypted values to check the encryption key",
            source,
        })?;
        let unreadable = samples
            .iter()
            .filter(|sample| {
                self.encryption_service
                    .decrypt_string(&sample.value)
                    .is_err()
            })
            .map(|sample| format!("{} id {}", sample.source, sample.id))
            .collect::<Vec<_>>();
        if unreadable.is_empty() {
            Ok(())
        } else {
            Err(EnvVarEncryptionBackfillError::KeyDoesNotOpenStoredValues {
                checked: samples.len(),
                unreadable,
            })
        }
    }

    /// Encrypt one row. `false` when it is no longer plain text or is gone.
    ///
    /// The value is read under the row lock and only while it is plain text,
    /// so it is always the latest one: an edit under way is waited for and
    /// wins, and one that comes later waits for this commit. The value is
    /// compared by holding the lock rather than in the `UPDATE`, because a
    /// bound plain-text value can end up in PostgreSQL's statement log.
    async fn encrypt_row(&self, id: i32) -> Result<bool, RowError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(row_error("starting a transaction"))?;
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT set_config('lock_timeout', $1, true), set_config($2, 'on', true)",
            [ROW_LOCK_TIMEOUT.into(), REENCRYPTION_SETTING.into()],
        ))
        .await
        .map_err(row_error("marking the transaction as a re-encryption"))?;

        let value: Option<String> = env_vars::Entity::find_by_id(id)
            .select_only()
            .column(env_vars::Column::Value)
            .filter(env_vars::Column::IsEncrypted.eq(false))
            .lock(LockType::NoKeyUpdate)
            .into_tuple()
            .one(&txn)
            .await
            .map_err(row_error("locking the row"))?;
        let Some(value) = value else {
            return Ok(false);
        };

        let encrypted = self
            .encryption_service
            .encrypt_string_in("env_vars.value", &value)
            .map_err(RowError::Encrypt)?;
        let read_back = self
            .encryption_service
            .decrypt_string(&encrypted)
            .map_err(RowError::ReadBack)?;
        if read_back != value {
            return Err(RowError::ReadBackDiffers);
        }

        // Not through the active model, which would set `updated_at`.
        let updated = env_vars::Entity::update_many()
            .col_expr(env_vars::Column::Value, Expr::value(encrypted))
            .col_expr(env_vars::Column::IsEncrypted, Expr::value(true))
            .filter(env_vars::Column::Id.eq(id))
            .filter(env_vars::Column::IsEncrypted.eq(false))
            .exec(&txn)
            .await
            .map_err(row_error("storing the encrypted value"))?;
        txn.commit()
            .await
            .map_err(row_error("committing the encrypted value"))?;
        Ok(updated.rows_affected == 1)
    }

    async fn report(&self, summary: &EnvVarEncryptionSummary) {
        let EnvVarEncryptionSummary {
            encrypted,
            skipped,
            failed,
            stopped,
        } = *summary;
        if encrypted + skipped + failed == 0 {
            return;
        }
        if failed > 0 {
            tracing::warn!(
                encrypted,
                skipped,
                failed,
                stopped,
                "Encrypted environment variables that were stored as plain text; some could not be"
            );
        } else {
            tracing::info!(
                encrypted,
                skipped,
                failed,
                stopped,
                "Encrypted environment variables that were stored as plain text"
            );
        }
        if encrypted == 0 {
            return;
        }
        let record = LegacyEnvironmentVariablesEncryptedAudit {
            encrypted,
            skipped,
            failed,
        };
        if let Err(error) = self.audit.create_audit_log(&record).await {
            tracing::error!(
                encrypted,
                %error,
                "Failed to write the audit record for encrypting environment variables"
            );
        }
    }
}

#[cfg(test)]
mod tests;
