// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The backup Temps makes by itself before data keys seal anything.
//!
//! Sealing cannot be undone, so the way back has to exist first, and it is not
//! left to the administrator to think of it: asking for data keys makes a dump of
//! the database, reads it back, compares it with the database, and only then
//! stores the keys. When any of that fails, nothing has started.
//!
//! The dump holds the values as they are stored, sealed with the installation
//! key, and never that key. It is kept until every value was sealed again and
//! opened, and [`KEPT_AFTER_THE_WORK`] longer; then it is deleted, because it can
//! be opened with the installation key alone for as long as it exists.
//!
//! Where Temps cannot make a dump at all, or an external database refuses one, an
//! administrator confirms a backup of their own instead
//! ([`StartRequest::backup_taken`]). That is not accepted anywhere else.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr,
    EntityTrait, QueryFilter, QueryOrder, Statement,
};
use temps_entities::encryption_start_backups as backups;
use tracing::{error, info, warn};
use uuid::Uuid;

use super::start::{StartError, StartRequest, Started};
use super::{DataKeyError, DataKeys};

/// How long the backup is kept after every value was sealed again and checked.
pub const KEPT_AFTER_THE_WORK: Duration = Duration::from_secs(7 * 24 * 3600);
/// How often a running backup says that it is, and after how long without that its
/// process must have ended.
const HEARTBEAT: Duration = Duration::from_secs(15);
const ENDED_AFTER: Duration = Duration::from_secs(120);
/// How often to look whether a backup can go.
const BETWEEN_LOOKS: Duration = Duration::from_secs(3600);
/// Table with the records of the backups. A dump leaves its rows out: restored,
/// they would name a file the new database knows nothing about.
pub const RECORDS: &str = "encryption_start_backups";

/// Why there is no backup.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackupError {
    #[error("Temps cannot back up this database by itself: {reason}")]
    NotPossible { reason: String },
    #[error(
        "the backup needs about {} on the disk of {directory}, and {} are free. Make room there \
         and start again", megabytes(*.needed), megabytes(*.free)
    )]
    NoSpace {
        directory: String,
        needed: u64,
        free: u64,
    },
    #[error("the backup could not be made: {reason}")]
    Failed {
        reason: String,
        /// The database is on another machine, whose administrator may not let
        /// Temps dump it.
        external: bool,
    },
    #[error("the backup was made and does not hold what the database does: {reason}")]
    Differs { reason: String },
}

impl BackupError {
    /// Whether an administrator may confirm a backup of their own instead.
    pub fn allows_own(&self) -> bool {
        match self {
            Self::NotPossible { .. } => true,
            Self::Failed { external, .. } => *external,
            Self::NoSpace { .. } | Self::Differs { .. } => false,
        }
    }
}

/// `1234 MB`, rounded up.
fn megabytes(bytes: u64) -> String {
    format!("{} MB", bytes.div_ceil(1_000_000))
}

/// What a backup would take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupPlan {
    pub directory: String,
    /// At most, on the disk of `directory`.
    pub needed: u64,
    /// `None` when the system does not say.
    pub free: Option<u64>,
}

impl BackupPlan {
    pub fn fits(&self) -> Result<(), BackupError> {
        match self.free {
            Some(free) if free < self.needed => Err(BackupError::NoSpace {
                directory: self.directory.clone(),
                needed: self.needed,
                free,
            }),
            Some(_) | None => Ok(()),
        }
    }
}

/// A dump that was read back and holds what the database did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MadeBackup {
    pub path: String,
    pub size: u64,
    pub tables: u64,
    pub rows: u64,
    /// Values in registered columns, each compared by its digest.
    pub sealed_values: u64,
}

