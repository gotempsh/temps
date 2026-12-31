// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The one place that stores the settings document, and an optional say in what
//! it may be changed to.
//!
//! Temps has no rule of its own here. A plugin (e.g. one that keeps certain
//! settings within limits) registers a [`SettingsWriteGuard`], and from then on
//! every change to the settings document in that process asks it first, whichever
//! endpoint or background task makes it. [`SettingsWriteGuard`] says how
//! to cover host commands and what the server stores before its plugins have
//! registered.
//!
//! Everything that changes `settings` row 1 calls [`store_settings_document`].
//! `scripts/rule_drift.py` fails when production code writes the row itself.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseTransaction, DbBackend, DbErr, Set, Statement,
};
use serde_json::Value;
use temps_core::settings_refusal::SettingsWriteRefusal;
use temps_entities::settings;
use thiserror::Error;

/// One write of the settings document, before it is stored.
///
/// Both documents are complete and as stored: they hold sections that the
/// settings API does not show, and encrypted credentials. Never log them, and
/// never quote them in a [`SettingsWriteDecision::Refuse`] reason.
#[derive(Clone, Copy)]
pub struct SettingsWrite<'a> {
    /// What is stored now. `None` when nothing has been saved yet, so every
    /// setting has its default.
    pub stored: Option<&'a Value>,
    /// What will be stored. A setting missing from it has its default.
    pub proposed: &'a Value,
}

/// The answer to one [`SettingsWrite`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsWriteDecision {
    /// The settings may be stored.
    Allow,
    /// Nothing is stored. `reason` is shown as it is to whoever made the
    /// change.
    Refuse { reason: String },
}

/// Registered with `context.register_service`, and looked up as an optional
/// service: without one, settings are stored as they always were. An
/// implementation with several rules combines them before it answers.
///
/// Most writes change something other than the setting a rule is about, and some
/// are made by Temps itself while it starts. Compare `stored` with `proposed`
/// and refuse only what this write makes worse; otherwise an unrelated change
/// is refused for a value that was there before it. A write that stores the
/// same document again is not checked.
///
/// The check runs inside the write's transaction, which holds the lock on the
/// settings row. Use `transaction` for reads, not another connection, and do
/// nothing slow: it has [`SETTINGS_WRITE_GUARD_TIMEOUT`] to answer.
///
/// A registered guard is asked once every plugin has registered its services.
/// What is stored before that is not checked: some plugins move the value of a
/// deprecated environment variable into the settings, once, while they register.
/// A guard that has to hold for those too looks at the stored settings when it
/// starts.
///
/// Plugins are loaded by the server only. A program that embeds Temps and also
/// wants the guard in host commands, and in what the server stores before its
/// plugins have registered, calls [`install_settings_write_guard`] before it
/// runs either.
#[async_trait]
pub trait SettingsWriteGuard: Send + Sync {
    /// An error refuses the write: a broken guard never lets one through.
    async fn check(
        &self,
        transaction: &DatabaseTransaction,
        write: SettingsWrite<'_>,
    ) -> Result<SettingsWriteDecision, Box<dyn std::error::Error + Send + Sync>>;

    /// Whether [`check`](Self::check) uses `transaction`. A guard that decides
    /// from the two documents alone can say no, and saves the statements that
    /// limit its own.
    fn uses_transaction(&self) -> bool {
        true
    }
}

/// How long a guard may take. Without an answer by then the write is refused.
///
/// On PostgreSQL each statement of the guard gets the same limit. It does not
/// stop a statement because nobody waits for its answer any more, and the lock
/// on the settings lasts until it ends.
pub const SETTINGS_WRITE_GUARD_TIMEOUT: Duration = Duration::from_secs(10);

