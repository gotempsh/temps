// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Back up, restore and download **one** project's database on a shared
//! PostgreSQL or MariaDB server.
//!
//! Several projects can each have their own database on one server: a link
//! gives a project the database named after it (or its environment, or a
//! custom name; see `ExternalServiceManager::linked_databases`). A
//! whole-server backup holds all of them, so it cannot be handed to one
//! project's members. This module dumps a single database instead
//! (`pg_dump -Fc`, or `mariadb-dump | gzip`), keeps the dump in the
//! instance's default backup storage, and loads it back into a database on
//! the same server: a new one unless the caller explicitly asks to replace
//! one of their own project's databases.
//!
//! Every operation is keyed by the project: a dump belongs to the project
//! whose database it is, and the handlers authorize the caller against that
//! project's role (viewer sees, deployer backs up now, admin and owner
//! schedule, restore and download).
//!
//! Runs execute in background tasks, at most [`MAX_CONCURRENT_OPERATIONS`]
//! at a time, each recorded in a row whose status the API reports. Runs a
//! restart interrupted are marked failed at startup ([`DatabaseBackupService::fail_interrupted`]).

pub mod engine;
mod error;
mod scheduler;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, SubsecRound, Utc};
use cron::Schedule;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use temps_entities::{
    database_backup_schedules, database_backups, database_restores, external_services,
    project_services, s3_sources,
};
use temps_providers::services::replay_that_may_run;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use super::restore::find_active_destructive_run;

pub use engine::{
    is_reserved_database, is_safe_database_name, DatabaseDumpError, DatabaseEngine, ServerAccess,
};
pub use error::DatabaseBackupError;

/// Dumps and restores that run at once, across every project. Each holds a
/// `docker exec` and one upload part (at most a few MiB) in memory.
pub const MAX_CONCURRENT_OPERATIONS: usize = 2;
/// The longest a schedule may keep its dumps.
pub const MAX_RETENTION_DAYS: i32 = 3650;
/// Where an administrator configures the backup storage.
pub const STORAGE_SETUP_PATH: &str = "/backups";

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_RUNNING: &str = "running";
pub const STATUS_COMPLETED: &str = "completed";
pub const STATUS_FAILED: &str = "failed";
/// A dump whose stored object is being deleted. Restores and downloads need
/// `completed`, so none can start from it; a delete that did not finish
/// leaves it here, and the next delete (by hand or by retention) retries it.
pub const STATUS_DELETING: &str = "deleting";
/// How long a deletion claim is live. A claim older than this was abandoned
/// (its process stopped) and may be taken over, by hand or by retention.
pub(crate) const DELETION_LEASE_MINUTES: i64 = 60;
/// The longest a dump's object delete may take; far inside the lease.
pub(crate) const DELETE_OBJECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
pub const TRIGGER_MANUAL: &str = "manual";
pub const TRIGGER_SCHEDULED: &str = "scheduled";

type Result<T> = std::result::Result<T, DatabaseBackupError>;

/// One database a project reads from a server it is linked to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDatabase {
    pub project_id: i32,
    pub service_id: i32,
    pub service_name: String,
    pub service_type: String,
    pub engine: DatabaseEngine,
    pub database: String,
    /// Set when the link gives each environment its own database.
    pub environment_id: Option<i32>,
    pub environment_name: Option<String>,
    /// Other projects whose link gives them this same database.
    pub shared_with_project_ids: Vec<i32>,
    /// Why this database cannot be backed up on its own here, if it cannot.
    pub unsupported_reason: Option<String>,
}

/// Whether dumps can be kept, for callers who may not see the storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageStatus {
    pub configured: bool,
    pub reason: Option<String>,
    pub setup_path: Option<String>,
}

/// A dump to stream to the caller.
pub struct DumpDownload {
    pub body: aws_sdk_s3::primitives::ByteStream,
    pub content_length: Option<i64>,
    pub content_type: &'static str,
    pub file_name: String,
}

/// A page of rows and the total across pages.
#[derive(Debug, Clone)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

/// Changes to a schedule; `None` keeps the current value.
#[derive(Debug, Clone, Default)]
pub struct ScheduleChanges {
    pub cron_expression: Option<String>,
    pub retention_days: Option<i32>,
    pub enabled: Option<bool>,
}

/// A schedule to create.
#[derive(Debug, Clone)]
pub struct NewSchedule {
    pub service_id: i32,
    pub database: String,
    pub cron_expression: String,
    pub retention_days: i32,
    pub enabled: bool,
}

#[derive(Clone)]
pub struct DatabaseBackupService {
    db: Arc<DatabaseConnection>,
    manager: Arc<temps_providers::ExternalServiceManager>,
    encryption: Arc<temps_core::EncryptionService>,
    docker: Arc<temps_core::DockerHandle>,
    permits: Arc<Semaphore>,
}

