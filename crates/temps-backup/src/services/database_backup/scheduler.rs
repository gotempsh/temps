// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The background half of per-database backups: start the dumps whose
//! schedule is due, delete the dumps a schedule no longer keeps, and fail the
//! runs a restart interrupted.
//!
//! Each tick reads only due schedules and expired dumps (indexed by
//! `next_run_at` and `expires_at`), at most [`TICK_BATCH`] of each, so a tick
//! costs the same however many schedules exist.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use temps_entities::{database_backup_schedules, database_backups, database_restores};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::{
    next_scheduled_run, DatabaseBackupError, DatabaseBackupService, Result, DELETION_LEASE_MINUTES,
    STATUS_COMPLETED, STATUS_DELETING, STATUS_FAILED, STATUS_PENDING, STATUS_RUNNING,
    TRIGGER_SCHEDULED,
};

/// Schedules started, and expired dumps deleted, per tick at most.
const TICK_BATCH: u64 = 20;
/// How often the loop looks for due schedules.
const TICK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// How often startup recovery is retried until the database answers.
const RECOVERY_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
/// How long an expired dump whose deletion failed waits before it is tried
/// again, so it does not hold up the dumps behind it.
const DELETE_RETRY_DELAY_MINUTES: i64 = 60;

/// What one tick did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TickReport {
    pub started: usize,
    pub skipped: usize,
    pub expired_deleted: usize,
}

impl DatabaseBackupService {
    /// Mark every backup and restore created before `started_before` (this
    /// process's start) and still pending or running as failed: nothing in
    /// this process owns them, so a restart interrupted them. Rows this
    /// process created are never touched, so this is safe to run, or retry,
    /// while the API is serving. One transaction: both tables or neither.
    pub async fn fail_interrupted(&self, started_before: DateTime<Utc>) -> Result<u64> {
        let message = "Temps restarted while this was running; start it again";
        let now = Utc::now();
        let txn = self.db.begin().await?;
        let backups = database_backups::Entity::update_many()
            .col_expr(database_backups::Column::Status, Expr::value(STATUS_FAILED))
            .col_expr(database_backups::Column::ErrorMessage, Expr::value(message))
            .col_expr(database_backups::Column::FinishedAt, Expr::value(now))
            .filter(database_backups::Column::Status.is_in([STATUS_PENDING, STATUS_RUNNING]))
            .filter(database_backups::Column::CreatedAt.lt(started_before))
            .exec(&txn)
            .await?;
        let restores = database_restores::Entity::update_many()
            .col_expr(
                database_restores::Column::Status,
                Expr::value(STATUS_FAILED),
            )
            .col_expr(
                database_restores::Column::ErrorMessage,
                Expr::value(message),
            )
            .col_expr(database_restores::Column::FinishedAt, Expr::value(now))
            .filter(database_restores::Column::Status.is_in([STATUS_PENDING, STATUS_RUNNING]))
            .filter(database_restores::Column::CreatedAt.lt(started_before))
            .exec(&txn)
            .await?;
        txn.commit().await?;
        Ok(backups.rows_affected + restores.rows_affected)
    }

    /// [`Self::fail_interrupted`], retried every [`RECOVERY_RETRY_INTERVAL`]
    /// until it succeeds (or `cancel` fires). Until then an interrupted row
    /// keeps holding its database, so a new run of the same kind on it gets
    /// a 409 rather than racing it.
    pub async fn recover_interrupted(
        &self,
        started_before: DateTime<Utc>,
        cancel: &CancellationToken,
    ) {
        self.recover_interrupted_every(started_before, cancel, RECOVERY_RETRY_INTERVAL)
            .await;
    }

    pub(crate) async fn recover_interrupted_every(
        &self,
        started_before: DateTime<Utc>,
        cancel: &CancellationToken,
        retry_interval: std::time::Duration,
    ) {
        loop {
            match self.fail_interrupted(started_before).await {
                Ok(failed) => {
                    if failed > 0 {
                        info!(
                            failed,
                            "per-database backups and restores interrupted by the restart were marked failed"
                        );
                    }
                    return;
                }
                Err(failure) => warn!(
                    error = %failure,
                    "could not mark interrupted per-database backups and restores failed; retrying"
                ),
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(retry_interval) => {}
            }
        }
    }

    /// Every minute until `cancel` fires, start the due schedules' dumps
    /// and, in a loop of its own, delete expired dumps. Retention waits on
    /// storage (up to [`super::DELETE_OBJECT_TIMEOUT`] per dump), so it never
    /// holds up the schedule scan, and a slow delete cannot make a schedule
    /// miss its run.
    pub async fn run_scheduler(&self, cancel: CancellationToken) {
        self.run_scheduler_every(cancel, TICK_INTERVAL).await;
    }

