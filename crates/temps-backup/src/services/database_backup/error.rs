// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Errors of per-database backups, restores and schedules.

use super::engine::DatabaseDumpError;

#[derive(Debug, thiserror::Error)]
pub enum DatabaseBackupError {
    #[error(
        "Project {project_id} has no database '{database}' on external service {service_id}: \
         its link to that service gives its apps another database, or it is not linked to it"
    )]
    DatabaseNotLinked {
        project_id: i32,
        service_id: i32,
        database: String,
    },

    #[error("External service {service_id} not found")]
    ServiceNotFound { service_id: i32 },

    #[error("Database backup {backup_id} not found in project {project_id}")]
    BackupNotFound { project_id: i32, backup_id: i32 },

    #[error("Database restore {restore_id} not found in project {project_id}")]
    RestoreNotFound { project_id: i32, restore_id: i32 },

    #[error("Database backup schedule {schedule_id} not found in project {project_id}")]
    ScheduleNotFound { project_id: i32, schedule_id: i32 },

    #[error(
        "Database '{database}' on external service {service_id} ('{service_name}') cannot be \
         backed up on its own: {reason}"
    )]
    Unsupported {
        service_id: i32,
        service_name: String,
        database: String,
        reason: String,
    },

    #[error(
        "No backup storage is configured on this Temps: an administrator must add an S3 source \
         and mark it as the default before databases can be backed up"
    )]
    StorageNotConfigured,

    #[error(
        "A backup of database '{database}' on external service {service_id} is already pending \
         or running"
    )]
    BackupAlreadyActive { service_id: i32, database: String },

    #[error(
        "A restore into database '{database}' on external service {service_id} is already \
         pending or running"
    )]
    RestoreAlreadyActive { service_id: i32, database: String },

    #[error(
        "Restore run {restore_run_id} is writing into external service {service_id}, or may still \
         be, so nothing was restored. Try again once that run says that it ended"
    )]
    ServiceBeingRestored {
        service_id: i32,
        restore_run_id: i32,
    },

    #[error(
        "A schedule already backs up database '{database}' on external service {service_id} for \
         project {project_id}; change that schedule instead"
    )]
    ScheduleExists {
        project_id: i32,
        service_id: i32,
        database: String,
    },

    #[error(
        "Database '{database}' already exists on external service {service_id}. Choose another \
         target_database, or set overwrite to true to replace it with the backup"
    )]
    TargetExists { service_id: i32, database: String },

    #[error(
        "Database '{database}' on external service {service_id} is not one of project \
         {project_id}'s databases, so a restore may not overwrite it"
    )]
    OverwriteNotOwned {
        project_id: i32,
        service_id: i32,
        database: String,
    },

    #[error("Database backup {backup_id} is {status}; only a completed backup can be {operation}")]
    BackupNotCompleted {
        backup_id: i32,
        status: String,
        operation: &'static str,
    },

    #[error("Database backup {backup_id} is {status} and cannot be deleted until it ends")]
    BackupActive { backup_id: i32, status: String },

    #[error(
        "Database backup {backup_id} is the source of restore {restore_id}, which has not \
         finished; it cannot be deleted until that restore ends"
    )]
    BackupInUse { backup_id: i32, restore_id: i32 },

    #[error(
        "Database backup {backup_id} is already being deleted (since {claimed_at}); try again \
         once that delete has finished"
    )]
    BackupBeingDeleted {
        backup_id: i32,
        claimed_at: chrono::DateTime<chrono::Utc>,
    },

    #[error("Invalid {field}: {message}")]
    Validation {
        field: &'static str,
        message: String,
    },

    #[error("Docker is not available on this server to {operation}: {reason}")]
    DockerUnavailable {
        operation: &'static str,
        reason: String,
    },

    #[error("Could not read the configuration of external service {service_id}: {reason}")]
    ServiceConfig { service_id: i32, reason: String },

    #[error(
        "Backup storage (S3 source {s3_source_id}) could not be used to {operation}: {reason}"
    )]
    Storage {
        s3_source_id: i32,
        operation: &'static str,
        reason: String,
    },

    #[error("Could not resolve which database each project reads from external services {service_ids:?}: {reason}")]
    Links {
        service_ids: Vec<i32>,
        reason: String,
    },

    #[error(transparent)]
    Dump(#[from] DatabaseDumpError),

    #[error("Temps database query for per-database backups failed: {0}")]
    Database(#[from] sea_orm::DbErr),
}

impl DatabaseBackupError {
    /// Whether the error is a unique-index violation (an active backup or
    /// restore of the same database, or a second schedule).
    pub(crate) fn is_unique_violation(error: &sea_orm::DbErr) -> bool {
        matches!(
            error.sql_err(),
            Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
        )
    }
}
