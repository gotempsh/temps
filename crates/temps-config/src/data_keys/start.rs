// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What has to be true before an installation starts sealing with data keys.
//!
//! There is no way back afterwards but the backup from before, so the start is
//! refused until there is one ([`super::backup`]), every stored value opens, and no
//! other release of Temps uses the database. The last two can be waived by name,
//! for a value that is lost already or a connection that is not Temps.

use std::time::Duration;

use futures::future::BoxFuture;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, FromQueryResult, Statement,
};
use temps_database::APPLICATION_NAME;

use super::backup::{keep, BackupError, MadeBackup};
use super::{DataKeyError, DataKeys};
use crate::reencryption::UnreadableValues;
use crate::stored_values_check::{
    check_stored_values, check_stored_values_next, StoredValuesCheck, StoredValuesCheckError,
};

/// PostgreSQL's own tools an administrator may have open. Temps never connects
/// under these names.
const TOOLS: [&str; 3] = ["psql", "pg_dump", "pg_dumpall"];

/// How many things a refusal names.
const NAMED: usize = 5;

/// What an administrator confirms. Every field left out is a refusal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StartRequest {
    /// The administrator has a backup of the database, and of the encryption key,
    /// from before. Accepted only where Temps cannot make one itself.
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
    /// The backup Temps made; `None` when the administrator confirmed their own.
    pub backup: Option<MadeBackup>,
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
        "Temps backs up the database itself before it starts data keys, so `backup_taken` is not \
         needed and not accepted. Leave it out"
    )]
    OwnBackupNotNeeded,
    #[error("a backup for the start of data keys is being made already")]
    BackupRunning,
    #[error("data keys were not started, and nothing was changed: {0}")]
    Backup(#[from] BackupError),
    #[error("database error while keeping the records of the backup: {source}")]
    Records { source: DbErr },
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

impl StartError {
    /// Whether an administrator may confirm a backup of their own instead.
    pub fn allows_own_backup(&self) -> bool {
        matches!(self, Self::Backup(error) if error.allows_own())
    }

    /// The text without what the database said, which is for the log.
    pub fn for_an_administrator(&self) -> String {
        match self {
            Self::Connections { .. }
            | Self::Records { .. }
            | Self::Audit(_)
            | Self::Check(_)
            | Self::DataKey(DataKeyError::Database { .. }) => {
                "The server could not start data keys. Its log has the reason".to_string()
            }
            Self::BackupNotConfirmed
            | Self::OwnBackupNotNeeded
            | Self::BackupRunning
            | Self::Backup(_)
            | Self::Unreadable { .. }
            | Self::Unregistered { .. }
            | Self::OtherConnections { .. }
            | Self::DataKey(_) => self.to_string(),
        }
    }
}

/// What the look before the start found, and the administrator accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    unreadable: Vec<UnreadableValues>,
    unregistered: Vec<String>,
    connections: Vec<OtherConnection>,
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

    /// Whether everything holds that `request` does not waive.
    pub async fn check_start(&self, request: StartRequest) -> Result<Accepted, StartError> {
        self.look_before_start(request, false).await
    }

    /// `waits` for a check that is running already, instead of refusing.
    async fn look_before_start(
        &self,
        request: StartRequest,
        waits: bool,
    ) -> Result<Accepted, StartError> {
        self.require_own_keys(self.db.as_ref()).await?;
        let connections = self.other_connections().await?;
        if !connections.is_empty() && !request.accept_other_connections {
            return Err(StartError::OtherConnections { connections });
        }
        let check = if waits {
            check_stored_values_next(self.db.as_ref(), &self.encryption).await?
        } else {
            self.check_stored_values().await?
        };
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
        Ok(Accepted {
            unreadable: check.unreadable,
            unregistered: check.unregistered,
            connections,
        })
    }

    /// [`Self::start_sealing`], once [`Self::check_start`] passes and there is a
    /// `backup`: the one Temps made, or one the administrator confirms with
    /// `request`. `record` writes the audit entry in the same transaction: there is
    /// no start without one. An installation that has started already is left alone,
    /// and the answer is `None`.
    pub async fn start_checked<T, R>(
        &self,
        request: StartRequest,
        backup: Option<(uuid::Uuid, MadeBackup)>,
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
        if backup.is_none() && !request.backup_taken {
            return Err(StartError::BackupNotConfirmed);
        }
        // Somebody looking at the settings must not cost a backup its start.
        let accepted = self.look_before_start(request, backup.is_some()).await?;
        self.start_sealing_and(delay, move |sealing_from, transaction| {
            Box::pin(async move {
                let backup = match backup {
                    Some((id, made)) => {
                        // It is not running any more when another process took this
                        // one for ended, and deleted the file.
                        if !keep(transaction, id, &made)
                            .await
                            .map_err(|source| StartError::Records { source })?
                        {
                            return Err(StartError::Backup(BackupError::Failed {
                                reason: "it took too long to answer. Start again".to_string(),
                                external: false,
                            }));
                        }
                        Some(made)
                    }
                    None => None,
                };
                let started = Started {
                    sealing_from,
                    backup,
                    accepted_unreadable: accepted.unreadable,
                    accepted_unregistered: accepted.unregistered,
                    accepted_connections: accepted.connections,
                };
                Ok(record(started, transaction).await?)
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests;