/// Why the settings were not stored.
#[derive(Error, Debug)]
pub enum StoreSettingsError {
    #[error(transparent)]
    Refused(#[from] SettingsWriteRefusal),

    #[error("Failed to store settings row 1: {0}")]
    Database(#[from] DbErr),
}

/// Process-wide, because a process has many `ConfigService`s and also writes
/// the document without one (onboarding, the admin gate, `temps setup`).
static GUARD: RwLock<Option<Arc<dyn SettingsWriteGuard>>> = RwLock::new(None);

/// Ask `guard` before every settings change this process makes from now on. It
/// takes the place of one installed earlier.
///
/// The config plugin calls this with the registered [`SettingsWriteGuard`]
/// before any plugin is initialized.
pub fn install_settings_write_guard(guard: Arc<dyn SettingsWriteGuard>) {
    *GUARD.write().unwrap_or_else(PoisonError::into_inner) = Some(guard);
}

fn installed_guard() -> Option<Arc<dyn SettingsWriteGuard>> {
    GUARD.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Lets no statement of the rest of `transaction` run longer than the guard may
/// take, and returns the limit it had before, in milliseconds. A lower one stays.
async fn limit_statements(transaction: &DatabaseTransaction) -> Result<i64, DbErr> {
    let row = transaction
        .query_one(Statement::from_string(
            transaction.get_database_backend(),
            "SELECT setting::bigint AS milliseconds FROM pg_settings \
             WHERE name = 'statement_timeout'",
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("statement_timeout in pg_settings".to_string()))?;
    let before: i64 = row.try_get("", "milliseconds")?;
    let limit = i64::try_from(SETTINGS_WRITE_GUARD_TIMEOUT.as_millis()).unwrap_or(i64::MAX);
    // Zero means no limit.
    if before == 0 || before > limit {
        set_statement_timeout(transaction, limit).await?;
    }
    Ok(before)
}

async fn set_statement_timeout(
    transaction: &DatabaseTransaction,
    milliseconds: i64,
) -> Result<(), DbErr> {
    transaction
        .execute(Statement::from_sql_and_values(
            transaction.get_database_backend(),
            "SELECT set_config('statement_timeout', $1, true)",
            [milliseconds.to_string().into()],
        ))
        .await?;
    Ok(())
}

/// Store `proposed` as the settings document, if the installed guard allows it.
/// Without a change there is nothing to allow, and a request that is repeated to
/// finish what came after the first write does not depend on the guard.
///
/// `stored` is the row as `transaction` read it, `FOR UPDATE` on PostgreSQL. On
/// any error the caller must not commit; dropping the transaction is enough.
pub async fn store_settings_document(
    transaction: &DatabaseTransaction,
    stored: Option<settings::Model>,
    proposed: Value,
) -> Result<(), StoreSettingsError> {
    let unchanged = stored.as_ref().is_some_and(|row| row.data == proposed);
    if let Some(guard) = installed_guard().filter(|_| !unchanged) {
        let write = SettingsWrite {
            stored: stored.as_ref().map(|row| &row.data),
            proposed: &proposed,
        };
        let postgres = transaction.get_database_backend() == DbBackend::Postgres;
        let statement_timeout = if postgres && guard.uses_transaction() {
            Some(limit_statements(transaction).await?)
        } else {
            None
        };
        let answer = tokio::time::timeout(
            SETTINGS_WRITE_GUARD_TIMEOUT,
            guard.check(transaction, write),
        )
        .await
        .map_err(|_| {
            tracing::error!(
                after = ?SETTINGS_WRITE_GUARD_TIMEOUT,
                "Settings were not stored: the check did not answer"
            );
            SettingsWriteRefusal::CheckTimedOut {
                after: SETTINGS_WRITE_GUARD_TIMEOUT,
            }
        })?
        .map_err(|source| {
            tracing::error!(error = %source, "Settings were not stored: the check failed");
            SettingsWriteRefusal::CheckFailed { source }
        })?;
        match answer {
            SettingsWriteDecision::Allow => {
                if let Some(before) = statement_timeout {
                    set_statement_timeout(transaction, before).await?;
                }
            }
            SettingsWriteDecision::Refuse { reason } => {
                return Err(SettingsWriteRefusal::Refused { reason }.into());
            }
        }
    }

    let now = Utc::now();
    match stored {
        Some(row) => {
            let mut active: settings::ActiveModel = row.into();
            active.data = Set(proposed);
            active.updated_at = Set(now);
            active.update(transaction).await?;
        }
        None => {
            settings::ActiveModel {
                id: Set(1),
                data: Set(proposed),
                created_at: Set(now),
                updated_at: Set(now),
            }
            .insert(transaction)
            .await?;
        }
    }
    Ok(())
}
