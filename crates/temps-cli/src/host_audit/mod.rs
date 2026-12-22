// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit records for commands that write to the database from the host.
//!
//! The HTTP API audits every write in its handlers. A command such as
//! `temps reset-admin-password` changes the same state with the
//! installation's database URL and never passes a handler, so it records the
//! change here, with a typed operation from [`operations`] and no user (see
//! [`HostCommandActor`](temps_core::host_actor::HostCommandActor)).
//!
//! Where the command owns the transaction, the row is written in it: the
//! change and its record commit together or not at all. The insert runs
//! under a savepoint, so a database whose `audit_logs` table is missing (or
//! older than the nullable `user_id`) still accepts the change:
//!
//! ```ignore
//! let audit = host_audit::insert(&txn, &operation).await;
//! txn.commit().await?;
//! audit.report();
//! ```
//!
//! Where a service commits on its own, [`record`] writes the row right after.
//! A row that could not be written never fails the command: the operator is
//! told on stderr, since whoever reviews the audit log later cannot know that
//! an entry is missing.

pub(crate) mod operations;
#[cfg(test)]
pub(crate) mod tests;

use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, Set, Statement, TransactionTrait,
};
use temps_core::{AuditError, AuditOperation, AuditResult};
use temps_entities::audit_logs;

/// Whether the audit row was written, to be reported once the change itself
/// is durable.
#[must_use = "report the outcome once the change is committed"]
#[derive(Debug)]
pub(crate) struct AuditOutcome {
    operation: String,
    result: AuditResult<()>,
}

impl AuditOutcome {
    /// Tell the operator, and the log, about a row that is missing. Silent
    /// when it was written.
    pub(crate) fn report(self) {
        if let Err(error) = &self.result {
            tracing::error!(
                operation = %self.operation,
                %error,
                "A command run on the host changed the database without an audit record"
            );
        }
        self.report_on_stderr();
    }

    /// [`Self::report`] for a command whose stdout is parsed by a script:
    /// one-shot commands log to stdout, so the log line is left out.
    pub(crate) fn report_on_stderr(self) {
        if let Some(warning) = self.warning() {
            eprintln!("{warning}");
        }
    }

    fn warning(&self) -> Option<String> {
        let error = self.result.as_ref().err()?;
        Some(format!(
            "Warning: the change was made, but it is missing from the audit log \
             ({}): {error}. Note it down if your records must be complete.",
            self.operation
        ))
    }
}

/// Write the audit row for `operation` on `connection`, normally the
/// transaction that makes the change.
///
/// Runs in a nested transaction: PostgreSQL aborts a whole transaction on the
/// first failed statement, and a failed audit insert must leave the caller's
/// change committable.
pub(crate) async fn insert<C>(connection: &C, operation: &dyn AuditOperation) -> AuditOutcome
where
    C: TransactionTrait,
{
    AuditOutcome {
        operation: operation.operation_type(),
        result: try_insert(connection, operation).await,
    }
}

/// The outcome for a change that could not be recorded because something
/// before the insert failed, such as connecting to the database.
pub(crate) fn not_written(
    operation: impl Into<String>,
    source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> AuditOutcome {
    let operation = operation.into();
    let result = Err(AuditError::write(&operation, source));
    AuditOutcome { operation, result }
}

/// [`insert`] and [`AuditOutcome::report`], for a change that has already
/// been committed by the service that made it.
pub(crate) async fn record<C>(connection: &C, operation: &dyn AuditOperation)
where
    C: TransactionTrait,
{
    insert(connection, operation).await.report();
}

/// How long the insert may wait for a lock on the audit table. A recovery
/// command must not hang behind whatever holds it.
const LOCK_TIMEOUT: &str = "5s";

fn set_lock_timeout(value: &str) -> Statement {
    Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT set_config('lock_timeout', $1, true)",
        [value.into()],
    )
}

async fn try_insert<C>(connection: &C, operation: &dyn AuditOperation) -> AuditResult<()>
where
    C: TransactionTrait,
{
    let operation_type = operation.operation_type();
    let data = operation.serialize()?;
    let now = chrono::Utc::now();
    let row = audit_logs::ActiveModel {
        user_id: Set(operation.user_id()),
        operation_type: Set(operation_type.clone()),
        user_agent: Set(operation.user_agent().to_string()),
        ip_address_id: Set(None),
        audit_date: Set(now),
        created_at: Set(now),
        data: Set(data),
        ..Default::default()
    };
    let write_error = |source| AuditError::write(&operation_type, source);
    // Dropping the nested transaction on the error path rolls it back.
    let savepoint = connection.begin().await.map_err(write_error)?;
    // A setting made under a savepoint outlives it when it is released, so
    // the caller's own timeout is put back before that.
    let callers_timeout: String = savepoint
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT current_setting('lock_timeout') AS lock_timeout",
        ))
        .await
        .and_then(|row| match row {
            Some(row) => row.try_get("", "lock_timeout"),
            None => Ok("0".to_string()),
        })
        .map_err(write_error)?;
    savepoint
        .execute(set_lock_timeout(LOCK_TIMEOUT))
        .await
        .map_err(write_error)?;
    row.insert(&savepoint).await.map_err(write_error)?;
    savepoint
        .execute(set_lock_timeout(&callers_timeout))
        .await
        .map_err(write_error)?;
    savepoint.commit().await.map_err(write_error)
}