/// Makes the dump, and knows how much it takes.
#[async_trait::async_trait]
pub trait DatabaseBackup: Send + Sync {
    async fn plan(&self) -> Result<BackupPlan, BackupError>;
    /// The file a backup called `name` ends up in.
    fn path(&self, name: &str) -> String;
    /// Make it and compare it with the database. Leaves no file behind when it
    /// fails.
    async fn make(&self, name: &str) -> Result<MadeBackup, BackupError>;
    /// Delete what an attempt left behind whose process ended before it could:
    /// unfinished files, and containers that still work on one. Nothing is touched
    /// while a backup is being made.
    async fn remove_leftovers(&self);
    /// Delete the file and what belongs to it. One that is gone already is
    /// deleted.
    async fn delete(&self, path: &str) -> std::io::Result<()>;
}

/// Free bytes on the disk `path` is on.
pub fn free_space(path: &Path) -> Option<u64> {
    let path = std::fs::canonicalize(path).ok()?;
    let disks = sysinfo::Disks::new_with_refreshed_list().ok()?;
    disks
        .iter()
        .filter(|disk| path.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().components().count())
        .map(sysinfo::Disk::available_space)
}

/// What asking for data keys led to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    /// They were started before.
    Already,
    /// A backup of the administrator's own was accepted, and they are started.
    Started,
    /// The backup is being made. Data keys start when it is done and checked.
    BackingUp { id: Uuid, path: String },
}

/// Starts data keys, with the backup before.
pub struct GuardedStart {
    db: Arc<DatabaseConnection>,
    keys: Arc<DataKeys>,
    backup: Arc<dyn DatabaseBackup>,
}

impl GuardedStart {
    pub fn new(
        db: Arc<DatabaseConnection>,
        keys: Arc<DataKeys>,
        backup: Arc<dyn DatabaseBackup>,
    ) -> Self {
        Self { db, keys, backup }
    }

    /// The last backup somebody asked for. One whose process has ended is not
    /// running any more.
    pub async fn latest(&self) -> Result<Option<backups::Model>, DbErr> {
        self.end_abandoned().await?;
        backups::Entity::find()
            .order_by_desc(backups::Column::CreatedAt)
            .one(self.db.as_ref())
            .await
    }

    /// What a backup would take, or why an administrator has to have one.
    pub async fn plan(&self) -> Result<BackupPlan, BackupError> {
        self.backup.plan().await
    }

    /// Whether a backup of the administrator's own is accepted, and why.
    pub async fn own_backup_needed(&self) -> Result<Option<String>, DbErr> {
        if let Err(error) = self.plan().await {
            return Ok(error.allows_own().then(|| error.to_string()));
        }
        Ok(self
            .latest()
            .await?
            .filter(|last| last.state == backups::FAILED && last.own_backup_allowed)
            .and_then(|last| last.problem))
    }