impl DatabaseBackupService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        manager: Arc<temps_providers::ExternalServiceManager>,
        encryption: Arc<temps_core::EncryptionService>,
        docker: Arc<temps_core::DockerHandle>,
    ) -> Self {
        Self {
            db,
            manager,
            encryption,
            docker,
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_OPERATIONS)),
        }
    }

    // ── Which databases a project has ─────────────────────────────────────

    /// Every PostgreSQL and MariaDB database `project_id`'s links give it,
    /// ordered by service, then environment. Four queries whatever the
    /// number of links.
    pub async fn project_databases(&self, project_id: i32) -> Result<Vec<ProjectDatabase>> {
        let links = project_services::Entity::find()
            .filter(project_services::Column::ProjectId.eq(project_id))
            .all(self.db.as_ref())
            .await?;
        if links.is_empty() {
            return Ok(Vec::new());
        }
        let services = external_services::Entity::find()
            .filter(external_services::Column::Id.is_in(links.iter().map(|link| link.service_id)))
            .order_by_asc(external_services::Column::Id)
            .all(self.db.as_ref())
            .await?;
        let services: Vec<(external_services::Model, DatabaseEngine)> = services
            .into_iter()
            .filter_map(|service| {
                DatabaseEngine::from_service_type(&service.service_type)
                    .map(|engine| (service, engine))
            })
            .collect();
        let service_ids: Vec<i32> = services.iter().map(|(service, _)| service.id).collect();
        let linked = self
            .manager
            .linked_databases_on_services(&service_ids)
            .await
            .map_err(|error| DatabaseBackupError::Links {
                service_ids: service_ids.clone(),
                reason: error.to_string(),
            })?;
        Ok(databases_of_project(project_id, &services, linked))
    }

    /// The database `database` on `service_id` if it is one of
    /// `project_id`'s and can be backed up on its own.
    pub async fn resolve_target(
        &self,
        project_id: i32,
        service_id: i32,
        database: &str,
    ) -> Result<ProjectDatabase> {
        let target = self
            .project_databases(project_id)
            .await?
            .into_iter()
            .find(|candidate| candidate.service_id == service_id && candidate.database == database)
            .ok_or_else(|| DatabaseBackupError::DatabaseNotLinked {
                project_id,
                service_id,
                database: database.to_string(),
            })?;
        if let Some(reason) = &target.unsupported_reason {
            return Err(DatabaseBackupError::Unsupported {
                service_id,
                service_name: target.service_name.clone(),
                database: database.to_string(),
                reason: reason.clone(),
            });
        }
        Ok(target)
    }

    pub async fn storage_status(&self) -> Result<StorageStatus> {
        Ok(match self.default_source().await? {
            Some(_) => StorageStatus {
                configured: true,
                reason: None,
                setup_path: None,
            },
            None => StorageStatus {
                configured: false,
                reason: Some(DatabaseBackupError::StorageNotConfigured.to_string()),
                setup_path: Some(STORAGE_SETUP_PATH.to_string()),
            },
        })
    }

    async fn default_source(&self) -> Result<Option<s3_sources::Model>> {
        Ok(s3_sources::Entity::find()
            .filter(s3_sources::Column::IsDefault.eq(true))
            .one(self.db.as_ref())
            .await?)
    }

    // ── Backups ───────────────────────────────────────────────────────────

    /// Record a pending dump of `target` and start it in the background.
    pub async fn start_backup(
        &self,
        target: &ProjectDatabase,
        trigger: &'static str,
        schedule: Option<&database_backup_schedules::Model>,
        user_id: Option<i32>,
    ) -> Result<database_backups::Model> {
        let source = self
            .default_source()
            .await?
            .ok_or(DatabaseBackupError::StorageNotConfigured)?;
        let now = Utc::now();
        let row = database_backups::ActiveModel {
            project_id: Set(target.project_id),
            service_id: Set(target.service_id),
            database_name: Set(target.database.clone()),
            engine: Set(target.engine.as_str().to_string()),
            format: Set(target.engine.format().to_string()),
            status: Set(STATUS_PENDING.to_string()),
            trigger: Set(trigger.to_string()),
            schedule_id: Set(schedule.map(|schedule| schedule.id)),
            s3_source_id: Set(Some(source.id)),
            expires_at: Set(schedule
                .map(|schedule| now + chrono::Duration::days(i64::from(schedule.retention_days)))),
            created_by: Set(user_id),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .map_err(|error| {
            if DatabaseBackupError::is_unique_violation(&error) {
                DatabaseBackupError::BackupAlreadyActive {
                    service_id: target.service_id,
                    database: target.database.clone(),
                }
            } else {
                DatabaseBackupError::Database(error)
            }
        })?;
        info!(
            backup_id = row.id,
            project_id = row.project_id,
            service_id = row.service_id,
            database = %row.database_name,
            trigger,
            "database backup queued"
        );
        let this = self.clone();
        let backup_id = row.id;
        tokio::spawn(async move { this.run_backup(backup_id).await });
        Ok(row)
    }

    /// Record a scheduled run that was refused before it started, as a
    /// failed backup the project can see, kept for the schedule's retention.
    pub(crate) async fn record_refused_run(
        &self,
        target: &ProjectDatabase,
        schedule: &database_backup_schedules::Model,
        reason: String,
    ) -> Result<database_backups::Model> {
        let now = Utc::now();
        Ok(database_backups::ActiveModel {
            project_id: Set(target.project_id),
            service_id: Set(target.service_id),
            database_name: Set(target.database.clone()),
            engine: Set(target.engine.as_str().to_string()),
            format: Set(target.engine.format().to_string()),
            status: Set(STATUS_FAILED.to_string()),
            trigger: Set(TRIGGER_SCHEDULED.to_string()),
            schedule_id: Set(Some(schedule.id)),
            error_message: Set(Some(reason)),
            expires_at: Set(Some(
                now + chrono::Duration::days(i64::from(schedule.retention_days)),
            )),
            created_at: Set(now),
            finished_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await?)
    }

    async fn run_backup(&self, backup_id: i32) {
        let Ok(_permit) = Arc::clone(&self.permits).acquire_owned().await else {
            return;
        };
        let row = match database_backups::Entity::find_by_id(backup_id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(row)) if row.status == STATUS_PENDING => row,
            Ok(_) => return,
            Err(error) => {
                error!(backup_id, error = %error, "could not load database backup to run it");
                return;
            }
        };
        let refusal = match self.start_refusal(&row).await {
            Ok(refusal) => refusal,
            Err(failure) => Some(format!(
                "Not backed up: could not check which projects now share the database: {failure}"
            )),
        };
        if let Some(reason) = refusal {
            warn!(
                backup_id,
                schedule_id = row.schedule_id,
                database = %row.database_name,
                reason = %reason,
                "refusing a queued database backup"
            );
            // Retried like any outcome: a row left `pending` would hold its
            // database's active-backup slot until the next restart.
            let mut refused = row.clone().into_active_model();
            refused.status = Set(STATUS_FAILED.to_string());
            refused.error_message = Set(Some(reason));
            refused.finished_at = Set(Some(Utc::now()));
            let still_pending = Condition::all()
                .add(database_backups::Column::Id.eq(backup_id))
                .add(database_backups::Column::Status.eq(STATUS_PENDING));
            if let Err(error) = persist_with_retry(self.db.as_ref(), refused, still_pending).await {
                error!(
                    backup_id,
                    error = %error,
                    "could not record a refused database backup; startup recovery fails it"
                );
            }
            return;
        }
        let mut running = row.clone().into_active_model();
        running.status = Set(STATUS_RUNNING.to_string());
        running.started_at = Set(Some(Utc::now()));
        if let Err(error) = running.update(self.db.as_ref()).await {
            error!(backup_id, error = %error, "could not mark database backup running");
            return;
        }

        let outcome = self.execute_backup(&row).await;
        let mut finished = row.clone().into_active_model();
        finished.finished_at = Set(Some(Utc::now()));
        match &outcome {
            Ok((key, size)) => {
                finished.status = Set(STATUS_COMPLETED.to_string());
                finished.s3_key = Set(Some(key.clone()));
                finished.size_bytes = Set(Some(i64::try_from(*size).unwrap_or(i64::MAX)));
                info!(
                    backup_id,
                    service_id = row.service_id,
                    database = %row.database_name,
                    size_bytes = size,
                    "database backup completed"
                );
            }
            Err(failure) => {
                finished.status = Set(STATUS_FAILED.to_string());
                finished.error_message = Set(Some(failure.to_string()));
                error!(
                    backup_id,
                    service_id = row.service_id,
                    database = %row.database_name,
                    error = %failure,
                    "database backup failed"
                );
            }
        }
        let still_running = Condition::all()
            .add(database_backups::Column::Id.eq(backup_id))
            .add(database_backups::Column::Status.eq(STATUS_RUNNING));
        match persist_with_retry(self.db.as_ref(), finished, still_running).await {
            Ok(0) => warn!(
                backup_id,
                "a database backup's row moved on before its outcome was written; left as it is"
            ),
            Ok(_) => {}
            Err(error) => {
                error!(backup_id, error = %error, "could not record the database backup's outcome");
            }
        }
    }

    /// Why a queued dump may not start now that it has a slot, if so. It
    /// may have waited behind other dumps, and in the meantime its project
    /// may have stopped linking the database, or (for a scheduled dump)
    /// another project may have started sharing it; both are checked again
    /// here, as they were when the dump was queued.
    async fn start_refusal(&self, row: &database_backups::Model) -> Result<Option<String>> {
        let target = match self
            .resolve_target(row.project_id, row.service_id, &row.database_name)
            .await
        {
            Ok(target) => target,
            Err(DatabaseBackupError::DatabaseNotLinked { .. }) => {
                return Ok(Some(format!(
                    "Not backed up: project {} no longer uses database '{}' on this server",
                    row.project_id, row.database_name
                )));
            }
            Err(DatabaseBackupError::Unsupported { reason, .. }) => {
                return Ok(Some(format!("Not backed up: {reason}")));
            }
            Err(failure) => return Err(failure),
        };
        if row.trigger != TRIGGER_SCHEDULED {
            return Ok(None);
        }
        let schedule = match row.schedule_id {
            Some(schedule_id) => {
                database_backup_schedules::Entity::find_by_id(schedule_id)
                    .one(self.db.as_ref())
                    .await?
            }
            None => None,
        };
        let Some(schedule) = schedule else {
            return Ok(Some(
                "Not backed up: its schedule was deleted before the backup started".to_string(),
            ));
        };
        let unauthorized = scheduler::unauthorized_sharers(
            &target.shared_with_project_ids,
            &schedule.authorized_project_ids,
        );
        Ok((!unauthorized.is_empty())
            .then(|| scheduler::unauthorized_reason(&row.database_name, &unauthorized)))
    }

    async fn execute_backup(&self, row: &database_backups::Model) -> Result<(String, u64)> {
        let service = self.service(row.service_id).await?;
        let engine = DatabaseEngine::from_stored(&row.engine).ok_or_else(|| {
            DatabaseBackupError::Unsupported {
                service_id: service.id,
                service_name: service.name.clone(),
                database: row.database_name.clone(),
                reason: format!("unknown engine '{}'", row.engine),
            }
        })?;
        let s3_source_id = row
            .s3_source_id
            .ok_or(DatabaseBackupError::StorageNotConfigured)?;
        let (source, client) = self.storage(s3_source_id, "upload the dump").await?;
        let docker = self.docker("dump a database")?;
        let access = self.server_access(&service, engine, &docker).await?;
        let key = engine::dump_key(
            &source.bucket_path,
            engine,
            &service.name,
            &row.database_name,
            row.id,
            row.created_at,
        );
        let size = access
            .dump_to_s3(
                &docker,
                client,
                &source.bucket_name,
                &key,
                &row.database_name,
                &CancellationToken::new(),
            )
            .await?;
        Ok((key, size))
    }

    pub async fn list_backups(
        &self,
        project_id: i32,
        service_id: Option<i32>,
        database: Option<&str>,
        page: u64,
        page_size: u64,
    ) -> Result<Page<database_backups::Model>> {
        let mut query = database_backups::Entity::find()
            .filter(database_backups::Column::ProjectId.eq(project_id));
        if let Some(service_id) = service_id {
            query = query.filter(database_backups::Column::ServiceId.eq(service_id));
        }
        if let Some(database) = database {
            query = query.filter(database_backups::Column::DatabaseName.eq(database));
        }
        let paginator = query
            .order_by_desc(database_backups::Column::CreatedAt)
            .order_by_desc(database_backups::Column::Id)
            .paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let items = paginator.fetch_page(page.saturating_sub(1)).await?;
        Ok(Page {
            items,
            total,
            page,
            page_size,
        })
    }

    pub async fn get_backup(
        &self,
        project_id: i32,
        backup_id: i32,
    ) -> Result<database_backups::Model> {
        database_backups::Entity::find_by_id(backup_id)
            .filter(database_backups::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(DatabaseBackupError::BackupNotFound {
                project_id,
                backup_id,
            })
    }

    /// Delete a finished dump: its object first, then its row, so a failed
    /// object delete never leaves an object Temps no longer knows about.
    pub async fn delete_backup(
        &self,
        project_id: i32,
        backup_id: i32,
    ) -> Result<database_backups::Model> {
        let backup = self.get_backup(project_id, backup_id).await?;
        if backup.status == STATUS_PENDING || backup.status == STATUS_RUNNING {
            return Err(DatabaseBackupError::BackupActive {
                backup_id,
                status: backup.status,
            });
        }
        self.delete_backup_row(&backup).await?;
        Ok(backup)
    }

    /// Delete a dump's object, then its row.
    ///
    /// The dump is first claimed in a short transaction under its row lock,
    /// which restore admission also takes (see [`Self::start_restore`]): it is
    /// refused while a restore that reads it has not finished, or while
    /// another caller's claim on it is live, and otherwise marked `deleting`,
    /// so no restore or download can start from it. The object is then
    /// deleted with no transaction or lock held, so a slow or failing S3 call
    /// never ties up a pooled connection. If it fails, the dump goes back to
    /// its previous status and keeps its row.
    ///
    /// The claim belongs to this caller (it is identified by its
    /// `deletion_claimed_at`): only this caller may release it or delete the
    /// row, so a caller whose abandoned claim was taken over can never undo
    /// or finish the new owner's delete.
    async fn delete_backup_row(&self, backup: &database_backups::Model) -> Result<()> {
        let Some((claimed, claim)) = self.claim_for_deletion(backup.id).await? else {
            return Ok(());
        };
        let engine =
            DatabaseEngine::from_stored(&claimed.engine).unwrap_or(DatabaseEngine::Postgres);
        let object = match (claimed.s3_source_id, claimed.s3_key.as_deref()) {
            (Some(s3_source_id), Some(key))
                if engine::key_belongs_to(key, engine, &claimed.database_name, claimed.id) =>
            {
                Some((s3_source_id, key))
            }
            (Some(_), Some(key)) => {
                warn!(
                    backup_id = claimed.id,
                    key,
                    "a database backup's stored location is not its own; deleting the row only"
                );
                None
            }
            _ => None,
        };
        if let Some((s3_source_id, key)) = object {
            match self.delete_object(s3_source_id, key).await {
                Ok(()) => {}
                Err(ObjectDeleteFailure::NotSent(failure)) => {
                    self.release_deletion_claim(&claimed, claim).await;
                    return Err(failure);
                }
                Err(ObjectDeleteFailure::MaybeSent(failure)) => {
                    // The object may be gone already: keep the dump
                    // `deleting` so it is never offered again, and let a
                    // later delete (retention, once the lease lapses) finish.
                    warn!(
                        backup_id = claimed.id,
                        error = %failure,
                        "a database dump's delete may or may not have reached storage; it stays \
                         'deleting' and is retried once its claim lapses"
                    );
                    return Err(failure);
                }
            }
        }
        let deleted = database_backups::Entity::delete_many()
            .filter(database_backups::Column::Id.eq(claimed.id))
            .filter(database_backups::Column::DeletionClaimedAt.eq(claim))
            .exec(self.db.as_ref())
            .await?;
        if deleted.rows_affected == 0 {
            warn!(
                backup_id = claimed.id,
                "a database backup's deletion claim was taken over while its dump was deleted; \
                 the new owner deletes the row"
            );
        }
        Ok(())
    }

    /// Mark the dump `deleting` under its row lock, unless a pending or
    /// running restore reads it or another caller's claim is live. Returns
    /// the row as it was before the claim and this caller's claim, or `None`
    /// when the dump is already gone.
    async fn claim_for_deletion(
        &self,
        backup_id: i32,
    ) -> Result<Option<(database_backups::Model, DateTime<Utc>)>> {
        let txn = self.db.begin().await?;
        let Some(locked) = database_backups::Entity::find_by_id(backup_id)
            .lock_exclusive()
            .one(&txn)
            .await?
        else {
            return Ok(None);
        };
        let now = Utc::now();
        if let (STATUS_DELETING, Some(claimed_at)) =
            (locked.status.as_str(), locked.deletion_claimed_at)
        {
            if claimed_at > now - chrono::Duration::minutes(DELETION_LEASE_MINUTES) {
                return Err(DatabaseBackupError::BackupBeingDeleted {
                    backup_id: locked.id,
                    claimed_at,
                });
            }
        }
        if let Some(restore) = database_restores::Entity::find()
            .filter(database_restores::Column::BackupId.eq(locked.id))
            .filter(database_restores::Column::Status.is_in([STATUS_PENDING, STATUS_RUNNING]))
            .one(&txn)
            .await?
        {
            return Err(DatabaseBackupError::BackupInUse {
                backup_id: locked.id,
                restore_id: restore.id,
            });
        }
        // PostgreSQL keeps microseconds; the claim is compared by value.
        let claim = now.trunc_subsecs(6);
        database_backups::Entity::update_many()
            .col_expr(
                database_backups::Column::Status,
                Expr::value(STATUS_DELETING),
            )
            .col_expr(
                database_backups::Column::DeletionClaimedAt,
                Expr::value(claim),
            )
            .filter(database_backups::Column::Id.eq(locked.id))
            .exec(&txn)
            .await?;
        txn.commit().await?;
        Ok(Some((locked, claim)))
    }

    /// Put a dump whose object could not be deleted back to the status it
    /// had before [`Self::claim_for_deletion`], if `claim` is still the
    /// dump's claim. A dump that was already `deleting` (an abandoned claim
    /// this caller took over) keeps `deleting`, and retention retries it once
    /// this claim's lease runs out.
    async fn release_deletion_claim(
        &self,
        claimed: &database_backups::Model,
        claim: DateTime<Utc>,
    ) {
        if claimed.status == STATUS_DELETING {
            return;
        }
        let previous = claimed.status.as_str();
        if let Err(failure) = database_backups::Entity::update_many()
            .col_expr(database_backups::Column::Status, Expr::value(previous))
            .col_expr(
                database_backups::Column::DeletionClaimedAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            )
            .filter(database_backups::Column::Id.eq(claimed.id))
            .filter(database_backups::Column::Status.eq(STATUS_DELETING))
            .filter(database_backups::Column::DeletionClaimedAt.eq(claim))
            .exec(self.db.as_ref())
            .await
        {
            error!(
                backup_id = claimed.id,
                status = previous,
                error = %failure,
                "could not return a database backup to its status after its dump could not be \
                 deleted; it stays 'deleting' and retention retries it once the claim lapses"
            );
        }
    }

    /// Delete the dump's object, bounded well inside the claim's lease so a
    /// claim is never taken over while its owner may still delete.
    async fn delete_object(
        &self,
        s3_source_id: i32,
        key: &str,
    ) -> std::result::Result<(), ObjectDeleteFailure> {
        let (source, client) = self
            .storage(s3_source_id, "delete the dump")
            .await
            .map_err(ObjectDeleteFailure::NotSent)?;
        let storage_error = |reason: String| DatabaseBackupError::Storage {
            s3_source_id,
            operation: "delete the dump",
            reason,
        };
        let sent = client
            .delete_object()
            .bucket(&source.bucket_name)
            .key(key)
            .send();
        match tokio::time::timeout(DELETE_OBJECT_TIMEOUT, sent).await {
            Ok(Ok(_)) => Ok(()),
            // Storage answered with an error, or the request was never
            // built: the object is still there.
            Ok(Err(
                error @ (aws_sdk_s3::error::SdkError::ServiceError(_)
                | aws_sdk_s3::error::SdkError::ConstructionFailure(_)),
            )) => Err(ObjectDeleteFailure::NotSent(storage_error(
                aws_sdk_s3::error::DisplayErrorContext(&error).to_string(),
            ))),
            Ok(Err(error)) => Err(ObjectDeleteFailure::MaybeSent(storage_error(
                aws_sdk_s3::error::DisplayErrorContext(&error).to_string(),
            ))),
            Err(_) => Err(ObjectDeleteFailure::MaybeSent(storage_error(format!(
                "no answer within {} seconds",
                DELETE_OBJECT_TIMEOUT.as_secs()
            )))),
        }
    }

    /// The other projects whose links resolve, now, to the database `backup`
    /// was taken from. Releasing or copying the dump needs the caller's
    /// permission in each of them too.
    pub async fn projects_sharing_backup(
        &self,
        backup: &database_backups::Model,
    ) -> Result<Vec<i32>> {
        let engine =
            DatabaseEngine::from_stored(&backup.engine).unwrap_or(DatabaseEngine::Postgres);
        let linked = self
            .manager
            .linked_databases_on_services(&[backup.service_id])
            .await
            .map_err(|error| DatabaseBackupError::Links {
                service_ids: vec![backup.service_id],
                reason: error.to_string(),
            })?;
        Ok(projects_sharing(
            engine,
            &linked,
            backup.service_id,
            &backup.database_name,
            backup.project_id,
        ))
    }

    /// Open a completed dump for streaming to the caller.
    pub async fn open_download(&self, project_id: i32, backup_id: i32) -> Result<DumpDownload> {
        let backup = self.get_backup(project_id, backup_id).await?;
        let (s3_source_id, key) = completed_location(&backup, "downloaded")?;
        let engine =
            DatabaseEngine::from_stored(&backup.engine).unwrap_or(DatabaseEngine::Postgres);
        let (source, client) = self.storage(s3_source_id, "download the dump").await?;
        let object = client
            .get_object()
            .bucket(&source.bucket_name)
            .key(&key)
            .send()
            .await
            .map_err(|error| DatabaseBackupError::Storage {
                s3_source_id,
                operation: "download the dump",
                reason: aws_sdk_s3::error::DisplayErrorContext(&error).to_string(),
            })?;
        Ok(DumpDownload {
            content_length: object.content_length,
            body: object.body,
            content_type: engine.content_type(),
            file_name: download_file_name(&backup, engine),
        })
    }

    // ── Restores ──────────────────────────────────────────────────────────

    /// Restore `backup_id` into `target_database` (by default a new database
    /// named after the source and the time) on the server it was taken from.
    /// An existing database is replaced only when `overwrite` is set and it
    /// is one of `project_id`'s own databases that no other project shares.
    pub async fn start_restore(
        &self,
        project_id: i32,
        backup_id: i32,
        target_database: Option<String>,
        overwrite: bool,
        user_id: Option<i32>,
    ) -> Result<database_restores::Model> {
        let backup = self.get_backup(project_id, backup_id).await?;
        completed_location(&backup, "restored")?;
        let service = self.service(backup.service_id).await?;
        let engine = DatabaseEngine::from_service_type(&service.service_type)
            .filter(|engine| engine.as_str() == backup.engine)
            .ok_or_else(|| DatabaseBackupError::Unsupported {
                service_id: service.id,
                service_name: service.name.clone(),
                database: backup.database_name.clone(),
                reason: format!(
                    "the service is now '{}', and the backup is a {} dump",
                    service.service_type, backup.engine
                ),
            })?;
        if let Some(reason) = unsupported_reason(&service, &backup.database_name) {
            return Err(DatabaseBackupError::Unsupported {
                service_id: service.id,
                service_name: service.name.clone(),
                database: backup.database_name.clone(),
                reason,
            });
        }
        let target = match target_database {
            Some(name) => validate_target_name(engine, &name)?,
            None => default_restore_name(&backup.database_name, Utc::now()),
        };

        let docker = self.docker("restore a database")?;
        let access = self.server_access(&service, engine, &docker).await?;
        let exists = access.database_exists(&docker, &target).await?;
        if exists && !overwrite {
            return Err(DatabaseBackupError::TargetExists {
                service_id: service.id,
                database: target,
            });
        }
        if exists {
            refuse_server_owned(&access, &target)?;
            self.require_own_unshared(project_id, service.id, &target)
                .await?;
        }

        let row = self
            .record_restore(&backup, service.id, &target, exists, user_id)
            .await?;
        info!(
            restore_id = row.id,
            backup_id,
            project_id,
            service_id = service.id,
            target = %target,
            overwrite = exists,
            "database restore queued"
        );
        let this = self.clone();
        let restore_id = row.id;
        tokio::spawn(async move { this.run_restore(restore_id).await });
        Ok(row)
    }

    /// Record a restore of `backup` into `target`, unless something it must not
    /// overlap with is under way.
    async fn record_restore(
        &self,
        backup: &database_backups::Model,
        service_id: i32,
        target: &str,
        exists: bool,
        user_id: Option<i32>,
    ) -> Result<database_restores::Model> {
        // Record the restore while holding the dump's row lock, which a
        // delete also takes: either the delete sees this restore and refuses,
        // or this sees the dump gone.
        let txn = self.db.begin().await?;
        let locked = database_backups::Entity::find_by_id(backup.id)
            .filter(database_backups::Column::ProjectId.eq(backup.project_id))
            .lock_shared()
            .one(&txn)
            .await?
            .ok_or(DatabaseBackupError::BackupNotFound {
                project_id: backup.project_id,
                backup_id: backup.id,
            })?;
        completed_location(&locked, "restored")?;
        // An in-place restore of the service takes this lock before it looks for
        // restores like this one, so only one of the two can start.
        external_services::Entity::find_by_id(service_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(DatabaseBackupError::ServiceNotFound { service_id })?;
        if let Some(restore_run_id) = in_place_restore_writing(&txn, service_id).await? {
            txn.rollback().await?;
            return Err(DatabaseBackupError::ServiceBeingRestored {
                service_id,
                restore_run_id,
            });
        }
        let row = database_restores::ActiveModel {
            project_id: Set(backup.project_id),
            service_id: Set(service_id),
            backup_id: Set(Some(backup.id)),
            source_database: Set(backup.database_name.clone()),
            target_database: Set(target.to_string()),
            overwrite: Set(exists),
            status: Set(STATUS_PENDING.to_string()),
            created_by: Set(user_id),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(|error| {
            if DatabaseBackupError::is_unique_violation(&error) {
                DatabaseBackupError::RestoreAlreadyActive {
                    service_id,
                    database: target.to_string(),
                }
            } else {
                DatabaseBackupError::Database(error)
            }
        })?;
        txn.commit().await?;
        Ok(row)
    }

    async fn run_restore(&self, restore_id: i32) {
        let Ok(_permit) = Arc::clone(&self.permits).acquire_owned().await else {
            return;
        };
        let row = match database_restores::Entity::find_by_id(restore_id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(row)) if row.status == STATUS_PENDING => row,
            Ok(_) => return,
            Err(error) => {
                error!(restore_id, error = %error, "could not load database restore to run it");
                return;
            }
        };
        let mut running = row.clone().into_active_model();
        running.status = Set(STATUS_RUNNING.to_string());
        running.started_at = Set(Some(Utc::now()));
        if let Err(error) = running.update(self.db.as_ref()).await {
            error!(restore_id, error = %error, "could not mark database restore running");
            return;
        }

        let outcome = self.execute_restore(&row).await;
        let mut finished = row.clone().into_active_model();
        finished.finished_at = Set(Some(Utc::now()));
        match &outcome {
            Ok(()) => {
                finished.status = Set(STATUS_COMPLETED.to_string());
                info!(
                    restore_id,
                    service_id = row.service_id,
                    target = %row.target_database,
                    "database restore completed"
                );
            }
            Err(failure) => {
                finished.status = Set(STATUS_FAILED.to_string());
                finished.error_message = Set(Some(failure.to_string()));
                error!(
                    restore_id,
                    service_id = row.service_id,
                    target = %row.target_database,
                    error = %failure,
                    "database restore failed"
                );
            }
        }
        let still_running = Condition::all()
            .add(database_restores::Column::Id.eq(restore_id))
            .add(database_restores::Column::Status.eq(STATUS_RUNNING));
        match persist_with_retry(self.db.as_ref(), finished, still_running).await {
            Ok(0) => warn!(
                restore_id,
                "a database restore's row moved on before its outcome was written; left as it is"
            ),
            Ok(_) => {}
            Err(error) => {
                error!(restore_id, error = %error, "could not record the database restore's outcome");
            }
        }
    }

    async fn execute_restore(&self, row: &database_restores::Model) -> Result<()> {
        let backup_id = row.backup_id.ok_or(DatabaseBackupError::BackupNotFound {
            project_id: row.project_id,
            backup_id: 0,
        })?;
        let backup = self.get_backup(row.project_id, backup_id).await?;
        let (s3_source_id, key) = completed_location(&backup, "restored")?;
        let service = self.service(row.service_id).await?;
        let engine = DatabaseEngine::from_stored(&backup.engine).ok_or_else(|| {
            DatabaseBackupError::Unsupported {
                service_id: service.id,
                service_name: service.name.clone(),
                database: backup.database_name.clone(),
                reason: format!("unknown engine '{}'", backup.engine),
            }
        })?;
        if row.overwrite {
            // The restore may have waited for a slot: check again, right
            // before dropping it, that the target is still only this
            // project's database.
            self.require_own_unshared(row.project_id, service.id, &row.target_database)
                .await?;
        }
        let (source, client) = self.storage(s3_source_id, "read the dump").await?;
        let docker = self.docker("restore a database")?;
        let access = self.server_access(&service, engine, &docker).await?;
        if row.overwrite {
            refuse_server_owned(&access, &row.target_database)?;
        }
        restore_into(
            &access,
            &docker,
            &client,
            &source.bucket_name,
            &key,
            &row.target_database,
            row.overwrite,
        )
        .await
    }

    pub async fn list_restores(
        &self,
        project_id: i32,
        page: u64,
        page_size: u64,
    ) -> Result<Page<database_restores::Model>> {
        let paginator = database_restores::Entity::find()
            .filter(database_restores::Column::ProjectId.eq(project_id))
            .order_by_desc(database_restores::Column::CreatedAt)
            .order_by_desc(database_restores::Column::Id)
            .paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let items = paginator.fetch_page(page.saturating_sub(1)).await?;
        Ok(Page {
            items,
            total,
            page,
            page_size,
        })
    }

    pub async fn get_restore(
        &self,
        project_id: i32,
        restore_id: i32,
    ) -> Result<database_restores::Model> {
        database_restores::Entity::find_by_id(restore_id)
            .filter(database_restores::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(DatabaseBackupError::RestoreNotFound {
                project_id,
                restore_id,
            })
    }

    // ── Schedules ─────────────────────────────────────────────────────────

    pub async fn list_schedules(
        &self,
        project_id: i32,
        page: u64,
        page_size: u64,
    ) -> Result<Page<database_backup_schedules::Model>> {
        let paginator = database_backup_schedules::Entity::find()
            .filter(database_backup_schedules::Column::ProjectId.eq(project_id))
            .order_by_desc(database_backup_schedules::Column::CreatedAt)
            .order_by_desc(database_backup_schedules::Column::Id)
            .paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let items = paginator.fetch_page(page.saturating_sub(1)).await?;
        Ok(Page {
            items,
            total,
            page,
            page_size,
        })
    }

    pub async fn get_schedule(
        &self,
        project_id: i32,
        schedule_id: i32,
    ) -> Result<database_backup_schedules::Model> {
        database_backup_schedules::Entity::find_by_id(schedule_id)
            .filter(database_backup_schedules::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(DatabaseBackupError::ScheduleNotFound {
                project_id,
                schedule_id,
            })
    }

    /// Create a schedule for `target`, which the caller resolved (and was
    /// authorized for) through [`Self::resolve_target`].
    pub async fn create_schedule(
        &self,
        target: &ProjectDatabase,
        schedule: &NewSchedule,
        user_id: Option<i32>,
    ) -> Result<database_backup_schedules::Model> {
        let next_run = next_run_after(&schedule.cron_expression, Utc::now())?;
        validate_retention(schedule.retention_days)?;
        if self.default_source().await?.is_none() {
            return Err(DatabaseBackupError::StorageNotConfigured);
        }
        database_backup_schedules::ActiveModel {
            project_id: Set(target.project_id),
            service_id: Set(target.service_id),
            database_name: Set(target.database.clone()),
            cron_expression: Set(schedule.cron_expression.clone()),
            retention_days: Set(schedule.retention_days),
            enabled: Set(schedule.enabled),
            authorized_project_ids: Set(target.shared_with_project_ids.clone()),
            next_run_at: Set(next_run),
            created_by: Set(user_id),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .map_err(|error| {
            if DatabaseBackupError::is_unique_violation(&error) {
                DatabaseBackupError::ScheduleExists {
                    project_id: target.project_id,
                    service_id: target.service_id,
                    database: target.database.clone(),
                }
            } else {
                DatabaseBackupError::Database(error)
            }
        })
    }

    /// Change only the fields `changes` carries. A new expression gets its
    /// own next run; re-enabling recomputes the next run from the stored
    /// expression, and only if nobody changed that expression meanwhile.
    pub async fn update_schedule(
        &self,
        project_id: i32,
        schedule_id: i32,
        changes: ScheduleChanges,
    ) -> Result<database_backup_schedules::Model> {
        if let Some(retention_days) = changes.retention_days {
            validate_retention(retention_days)?;
        }
        let now = Utc::now();
        let new_expression = match &changes.cron_expression {
            Some(expression) => Some((expression.clone(), next_run_after(expression, now)?)),
            None => None,
        };
        // Three tries: each is lost only to a concurrent change of the
        // expression this one did not set.
        for _ in 0..3 {
            let current = self.get_schedule(project_id, schedule_id).await?;
            let mut update = database_backup_schedules::Entity::update_many()
                .col_expr(
                    database_backup_schedules::Column::UpdatedAt,
                    Expr::value(now),
                )
                .filter(database_backup_schedules::Column::Id.eq(schedule_id))
                .filter(database_backup_schedules::Column::ProjectId.eq(project_id));
            if let Some((expression, next_run)) = &new_expression {
                update = update
                    .col_expr(
                        database_backup_schedules::Column::CronExpression,
                        Expr::value(expression.clone()),
                    )
                    .col_expr(
                        database_backup_schedules::Column::NextRunAt,
                        Expr::value(*next_run),
                    );
            } else if changes.enabled == Some(true) && !current.enabled {
                let next_run = next_scheduled_run(&current.cron_expression, now)?;
                update = update
                    .col_expr(
                        database_backup_schedules::Column::NextRunAt,
                        Expr::value(next_run),
                    )
                    .filter(
                        database_backup_schedules::Column::CronExpression
                            .eq(current.cron_expression.clone()),
                    );
            }
            if let Some(retention_days) = changes.retention_days {
                update = update.col_expr(
                    database_backup_schedules::Column::RetentionDays,
                    Expr::value(retention_days),
                );
            }
            if let Some(enabled) = changes.enabled {
                update = update.col_expr(
                    database_backup_schedules::Column::Enabled,
                    Expr::value(enabled),
                );
            }
            if update.exec(self.db.as_ref()).await?.rows_affected > 0 {
                return self.get_schedule(project_id, schedule_id).await;
            }
        }
        Err(DatabaseBackupError::Validation {
            field: "cron_expression",
            message: format!(
                "schedule {schedule_id} kept changing while it was being updated; try again"
            ),
        })
    }

    pub async fn delete_schedule(
        &self,
        project_id: i32,
        schedule_id: i32,
    ) -> Result<database_backup_schedules::Model> {
        let schedule = self.get_schedule(project_id, schedule_id).await?;
        database_backup_schedules::Entity::delete_by_id(schedule.id)
            .exec(self.db.as_ref())
            .await?;
        Ok(schedule)
    }

    // ── Shared helpers ────────────────────────────────────────────────────

    /// `database` on `service_id` is one of `project_id`'s databases and no
    /// other project's link resolves to it: the only database a restore may
    /// replace.
    async fn require_own_unshared(
        &self,
        project_id: i32,
        service_id: i32,
        database: &str,
    ) -> Result<()> {
        let own = self
            .project_databases(project_id)
            .await?
            .into_iter()
            .find(|candidate| candidate.service_id == service_id && candidate.database == database);
        match own {
            Some(own) if own.shared_with_project_ids.is_empty() => Ok(()),
            _ => Err(DatabaseBackupError::OverwriteNotOwned {
                project_id,
                service_id,
                database: database.to_string(),
            }),
        }
    }

    async fn service(&self, service_id: i32) -> Result<external_services::Model> {
        external_services::Entity::find_by_id(service_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(DatabaseBackupError::ServiceNotFound { service_id })
    }

    async fn storage(
        &self,
        s3_source_id: i32,
        operation: &'static str,
    ) -> Result<(s3_sources::Model, aws_sdk_s3::Client)> {
        crate::engines::v2_common::load_and_build_s3_client(
            self.db.as_ref(),
            &self.encryption,
            s3_source_id,
            "temps-database-backup",
        )
        .await
        .map_err(|error| DatabaseBackupError::Storage {
            s3_source_id,
            operation,
            reason: error.to_string(),
        })
    }

    fn docker(&self, operation: &'static str) -> Result<Arc<bollard::Docker>> {
        self.docker
            .require()
            .map_err(|error| DatabaseBackupError::DockerUnavailable {
                operation,
                reason: error.reason,
            })
    }

    /// The container and admin credentials of `service`, with the way to
    /// reach PostgreSQL inside it already chosen.
    async fn server_access(
        &self,
        service: &external_services::Model,
        engine: DatabaseEngine,
        docker: &bollard::Docker,
    ) -> Result<ServerAccess> {
        let config = match service.config.as_deref() {
            Some(encrypted) => self.encryption.decrypt_string(encrypted).map_err(|error| {
                DatabaseBackupError::ServiceConfig {
                    service_id: service.id,
                    reason: format!("decrypting it failed: {error}"),
                }
            })?,
            None => "{}".to_string(),
        };
        let mut access = server_access_from_config(service, engine, &config)?;
        access.probe(docker).await?;
        Ok(access)
    }
}

/// Load the dump at `key` into `target`: drop and recreate it when
/// `replace` is set, create it otherwise. A database this call created is
/// dropped again when the load fails, so a failed restore leaves nothing
/// behind.
pub(crate) async fn restore_into(
    access: &ServerAccess,
    docker: &bollard::Docker,
    client: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
    target: &str,
    replace: bool,
) -> Result<()> {
    // Open the dump first: if it cannot be read, the target is untouched.
    let body = engine::open_dump(client, bucket, key).await?;
    // Replacing a database first cuts off anything still connected to it,
    // such as the client of a restore a restart interrupted after it had
    // sent the whole dump, so nothing writes into the replacement: on
    // PostgreSQL `DROP DATABASE … WITH (FORCE)` terminates those sessions,
    // on MariaDB `end_sessions` kills them first, since its drop only waits
    // for statements in flight. Without `replace`, an existing target is
    // refused before this point.
    if replace {
        access.end_sessions(docker, target).await?;
        access.drop_database(docker, target).await?;
    }
    access.create_database(docker, target).await?;
    let loaded = access
        .restore_from_s3(docker, body, bucket, key, target, &CancellationToken::new())
        .await;
    if let Err(failure) = loaded {
        if let Err(cleanup) = access.drop_database(docker, target).await {
            warn!(
                service_id = access.service_id,
                target,
                error = %cleanup,
                "could not drop the database a failed restore created"
            );
        }
        return Err(failure.into());
    }
    Ok(())
}

/// The restore run that writes into the whole service, or may still do so.
async fn in_place_restore_writing<C: ConnectionTrait>(
    conn: &C,
    service_id: i32,
) -> Result<Option<i32>> {
    if let Some(run) = find_active_destructive_run(conn, service_id).await? {
        return Ok(Some(run.id));
    }
    Ok(replay_that_may_run(conn, service_id).await?)
}

/// Refuse to replace one of the server's own databases, which a project's
/// custom link may name but never owns.
fn refuse_server_owned(access: &ServerAccess, target: &str) -> Result<()> {
    if access.is_server_owned(target) {
        return Err(DatabaseBackupError::Validation {
            field: "target_database",
            message: format!(
                "'{target}' is the server's own database (the one it was created with, or a \
                 system database), so a restore may not replace it; restore into a new database"
            ),
        });
    }
    Ok(())
}

/// The admin credentials stored in a service's decrypted configuration.
pub(crate) fn server_access_from_config(
    service: &external_services::Model,
    engine: DatabaseEngine,
    config_json: &str,
) -> Result<ServerAccess> {
    let params: serde_json::Value =
        serde_json::from_str(config_json).map_err(|error| DatabaseBackupError::ServiceConfig {
            service_id: service.id,
            reason: format!("it is not JSON: {error}"),
        })?;
    let text = |key: &str| {
        params
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let (user, password) = match engine {
        DatabaseEngine::Postgres => (
            text("username").unwrap_or_else(|| "postgres".to_string()),
            text("password").unwrap_or_default(),
        ),
        DatabaseEngine::Mariadb => (
            "root".to_string(),
            text("root_password").ok_or_else(|| DatabaseBackupError::ServiceConfig {
                service_id: service.id,
                reason: "it has no root password".to_string(),
            })?,
        ),
    };
    Ok(ServerAccess {
        engine,
        service_id: service.id,
        container: crate::engines::dispatch::service_container_name(service),
        user,
        password,
        over_tcp: false,
        configured_database: text("database").or_else(|| text("db_name")),
    })
}

/// Why one database of `service` cannot be dumped from this server, if so.
pub(crate) fn unsupported_reason(
    service: &external_services::Model,
    database: &str,
) -> Option<String> {
    if let Some(node_id) = service.node_id {
        return Some(format!(
            "it runs on worker node {node_id}; per-database backups run only for servers on the \
             Temps host so far, so back up the whole server instead"
        ));
    }
    if service.topology == "cluster" {
        return Some(
            "it is a cluster; per-database backups run only for single servers so far".to_string(),
        );
    }
    if !is_safe_database_name(database) {
        return Some(format!(
            "its name '{database}' has characters other than letters, digits and '_'"
        ));
    }
    None
}

/// Turn every link-resolved database into the project's own list, noting
/// which other projects read the same database.
pub(crate) fn databases_of_project(
    project_id: i32,
    services: &[(external_services::Model, DatabaseEngine)],
    linked: Vec<(i32, temps_providers::services::LinkedDatabase)>,
) -> Vec<ProjectDatabase> {
    let mut databases: Vec<ProjectDatabase> = Vec::new();
    for (service, engine) in services {
        let on_service: Vec<(i32, String, &temps_providers::services::LinkedDatabase)> = linked
            .iter()
            .filter(|(service_id, _)| *service_id == service.id)
            .map(|(_, linked)| (linked.project_id, name_on(*engine, linked), linked))
            .collect();
        for (owner, name, linked) in &on_service {
            if *owner != project_id
                || databases
                    .iter()
                    .any(|known| known.service_id == service.id && &known.database == name)
            {
                continue;
            }
            let shared_with_project_ids: BTreeSet<i32> = on_service
                .iter()
                .filter(|(other, other_name, _)| *other != project_id && other_name == name)
                .map(|(other, _, _)| *other)
                .collect();
            databases.push(ProjectDatabase {
                project_id,
                service_id: service.id,
                service_name: service.name.clone(),
                service_type: service.service_type.clone(),
                engine: *engine,
                database: name.clone(),
                environment_id: linked
                    .environment
                    .as_ref()
                    .map(|environment| environment.id),
                environment_name: linked
                    .environment
                    .as_ref()
                    .map(|environment| environment.name.clone()),
                shared_with_project_ids: shared_with_project_ids.into_iter().collect(),
                unsupported_reason: unsupported_reason(service, name),
            });
        }
    }
    databases
}

/// Why a dump's object delete failed, by whether storage may have deleted
/// it anyway.
enum ObjectDeleteFailure {
    /// The object is certainly still there: the storage could not be
    /// reached or configured, or it answered with an error.
    NotSent(DatabaseBackupError),
    /// The request may have reached storage (a timeout, a dropped
    /// connection): the object may be gone.
    MaybeSent(DatabaseBackupError),
}

/// Attempts [`persist_with_retry`] makes, waiting 1, 2, 4 and 8 seconds
/// between them.
const OUTCOME_WRITE_ATTEMPTS: u32 = 5;

/// Write a finished run's row, retrying a failed write with backoff: the
/// dump or restore already happened and is not run again, and a row left
/// `running` would hold its database until the next restart.
///
/// The write applies only where `only_where` still holds (the row is still
/// `running`), so a retry of a write that did land, after something else
/// moved the row on (a delete claimed the dump), cannot undo that. Returns
/// the rows written: 0 means the row had already moved on.
pub(crate) async fn persist_with_retry<A>(
    db: &DatabaseConnection,
    active: A,
    only_where: Condition,
) -> std::result::Result<u64, sea_orm::DbErr>
where
    A: ActiveModelTrait + Send + Clone,
{
    let mut attempt = 1;
    loop {
        match <A::Entity as EntityTrait>::update_many()
            .set(active.clone())
            .filter(only_where.clone())
            .exec(db)
            .await
        {
            Ok(result) => return Ok(result.rows_affected),
            Err(error) if attempt < OUTCOME_WRITE_ATTEMPTS => {
                warn!(attempt, error = %error, "could not record a finished run; retrying");
                tokio::time::sleep(std::time::Duration::from_secs(1 << (attempt - 1))).await;
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// The name a link's database has on a server of `engine`: what that
/// engine's provider makes of the link's scoped name.
fn name_on(engine: DatabaseEngine, linked: &temps_providers::services::LinkedDatabase) -> String {
    match engine {
        DatabaseEngine::Postgres => linked.database.clone(),
        DatabaseEngine::Mariadb => {
            temps_providers::externalsvc::MariaDbService::normalize_database_name(&linked.scope)
        }
    }
}

/// The projects other than `except` whose links resolve to `database` on
/// `service_id`, in ascending order.
pub(crate) fn projects_sharing(
    engine: DatabaseEngine,
    linked: &[(i32, temps_providers::services::LinkedDatabase)],
    service_id: i32,
    database: &str,
    except: i32,
) -> Vec<i32> {
    linked
        .iter()
        .filter(|(on, linked)| {
            *on == service_id && linked.project_id != except && name_on(engine, linked) == database
        })
        .map(|(_, linked)| linked.project_id)
        .collect::<BTreeSet<i32>>()
        .into_iter()
        .collect()
}

/// The location of a completed dump, or why it has none.
fn completed_location(
    backup: &database_backups::Model,
    operation: &'static str,
) -> Result<(i32, String)> {
    match (
        backup.status.as_str(),
        backup.s3_source_id,
        backup.s3_key.clone(),
    ) {
        (STATUS_COMPLETED, Some(source), Some(key)) => {
            let engine =
                DatabaseEngine::from_stored(&backup.engine).unwrap_or(DatabaseEngine::Postgres);
            if engine::key_belongs_to(&key, engine, &backup.database_name, backup.id) {
                Ok((source, key))
            } else {
                Err(DatabaseBackupError::Storage {
                    s3_source_id: source,
                    operation: "find the dump",
                    reason: format!(
                        "the stored location of database backup {} is not where its dump is \
                         kept; refusing to use it",
                        backup.id
                    ),
                })
            }
        }
        (STATUS_COMPLETED, None, _) => Err(DatabaseBackupError::Storage {
            s3_source_id: 0,
            operation: "find the dump",
            reason: format!(
                "the backup storage database backup {} was kept in has been removed",
                backup.id
            ),
        }),
        (status, _, _) => Err(DatabaseBackupError::BackupNotCompleted {
            backup_id: backup.id,
            status: status.to_string(),
            operation,
        }),
    }
}

/// `<database>-<when>.<ext>`: the name a downloaded dump is saved as.
pub(crate) fn download_file_name(
    backup: &database_backups::Model,
    engine: DatabaseEngine,
) -> String {
    format!(
        "{}-{}.{}",
        backup.database_name,
        backup.created_at.format("%Y%m%dT%H%M%SZ"),
        engine.file_extension()
    )
}

/// `<source>_restored_<YYYYMMDDHHMMSS>`, cut so it fits 63 bytes.
pub(crate) fn default_restore_name(source: &str, at: DateTime<Utc>) -> String {
    let suffix = format!("_restored_{}", at.format("%Y%m%d%H%M%S"));
    let mut end = source.len().min(63 - suffix.len());
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &source[..end])
}

fn validate_target_name(engine: DatabaseEngine, name: &str) -> Result<String> {
    if !is_safe_database_name(name) {
        return Err(DatabaseBackupError::Validation {
            field: "target_database",
            message: format!(
                "'{name}' must be 1 to 63 bytes of letters, digits and '_', not starting with a \
                 digit"
            ),
        });
    }
    if is_reserved_database(engine, name) {
        return Err(DatabaseBackupError::Validation {
            field: "target_database",
            message: format!("'{name}' is one of the server's own databases"),
        });
    }
    Ok(name.to_string())
}

fn validate_retention(retention_days: i32) -> Result<()> {
    if (1..=MAX_RETENTION_DAYS).contains(&retention_days) {
        Ok(())
    } else {
        Err(DatabaseBackupError::Validation {
            field: "retention_days",
            message: format!("{retention_days} must be between 1 and {MAX_RETENTION_DAYS}"),
        })
    }
}

/// How far ahead [`next_run_after`] checks that a schedule never fires twice
/// within an hour: a year covers every day-of-month, weekday and month
/// combination a cron expression can single out.
const CRON_CHECK_WINDOW_DAYS: i64 = 366;

fn parse_cron(cron_expression: &str) -> Result<Schedule> {
    Schedule::from_str(cron_expression).map_err(|error| DatabaseBackupError::Validation {
        field: "cron_expression",
        message: format!(
            "'{cron_expression}' is not a cron expression (six fields, seconds first, in UTC, \
             e.g. '0 0 3 * * *' for daily at 03:00): {error}"
        ),
    })
}

/// Validate `cron_expression` for a schedule being saved, and return the next
/// time it fires after `now`. It must parse and never fire twice within an
/// hour over the coming year, whatever time it is saved at.
pub(crate) fn next_run_after(
    cron_expression: &str,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    let schedule = parse_cron(cron_expression)?;
    let horizon = now + chrono::Duration::days(CRON_CHECK_WINDOW_DAYS);
    let mut previous: Option<DateTime<Utc>> = None;
    // At most hourly over a year is under 8,800 runs; anything denser fails
    // at its first short gap, so this loop is bounded either way.
    for run in schedule.after(&now).take_while(|run| *run <= horizon) {
        if let Some(previous) = previous {
            if run - previous < chrono::Duration::hours(1) {
                return Err(DatabaseBackupError::Validation {
                    field: "cron_expression",
                    message: format!(
                        "'{cron_expression}' fires more than once an hour (at {previous} and \
                         {run}); back up at most hourly"
                    ),
                });
            }
        }
        previous = Some(run);
    }
    Ok(schedule.after(&now).next())
}

/// The next time a saved schedule fires after `now`, for the scheduler.
/// Frequency was checked when the schedule was saved and is not checked
/// again, so a valid schedule never disables itself.
pub(crate) fn next_scheduled_run(
    cron_expression: &str,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    Ok(parse_cron(cron_expression)?.after(&now).next())
}
