// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What has to be true before an installation starts sealing with data keys.
//!
//! There is no way back afterwards but the backup from before, so the start is
//! refused until an administrator says there is one, every stored value opens,
//! and no other release of Temps uses the database. The last two can be waived
//! by name, for a value that is lost already or a connection that is not Temps.

use std::time::Duration;

use futures::future::BoxFuture;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, FromQueryResult, Statement,
};
use temps_database::APPLICATION_NAME;

use super::{DataKeyError, DataKeys};
use crate::reencryption::UnreadableValues;
use crate::stored_values_check::{check_stored_values, StoredValuesCheck, StoredValuesCheckError};

/// PostgreSQL's own tools an administrator may have open. Temps never connects
/// under these names.
const TOOLS: [&str; 3] = ["psql", "pg_dump", "pg_dumpall"];

/// How many things a refusal names.
const NAMED: usize = 5;

/// What an administrator confirms. Every field left out is a refusal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StartRequest {
    /// There is a backup of the database, and of the encryption key, from before.
    pub backup_taken: bool,
    /// Start although some values open with no key. They stay as they are, and
    /// the work is not reported as finished while they do.
    pub accept_unreadable: bool,
    /// Start although a column on no list holds sealed values. They stay as they
    /// are, still need the installation key, and the work is not reported as
    /// finished while they do.
    pub accept_unregistered: bool,
    /// Start although connections are open that may belong to an older release.
    pub accept_other_connections: bool,
}

/// From when on data keys seal, and what the start was allowed in spite of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub sealing_from: temps_core::DBDateTime,
    pub accepted_unreadable: Vec<UnreadableValues>,
    pub accepted_unregistered: Vec<String>,
    pub accepted_connections: Vec<OtherConnection>,
}

/// A connection to Temps' database that this release did not open.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct OtherConnection {
    pub pid: i32,
    pub application_name: String,
    pub user_name: Option<String>,
    pub client_address: Option<String>,
}

impl std::fmt::Display for OtherConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.application_name.as_str() {
            "" => f.write_str("an unnamed one")?,
            name => write!(f, "`{name}`")?,
        }
        if let Some(address) = &self.client_address {
            write!(f, " from {address}")?;
        }
        write!(f, " (process {})", self.pid)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error(
        "Starting data keys cannot be undone: afterwards, only a backup from before opens with an \
         older release. Back up the database and the `encryption_key` file, then confirm it with \
         `backup_taken`"
    )]
    BackupNotConfirmed,
    #[error(
        "{rows} stored values open with no key of this server: {}. Enter them again or remove \
         them, or start with `accept_unreadable` to leave them as they are", listed(.values)
    )]
    Unreadable {
        rows: i64,
        values: Vec<UnreadableValues>,
    },
    #[error(
        "These columns hold secrets Temps does not know about, so it would not encrypt them \
         again: {}. They belong to a program that does not register them; update it, or start \
         with `accept_unregistered` to leave them as they are", listed(.columns)
    )]
    Unregistered { columns: Vec<String> },
    #[error(
        "{} other connections to the database are open: {}. An older release of Temps leaves its \
         connections unnamed and could not read the secrets any more. Update or stop every other \
         Temps process, also a separate `temps proxy`, or start with `accept_other_connections` \
         if none of them is Temps", .connections.len(), listed(.connections)
    )]
    OtherConnections { connections: Vec<OtherConnection> },
    #[error("database error while looking for other connections: {source}")]
    Connections { source: DbErr },
    #[error("the start was not recorded in the audit log, so nothing was changed: {0}")]
    Audit(#[from] temps_core::AuditError),
    #[error(transparent)]
    Check(#[from] StoredValuesCheckError),
    #[error(transparent)]
    DataKey(#[from] DataKeyError),
}

fn listed(things: &[impl ToString]) -> String {
    let mut named: Vec<String> = things.iter().take(NAMED).map(ToString::to_string).collect();
    if things.len() > NAMED {
        named.push(format!("{} more", things.len() - NAMED));
    }
    named.join(", ")
}

/// Client connections to this database that neither this release nor one of
/// PostgreSQL's own tools opened.
pub async fn other_connections(db: &impl ConnectionTrait) -> Result<Vec<OtherConnection>, DbErr> {
    OtherConnection::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        // Without the right to see a session, PostgreSQL shows its user and its
        // name and hides what kind it is.
        "SELECT pid, COALESCE(application_name, '') AS application_name, \
                usename::text AS user_name, host(client_addr) AS client_address \
         FROM pg_stat_activity \
         WHERE datname = current_database() AND pid <> pg_backend_pid() \
           AND (backend_type = 'client backend' OR (backend_type IS NULL AND usename IS NOT NULL)) \
           AND NOT starts_with(COALESCE(application_name, ''), $1) \
           AND NOT (COALESCE(application_name, '') = ANY(string_to_array($2, ','))) \
         ORDER BY pid",
        [APPLICATION_NAME.into(), TOOLS.join(",").into()],
    ))
    .all(db)
    .await
}

impl DataKeys {
    /// Open every stored value, and change nothing.
    pub async fn check_stored_values(&self) -> Result<StoredValuesCheck, StoredValuesCheckError> {
        check_stored_values(self.db.as_ref(), &self.encryption).await
    }

    /// Connections that may belong to an older release.
    pub async fn other_connections(&self) -> Result<Vec<OtherConnection>, StartError> {
        other_connections(self.db.as_ref())
            .await
            .map_err(|source| StartError::Connections { source })
    }

    /// [`Self::start_sealing`], once everything `request` does not waive holds.
    /// `record` writes the audit entry in the same transaction: there is no start
    /// without one. An installation that has started already is left alone, and the
    /// answer is `None`.
    pub async fn start_checked<T, R>(
        &self,
        request: StartRequest,
        delay: Duration,
        record: R,
    ) -> Result<Option<T>, StartError>
    where
        T: Send,
        R: for<'t> FnOnce(
                Started,
                &'t DatabaseTransaction,
            ) -> BoxFuture<'t, Result<T, temps_core::AuditError>>
            + Send
            + 'static,
    {
        if self.sealing_from().await?.is_some() {
            return Ok(None);
        }
        if !request.backup_taken {
            return Err(StartError::BackupNotConfirmed);
        }
        self.require_own_keys(self.db.as_ref()).await?;
        let connections = self.other_connections().await?;
        if !connections.is_empty() && !request.accept_other_connections {
            return Err(StartError::OtherConnections { connections });
        }
        let check = self.check_stored_values().await?;
        if !check.every_value_opens() && !request.accept_unreadable {
            return Err(StartError::Unreadable {
                rows: check.unreadable.iter().map(|values| values.rows).sum(),
                values: check.unreadable,
            });
        }
        if !check.unregistered.is_empty() && !request.accept_unregistered {
            return Err(StartError::Unregistered {
                columns: check.unregistered,
            });
        }
        self.start_sealing_and(delay, move |sealing_from, transaction| {
            let started = Started {
                sealing_from,
                accepted_unreadable: check.unreadable,
                accepted_unregistered: check.unregistered,
                accepted_connections: connections,
            };
            Box::pin(async move { Ok(record(started, transaction).await?) })
        })
        .await
    }
}

#[cfg(test)]
mod tests;
