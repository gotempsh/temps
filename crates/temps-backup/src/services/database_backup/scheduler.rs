// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The background half of per-database backups: start the dumps whose
//! schedule is due, delete the dumps a schedule no longer keeps, and fail the
//! runs a restart interrupted.
//!
//! Each tick reads only due schedules and expired dumps (indexed by
//! `next_run_at` and `expires_at`), at most [`TICK_BATCH`] of each, so a tick
//! costs the same however many schedules exist.

use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
    QuerySelect, Set,
};
use temps_entities::{database_backup_schedules, database_backups, database_restores};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::{
    next_run_after, DatabaseBackupError, DatabaseBackupService, Result, STATUS_COMPLETED,
    STATUS_FAILED, STATUS_PENDING, STATUS_RUNNING, TRIGGER_SCHEDULED,
};

/// Schedules started, and expired dumps deleted, per tick at most.
const TICK_BATCH: u64 = 20;
/// How often the loop looks for due schedules.
const TICK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// What one tick did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TickReport {
    pub started: usize,
    pub skipped: usize,
    pub expired_deleted: usize,
}

impl DatabaseBackupService {
    /// Mark every backup and restore still pending or running as failed. Run
    /// once at startup, before the API serves requests: nothing in this
    /// process owns them, so they were interrupted by the restart.
    pub async fn fail_interrupted(&self) -> Result<u64> {
        let message = "Temps restarted while this was running; start it again";
        let backups = database_backups::Entity::update_many()
            .col_expr(database_backups::Column::Status, Expr::value(STATUS_FAILED))
            .col_expr(database_backups::Column::ErrorMessage, Expr::value(message))
            .col_expr(
                database_backups::Column::FinishedAt,
                Expr::value(Utc::now()),
            )
            .filter(database_backups::Column::Status.is_in([STATUS_PENDING, STATUS_RUNNING]))
            .exec(self.db.as_ref())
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
            .col_expr(
                database_restores::Column::FinishedAt,
                Expr::value(Utc::now()),
            )
            .filter(database_restores::Column::Status.is_in([STATUS_PENDING, STATUS_RUNNING]))
            .exec(self.db.as_ref())
            .await?;
        Ok(backups.rows_affected + restores.rows_affected)
    }

    /// Run [`Self::tick`] every minute until `cancel` fires.
    pub async fn run_scheduler(&self, cancel: CancellationToken) {
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = interval.tick() => {}
            }
            match self.tick().await {
                Ok(report) if report != TickReport::default() => {
                    info!(
                        started = report.started,
                        skipped = report.skipped,
                        expired_deleted = report.expired_deleted,
                        "per-database backup scheduler tick"
                    );
                }
                Ok(_) => {}
                Err(failure) => {
                    error!(error = %failure, "per-database backup scheduler tick failed");
                }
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
            let next_run = match next_run_after(&schedule.cron_expression, now) {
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
            let mut advanced = schedule.clone().into_active_model();
            advanced.next_run_at = Set(next_run);
            advanced.last_run_at = Set(Some(now));
            if next_run.is_none() {
                advanced.enabled = Set(false);
            }
            advanced.update(self.db.as_ref()).await?;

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

    /// Delete the finished dumps whose schedule's retention has passed. A
    /// dump whose object cannot be deleted is kept, and tried again next
    /// tick.
    async fn delete_expired(&self) -> Result<usize> {
        let expired = database_backups::Entity::find()
            .filter(database_backups::Column::ExpiresAt.lte(Utc::now()))
            .filter(database_backups::Column::Status.is_in([STATUS_COMPLETED, STATUS_FAILED]))
            .order_by_asc(database_backups::Column::ExpiresAt)
            .limit(TICK_BATCH)
            .all(self.db.as_ref())
            .await?;
        let mut deleted = 0;
        for backup in expired {
            match self.delete_backup_row(&backup).await {
                Ok(()) => deleted += 1,
                Err(failure) => warn!(
                    backup_id = backup.id,
                    error = %failure,
                    "could not delete an expired database backup; retrying next tick"
                ),
            }
        }
        Ok(deleted)
    }
}