    /// [`Self::run_scheduler`] with its tick interval as a parameter, so a
    /// test can drive it without waiting a minute per tick.
    pub(crate) async fn run_scheduler_every(
        &self,
        cancel: CancellationToken,
        interval: std::time::Duration,
    ) {
        tokio::join!(
            self.every(
                &cancel,
                interval,
                "start due schedules",
                |service| async move {
                    let report = service.start_due_schedules().await?;
                    if report != TickReport::default() {
                        info!(
                            started = report.started,
                            skipped = report.skipped,
                            "per-database backup schedules started"
                        );
                    }
                    Ok(())
                }
            ),
            self.every(
                &cancel,
                interval,
                "delete expired dumps",
                |service| async move {
                    let deleted = service.delete_expired().await?;
                    if deleted > 0 {
                        info!(deleted, "expired per-database backups deleted");
                    }
                    Ok(())
                }
            ),
        );
    }

    async fn every<'a, F, Fut>(
        &'a self,
        cancel: &CancellationToken,
        period: std::time::Duration,
        what: &'static str,
        step: F,
    ) where
        F: Fn(&'a Self) -> Fut,
        Fut: std::future::Future<Output = Result<()>> + 'a,
    {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = interval.tick() => {}
            }
            if let Err(failure) = step(self).await {
                error!(error = %failure, step = what, "per-database backup scheduler step failed");
            }
        }
    }

    /// Start the due schedules' dumps, then delete expired dumps.
    pub async fn tick(&self) -> Result<TickReport> {
        let mut report = self.start_due_schedules().await?;
        report.expired_deleted = self.delete_expired().await?;
        Ok(report)
    }

    async fn start_due_schedules(&self) -> Result<TickReport> {
        let now = Utc::now();
        let due = database_backup_schedules::Entity::find()
            .filter(database_backup_schedules::Column::Enabled.eq(true))
            .filter(database_backup_schedules::Column::NextRunAt.lte(now))
            .order_by_asc(database_backup_schedules::Column::NextRunAt)
            .limit(TICK_BATCH)
            .all(self.db.as_ref())
            .await?;
        let mut report = TickReport::default();
        for schedule in due {
            // Advance first, so a schedule whose dump cannot start is not
            // retried every minute until its next run.
            if !self.advance_schedule(&schedule, now).await? {
                debug!(
                    schedule_id = schedule.id,
                    "the schedule changed since this tick read it; leaving it to the next tick"
                );
                report.skipped += 1;
                continue;
            }

            let target = match self
                .resolve_target(
                    schedule.project_id,
                    schedule.service_id,
                    &schedule.database_name,
                )
                .await
            {
                Ok(target) => target,
                Err(failure) => {
                    warn!(
                        schedule_id = schedule.id,
                        project_id = schedule.project_id,
                        service_id = schedule.service_id,
                        database = %schedule.database_name,
                        error = %failure,
                        "skipping a scheduled database backup: the database is no longer the project's"
                    );
                    report.skipped += 1;
                    continue;
                }
            };
            let unauthorized = unauthorized_sharers(
                &target.shared_with_project_ids,
                &schedule.authorized_project_ids,
            );
            if !unauthorized.is_empty() {
                let reason = unauthorized_reason(&target.database, &unauthorized);
                warn!(
                    schedule_id = schedule.id,
                    project_id = schedule.project_id,
                    database = %target.database,
                    ?unauthorized,
                    "refusing a scheduled database backup of a newly shared database"
                );
                if let Err(failure) = self.record_refused_run(&target, &schedule, reason).await {
                    error!(
                        schedule_id = schedule.id,
                        error = %failure,
                        "could not record a refused scheduled database backup"
                    );
                }
                report.skipped += 1;
                continue;
            }
            match self
                .start_backup(&target, TRIGGER_SCHEDULED, Some(&schedule), None)
                .await
            {
                Ok(_) => report.started += 1,
                Err(DatabaseBackupError::BackupAlreadyActive { .. }) => {
                    debug!(
                        schedule_id = schedule.id,
                        "a backup of this database is already running; skipping this run"
                    );
                    report.skipped += 1;
                }
                Err(failure) => {
                    warn!(
                        schedule_id = schedule.id,
                        error = %failure,
                        "could not start a scheduled database backup"
                    );
                    report.skipped += 1;
                }
            }
        }
        Ok(report)
    }

    /// Move `schedule` (as this tick read it) to its next run after `now`,
    /// disabling it if its expression no longer parses. Only if nobody
    /// changed it since it was read: a concurrent edit's expression and next
    /// run win, and this returns `false`.
    pub(crate) async fn advance_schedule(
        &self,
        schedule: &database_backup_schedules::Model,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let next_run = match next_scheduled_run(&schedule.cron_expression, now) {
            Ok(next_run) => next_run,
            Err(failure) => {
                warn!(
                    schedule_id = schedule.id,
                    error = %failure,
                    "disabling a per-database backup schedule whose expression no longer parses"
                );
                None
            }
        };
        let advanced = database_backup_schedules::Entity::update_many()
            .col_expr(
                database_backup_schedules::Column::NextRunAt,
                Expr::value(next_run),
            )
            .col_expr(
                database_backup_schedules::Column::LastRunAt,
                Expr::value(Some(now)),
            )
            .col_expr(
                database_backup_schedules::Column::Enabled,
                Expr::value(next_run.is_some()),
            )
            .col_expr(
                database_backup_schedules::Column::UpdatedAt,
                Expr::value(now),
            )
            .filter(database_backup_schedules::Column::Id.eq(schedule.id))
            .filter(database_backup_schedules::Column::Enabled.eq(true))
            .filter(
                database_backup_schedules::Column::CronExpression
                    .eq(schedule.cron_expression.clone()),
            )
            .filter(database_backup_schedules::Column::NextRunAt.eq(schedule.next_run_at))
            .exec(self.db.as_ref())
            .await?;
        Ok(advanced.rows_affected > 0)
    }

    /// Delete the finished dumps whose schedule's retention has passed. A
    /// dump whose object cannot be deleted is kept, and tried again next
    /// tick.
    async fn delete_expired(&self) -> Result<usize> {
        let now = Utc::now();
        // Two bounded queries, each served by a partial index, so a tick
        // reads what is due rather than the backup history: finished dumps
        // past their expiry (`database_backups_expiry_idx`), and dumps whose
        // deletion was abandoned, its claim having outlived the lease,
        // whether or not they expire (`database_backups_deleting_idx`).
        let mut expired = database_backups::Entity::find()
            .filter(database_backups::Column::ExpiresAt.lte(now))
            .filter(database_backups::Column::Status.is_in([STATUS_COMPLETED, STATUS_FAILED]))
            .order_by_asc(database_backups::Column::ExpiresAt)
            .limit(TICK_BATCH)
            .all(self.db.as_ref())
            .await?;
        let abandoned = database_backups::Entity::find()
            .filter(database_backups::Column::Status.eq(STATUS_DELETING))
            .filter(
                Condition::any()
                    .add(database_backups::Column::DeletionClaimedAt.is_null())
                    .add(
                        database_backups::Column::DeletionClaimedAt
                            .lt(now - chrono::Duration::minutes(DELETION_LEASE_MINUTES)),
                    ),
            )
            .order_by_asc(database_backups::Column::DeletionClaimedAt)
            .limit(TICK_BATCH)
            .all(self.db.as_ref())
            .await?;
        expired.extend(abandoned);
        let mut deleted = 0;
        for backup in expired {
            match self.delete_backup_row(&backup).await {
                Ok(()) => deleted += 1,
                Err(DatabaseBackupError::BackupBeingDeleted { claimed_at, .. }) => debug!(
                    backup_id = backup.id,
                    %claimed_at,
                    "an expired database backup is already being deleted"
                ),
                Err(DatabaseBackupError::BackupInUse { restore_id, .. }) => debug!(
                    backup_id = backup.id,
                    restore_id,
                    "an expired database backup is being restored; deleting it after the restore"
                ),
                Err(failure) => {
                    warn!(
                        backup_id = backup.id,
                        error = %failure,
                        "could not delete an expired database backup; retrying in an hour"
                    );
                    // Move it behind the rest, so one failing dump does not
                    // keep every later one from being deleted.
                    let retry_at =
                        Utc::now() + chrono::Duration::minutes(DELETE_RETRY_DELAY_MINUTES);
                    if let Err(failure) = database_backups::Entity::update_many()
                        .col_expr(
                            database_backups::Column::ExpiresAt,
                            Expr::value(Some(retry_at)),
                        )
                        .filter(database_backups::Column::Id.eq(backup.id))
                        .exec(self.db.as_ref())
                        .await
                    {
                        error!(
                            backup_id = backup.id,
                            error = %failure,
                            "could not postpone the deletion of an expired database backup"
                        );
                    }
                }
            }
        }
        Ok(deleted)
    }
}

/// The projects now sharing the database that the schedule was not
/// authorized for when it was made.
/// Why a scheduled dump of `database` was refused: `unauthorized` started
/// sharing it after its schedule was made.
pub(crate) fn unauthorized_reason(database: &str, unauthorized: &[i32]) -> String {
    format!(
        "Not backed up: database '{database}' is now also used by projects {unauthorized:?}, \
         which this schedule was not authorized for. Delete and re-create the schedule as \
         someone allowed to back it up in those projects."
    )
}

pub(crate) fn unauthorized_sharers(sharing: &[i32], authorized: &[i32]) -> Vec<i32> {
    sharing
        .iter()
        .copied()
        .filter(|project_id| !authorized.contains(project_id))
        .collect()
}