    /// Check everything `request` does not waive, and then make the backup and
    /// start, while the caller goes on. `record` writes the audit entry in the
    /// transaction that starts data keys, and `published` gets what it returned
    /// after that.
    pub async fn ask<T, R, P>(
        self: &Arc<Self>,
        request: StartRequest,
        delay: Duration,
        asked_by: i32,
        record: R,
        published: P,
    ) -> Result<Asked, StartError>
    where
        T: Send + 'static,
        R: for<'t> FnOnce(
                Started,
                &'t DatabaseTransaction,
            ) -> BoxFuture<'t, Result<T, temps_core::AuditError>>
            + Send
            + 'static,
        P: FnOnce(T) + Send + 'static,
    {
        if self.keys.are_gone() {
            return Err(DataKeyError::KeysGone.into());
        }
        if self.keys.sealing_from().await?.is_some() {
            return Ok(Asked::Already);
        }
        if request.backup_taken {
            let needed = self
                .own_backup_needed()
                .await
                .map_err(|source| StartError::Records { source })?;
            if needed.is_none() {
                return Err(StartError::OwnBackupNotNeeded);
            }
            let started = self
                .keys
                .start_checked(request, None, delay, record)
                .await?;
            return Ok(match started {
                Some(recorded) => {
                    published(recorded);
                    Asked::Started
                }
                None => Asked::Already,
            });
        }
        self.keys.check_start(request).await?;
        // What an attempt left that was interrupted takes the room of this one, so
        // it goes before the room is looked at.
        self.end_abandoned()
            .await
            .map_err(|source| StartError::Records { source })?;
        self.backup.remove_leftovers().await;
        self.plan().await?.fits()?;
        // The backup then has what guards the tables too.
        super::guard::guard_every_table(self.db.as_ref()).await?;
        let id = Uuid::new_v4();
        let path = self.backup.path(&id.to_string());
        if !self
            .record_running(id, &path, asked_by)
            .await
            .map_err(|source| StartError::Records { source })?
        {
            return Err(StartError::BackupRunning);
        }
        let this = self.clone();
        tokio::spawn(async move {
            this.back_up_and_start(id, request, delay, record, published)
                .await;
        });
        Ok(Asked::BackingUp { id, path })
    }

    async fn back_up_and_start<T, R, P>(
        &self,
        id: Uuid,
        request: StartRequest,
        delay: Duration,
        record: R,
        published: P,
    ) where
        T: Send + 'static,
        R: for<'t> FnOnce(
                Started,
                &'t DatabaseTransaction,
            ) -> BoxFuture<'t, Result<T, temps_core::AuditError>>
            + Send
            + 'static,
        P: FnOnce(T) + Send + 'static,
    {
        let started = async {
            let made = self.backup.make(&id.to_string()).await?;
            info!(
                path = made.path,
                bytes = made.size,
                tables = made.tables,
                rows = made.rows,
                sealed_values = made.sealed_values,
                "The database is backed up and the backup holds everything; starting data keys"
            );
            // Looked at again: the backup can take a while.
            self.keys
                .start_checked(request, Some((id, made)), delay, record)
                .await
        };
        tokio::pin!(started);
        let mut alive = tokio::time::interval(HEARTBEAT);
        let outcome = loop {
            tokio::select! {
                outcome = &mut started => break outcome,
                _ = alive.tick() => self.say_running(id).await,
            }
        };
        match outcome {
            Ok(Some(recorded)) => published(recorded),
            // Another process started them meanwhile, with its own backup.
            Ok(None) => {
                self.fail(id, "Data keys were started in another way meanwhile", false)
                    .await
            }
            Err(error) => {
                error!(%error, "Data keys were not started, and nothing was changed");
                self.fail(id, &error.for_an_administrator(), error.allows_own_backup())
                    .await;
            }
        }
    }

    /// Whether this is the only one running.
    async fn record_running(&self, id: Uuid, path: &str, asked_by: i32) -> Result<bool, DbErr> {
        let stored = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO encryption_start_backups (id, state, requested_by, host, path) \
                 VALUES ($1, 'running', $2, $3, $4) ON CONFLICT DO NOTHING",
                [id.into(), asked_by.into(), host().into(), path.into()],
            ))
            .await?;
        Ok(stored.rows_affected() == 1)
    }

    async fn say_running(&self, id: Uuid) {
        let said = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE encryption_start_backups SET updated_at = now() \
                 WHERE id = $1 AND state = 'running'",
                [id.into()],
            ))
            .await;
        if let Err(error) = said {
            warn!(%error, "Could not note that the backup before data keys is still being made");
        }
    }

    /// Nothing has started, so there is nothing to go back from: the file goes,
    /// and the reason stays.
    async fn fail(&self, id: Uuid, problem: &str, own_backup_allowed: bool) {
        let path = self.backup.path(&id.to_string());
        if let Err(error) = self.backup.delete(&path).await {
            warn!(%error, path, "Could not delete the backup of a start that failed");
        }
        let noted = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE encryption_start_backups \
                 SET state = 'failed', problem = $2, own_backup_allowed = $3, updated_at = now(), \
                     finished_at = now() \
                 WHERE id = $1 AND state = 'running'",
                [id.into(), problem.into(), own_backup_allowed.into()],
            ))
            .await;
        if let Err(error) = noted {
            error!(%error, "Could not note why data keys were not started: {problem}");
        }
    }

    /// Note the end of backups whose process ended, and delete what this server has
    /// of them.
    async fn end_abandoned(&self) -> Result<(), DbErr> {
        let ended = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE encryption_start_backups \
                 SET state = 'failed', updated_at = now(), finished_at = now(), \
                     problem = 'Temps was stopped while it made the backup. Nothing was changed; \
                                start again' \
                 WHERE state = 'running' \
                   AND NOT updated_at BETWEEN now() - make_interval(secs => $1) \
                                          AND now() + make_interval(secs => $1) \
                 RETURNING host, path",
                [ENDED_AFTER.as_secs_f64().into()],
            ))
            .await?;
        for row in ended {
            let path: String = row.try_get("", "path")?;
            if row.try_get::<String>("", "host")? == host() || Path::new(&path).exists() {
                if let Err(error) = self.backup.delete(&path).await {
                    warn!(%error, path, "Could not delete an unfinished backup");
                }
            }
        }
        Ok(())
    }

    /// Delete the backup once every value was sealed again and opened, and
    /// [`KEPT_AFTER_THE_WORK`] has passed. While a value is left over, it stays.
    pub async fn delete_when_done(&self) -> Result<(), DbErr> {
        self.end_abandoned().await?;
        self.backup.remove_leftovers().await;
        let due = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT COALESCE(reencrypted_at < now() - make_interval(secs => $1), false) \
                        AS due FROM encryption_installation",
                [KEPT_AFTER_THE_WORK.as_secs_f64().into()],
            ))
            .await?
            .map_or(Ok(false), |row| row.try_get("", "due"))?;
        if !due {
            return Ok(());
        }
        let kept = backups::Entity::find()
            .filter(backups::Column::State.eq(backups::KEPT))
            .all(self.db.as_ref())
            .await?;
        for row in kept {
            // Another server has the file, and deletes it.
            if row.host != host() && !Path::new(&row.path).exists() {
                continue;
            }
            if let Err(error) = self.backup.delete(&row.path).await {
                warn!(%error, path = row.path, "Could not delete the backup from before data keys");
                continue;
            }
            self.db
                .execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "UPDATE encryption_start_backups \
                     SET state = 'deleted', deleted_at = now(), updated_at = now() \
                     WHERE id = $1 AND state = 'kept'",
                    [row.id.into()],
                ))
                .await?;
            info!(
                path = row.path,
                "Deleted the backup from before data keys: every value was sealed again and checked"
            );
        }
        Ok(())
    }

    /// Do that until the runtime ends.
    pub async fn keep_tidy(self: Arc<Self>) {
        loop {
            if let Err(error) = self.delete_when_done().await {
                warn!(%error, "Could not look after the backup from before data keys");
            }
            tokio::time::sleep(BETWEEN_LOOKS).await;
        }
    }
}

/// The backup `made` is the one to go back to, in the transaction that starts data
/// keys.
pub(super) async fn keep(
    transaction: &DatabaseTransaction,
    id: Uuid,
    made: &MadeBackup,
) -> Result<bool, DbErr> {
    let number = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    let kept = transaction
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE encryption_start_backups \
             SET state = 'kept', path = $2, size_bytes = $3, tables = $4, rows = $5, \
                 sealed_values = $6, updated_at = now(), finished_at = now() \
             WHERE id = $1 AND state = 'running'",
            [
                id.into(),
                made.path.as_str().into(),
                number(made.size).into(),
                number(made.tables).into(),
                number(made.rows).into(),
                number(made.sealed_values).into(),
            ],
        ))
        .await?;
    Ok(kept.rows_affected() == 1)
}

fn host() -> String {
    sysinfo::System::host_name().unwrap_or_default()
}

#[cfg(test)]
mod tests;
