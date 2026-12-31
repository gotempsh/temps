// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP API for backing up, restoring and downloading **one** project's own
//! database on a shared PostgreSQL or MariaDB server.
//!
//! Every route is under `/projects/{project_id}/databases`, and every
//! decision is made against that project: the database must be one the
//! project's link gives it, a dump must belong to the project, and the
//! caller's role in the project decides what they may do:
//!
//! | Role (team) | May |
//! |---|---|
//! | viewer | see the databases, their dumps, restores and schedules (`backups:read`) |
//! | deployer | also back up now (`database_backups:create`) |
//! | admin, owner | also schedule (`backups:create`/`write`/`delete`), restore and download (`backups:write`), delete dumps (`backups:delete`) |
//!
//! Instance administrators may do everything, on every project. A database
//! that more than one project's link resolves to needs the permission in
//! each of those projects. Whole-server backups and restores stay under
//! `/backups/external-services` and `/external-services/{id}/restore`.

#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::{get, patch, post},
    Extension, Json, Router,
};
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use temps_auth::{project_permission_guard, project_scope_guard, Permission, RequireAuth};
use temps_core::problemdetails::{self, Problem, ProblemDetails};
use temps_core::RequestMetadata;
use temps_entities::{database_backup_schedules, database_backups, database_restores};
use tracing::error;
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::handlers::audit::{AuditContext, DatabaseBackupAudit};
use crate::handlers::authz::require_permission_on_projects;
use crate::services::database_backup::{
    DatabaseBackupError, DatabaseBackupService, DatabaseEngine, NewSchedule, Page, ProjectDatabase,
    ScheduleChanges, StorageStatus, TRIGGER_MANUAL,
};

/// State of the per-database backup routes.
#[derive(Clone)]
pub struct DatabaseBackupAppState {
    pub service: Arc<DatabaseBackupService>,
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    /// Team/project access policy; `None` in plain OSS.
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

// ── DTOs ──────────────────────────────────────────────────────────────────

/// One database the project reads from a server it is linked to.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ProjectDatabaseResponse {
    pub service_id: i32,
    pub service_name: String,
    /// `postgres` or `mariadb`.
    pub service_type: String,
    pub engine: DatabaseEngine,
    /// The database's name on the server.
    pub database: String,
    /// Set when the link gives each environment its own database.
    pub environment_id: Option<i32>,
    pub environment_name: Option<String>,
    /// Other projects whose link gives them this same database. Backing it
    /// up, restoring over it or scheduling it needs the permission in each.
    pub shared_with_project_ids: Vec<i32>,
    /// Whether this database can be backed up on its own here.
    pub supported: bool,
    /// Why not, when `supported` is false.
    pub unsupported_reason: Option<String>,
}

impl From<ProjectDatabase> for ProjectDatabaseResponse {
    fn from(database: ProjectDatabase) -> Self {
        Self {
            service_id: database.service_id,
            service_name: database.service_name,
            service_type: database.service_type,
            engine: database.engine,
            database: database.database,
            environment_id: database.environment_id,
            environment_name: database.environment_name,
            shared_with_project_ids: database.shared_with_project_ids,
            supported: database.unsupported_reason.is_none(),
            unsupported_reason: database.unsupported_reason,
        }
    }
}

/// Whether this Temps can keep backups. Needs no administrator to read.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BackupStorageStatus {
    pub configured: bool,
    /// What is missing, when not configured.
    pub reason: Option<String>,
    /// Where an administrator configures it, when not configured.
    pub setup_path: Option<String>,
}

impl From<StorageStatus> for BackupStorageStatus {
    fn from(status: StorageStatus) -> Self {
        Self {
            configured: status.configured,
            reason: status.reason,
            setup_path: status.setup_path,
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ProjectDatabasesResponse {
    pub databases: Vec<ProjectDatabaseResponse>,
    pub storage: BackupStorageStatus,
}

/// One dump of one database.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DatabaseBackupResponse {
    pub id: i32,
    pub project_id: i32,
    pub service_id: i32,
    pub database: String,
    /// `postgres` or `mariadb`.
    pub engine: String,
    /// `pg_custom` (`pg_dump -Fc`, restore with `pg_restore`) or `sql_gzip`
    /// (gzipped SQL).
    pub format: String,
    /// `pending`, `running`, `completed`, `failed`, or `deleting` while its
    /// stored dump is being deleted. A `deleting` dump is never restored or
    /// downloaded. A delete that did not finish (interrupted, or storage did
    /// not answer) is retried by retention, or by deleting the dump again,
    /// once an hour has passed since it started; until then deleting it
    /// again returns 409. It stays `deleting` while its storage cannot be
    /// reached.
    pub status: String,
    /// `manual` or `scheduled`.
    pub trigger: String,
    pub schedule_id: Option<i32>,
    pub size_bytes: Option<i64>,
    pub error_message: Option<String>,
    /// When the schedule's retention deletes it; `None` for a manual backup,
    /// kept until deleted.
    pub expires_at: Option<DateTime<Utc>>,
    pub created_by: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl From<database_backups::Model> for DatabaseBackupResponse {
    fn from(backup: database_backups::Model) -> Self {
        Self {
            id: backup.id,
            project_id: backup.project_id,
            service_id: backup.service_id,
            database: backup.database_name,
            engine: backup.engine,
            format: backup.format,
            status: backup.status,
            trigger: backup.trigger,
            schedule_id: backup.schedule_id,
            size_bytes: backup.size_bytes,
            error_message: backup.error_message,
            expires_at: backup.expires_at,
            created_by: backup.created_by,
            created_at: backup.created_at,
            started_at: backup.started_at,
            finished_at: backup.finished_at,
        }
    }
}

/// One dump loaded into a database on the same server.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DatabaseRestoreResponse {
    pub id: i32,
    pub project_id: i32,
    pub service_id: i32,
    /// `None` once the dump was deleted.
    pub backup_id: Option<i32>,
    pub source_database: String,
    pub target_database: String,
    /// An existing database was replaced.
    pub overwrite: bool,
    /// `pending`, `running`, `completed` or `failed`.
    pub status: String,
    pub error_message: Option<String>,
    pub created_by: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl From<database_restores::Model> for DatabaseRestoreResponse {
    fn from(restore: database_restores::Model) -> Self {
        Self {
            id: restore.id,
            project_id: restore.project_id,
            service_id: restore.service_id,
            backup_id: restore.backup_id,
            source_database: restore.source_database,
            target_database: restore.target_database,
            overwrite: restore.overwrite,
            status: restore.status,
            error_message: restore.error_message,
            created_by: restore.created_by,
            created_at: restore.created_at,
            started_at: restore.started_at,
            finished_at: restore.finished_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DatabaseBackupScheduleResponse {
    pub id: i32,
    pub project_id: i32,
    pub service_id: i32,
    pub database: String,
    /// Six fields, seconds first, in UTC (`0 0 3 * * *`: daily at 03:00).
    pub cron_expression: String,
    pub retention_days: i32,
    pub enabled: bool,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub created_by: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<database_backup_schedules::Model> for DatabaseBackupScheduleResponse {
    fn from(schedule: database_backup_schedules::Model) -> Self {
        Self {
            id: schedule.id,
            project_id: schedule.project_id,
            service_id: schedule.service_id,
            database: schedule.database_name,
            cron_expression: schedule.cron_expression,
            retention_days: schedule.retention_days,
            enabled: schedule.enabled,
            next_run_at: schedule.next_run_at,
            last_run_at: schedule.last_run_at,
            created_by: schedule.created_by,
            created_at: schedule.created_at,
            updated_at: schedule.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DatabaseBackupListResponse {
    pub backups: Vec<DatabaseBackupResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DatabaseRestoreListResponse {
    pub restores: Vec<DatabaseRestoreResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DatabaseBackupScheduleListResponse {
    pub schedules: Vec<DatabaseBackupScheduleResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

/// Which database to back up now.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CreateDatabaseBackupRequest {
    pub service_id: i32,
    /// The database's name, as `GET /projects/{project_id}/databases` lists it.
    pub database: String,
}

/// Where to restore a dump. By default into a new database named
/// `<database>_restored_<YYYYMMDDHHMMSS>`; an existing database is never
/// replaced unless `overwrite` is true.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct RestoreDatabaseBackupRequest {
    /// The database to restore into, on the server the dump came from.
    #[serde(default)]
    pub target_database: Option<String>,
    /// Replace `target_database` if it exists. Allowed only for one of this
    /// project's own databases that no other project shares; its current
    /// data is lost.
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CreateDatabaseBackupScheduleRequest {
    pub service_id: i32,
    pub database: String,
    /// Six fields, seconds first, in UTC, at most hourly (`0 0 3 * * *`).
    pub cron_expression: String,
    /// Days each scheduled dump is kept, 1 to 3650.
    pub retention_days: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct UpdateDatabaseBackupScheduleRequest {
    pub cron_expression: Option<String>,
    pub retention_days: Option<i32>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DatabaseBackupListQuery {
    /// Only this server's dumps.
    pub service_id: Option<i32>,
    /// Only this database's dumps.
    pub database: Option<String>,
    /// Page, from 1.
    pub page: Option<u64>,
    /// Rows per page, 1 to 100 (default 20).
    pub page_size: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PageQuery {
    /// Page, from 1.
    pub page: Option<u64>,
    /// Rows per page, 1 to 100 (default 20).
    pub page_size: Option<u64>,
}

/// `(page, page_size)` clamped: page from 1, size 1 to 100, default 20.
pub(crate) fn normalize_pagination(page: Option<u64>, page_size: Option<u64>) -> (u64, u64) {
    (
        temps_core::pagination::clamp_page(page),
        page_size.unwrap_or(20).clamp(1, 100),
    )
}

// ── Errors ────────────────────────────────────────────────────────────────

impl From<DatabaseBackupError> for Problem {
    fn from(error: DatabaseBackupError) -> Self {
        let (status, title) = match &error {
            DatabaseBackupError::DatabaseNotLinked { .. } => {
                (StatusCode::NOT_FOUND, "Database Not Found")
            }
            DatabaseBackupError::ServiceNotFound { .. } => {
                (StatusCode::NOT_FOUND, "External Service Not Found")
            }
            DatabaseBackupError::BackupNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Database Backup Not Found")
            }
            DatabaseBackupError::RestoreNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Database Restore Not Found")
            }
            DatabaseBackupError::ScheduleNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Database Backup Schedule Not Found")
            }
            DatabaseBackupError::Unsupported { .. } => (
                StatusCode::CONFLICT,
                "Database Cannot Be Backed Up On Its Own",
            ),
            DatabaseBackupError::StorageNotConfigured => {
                (StatusCode::CONFLICT, "Backup Storage Not Configured")
            }
            DatabaseBackupError::BackupAlreadyActive { .. } => {
                (StatusCode::CONFLICT, "Backup Already Running")
            }
            DatabaseBackupError::RestoreAlreadyActive { .. } => {
                (StatusCode::CONFLICT, "Restore Already Running")
            }
            DatabaseBackupError::ServiceBeingRestored { .. } => {
                (StatusCode::CONFLICT, "Service Being Restored")
            }
            DatabaseBackupError::ScheduleExists { .. } => {
                (StatusCode::CONFLICT, "Schedule Already Exists")
            }
            DatabaseBackupError::TargetExists { .. } => {
                (StatusCode::CONFLICT, "Target Database Exists")
            }
            DatabaseBackupError::OverwriteNotOwned { .. } => {
                (StatusCode::FORBIDDEN, "Database May Not Be Overwritten")
            }
            DatabaseBackupError::BackupNotCompleted { .. } => {
                (StatusCode::CONFLICT, "Backup Not Completed")
            }
            DatabaseBackupError::BackupActive { .. } => {
                (StatusCode::CONFLICT, "Backup Still Running")
            }
            DatabaseBackupError::BackupInUse { .. } => {
                (StatusCode::CONFLICT, "Backup Being Restored")
            }
            DatabaseBackupError::BackupBeingDeleted { .. } => {
                (StatusCode::CONFLICT, "Backup Being Deleted")
            }
            DatabaseBackupError::Validation { .. } => (StatusCode::BAD_REQUEST, "Invalid Request"),
            DatabaseBackupError::DockerUnavailable { .. } => {
                (StatusCode::SERVICE_UNAVAILABLE, "Docker Unavailable")
            }
            DatabaseBackupError::ServiceConfig { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "External Service Configuration Unreadable",
            ),
            DatabaseBackupError::Storage { .. } => {
                (StatusCode::BAD_GATEWAY, "Backup Storage Unavailable")
            }
            DatabaseBackupError::Links { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Database Links Unreadable",
            ),
            DatabaseBackupError::Dump(_) => {
                (StatusCode::BAD_GATEWAY, "Database Server Command Failed")
            }
            DatabaseBackupError::Database(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Database Error")
            }
        };
        problemdetails::new(status)
            .with_title(title)
            .with_detail(error.to_string())
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────

fn audit_context(auth: &temps_auth::AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

async fn record_audit(state: &DatabaseBackupAppState, audit: DatabaseBackupAudit) {
    if let Err(failure) = state.audit_service.create_audit_log(&audit).await {
        error!(
            operation = audit.operation,
            project_id = audit.project_id,
            error = %failure,
            "failed to write the audit log of a per-database backup operation"
        );
    }
}

fn audit(
    context: AuditContext,
    operation: &'static str,
    project_id: i32,
    service_id: i32,
    database: &str,
) -> DatabaseBackupAudit {
    DatabaseBackupAudit {
        context,
        operation,
        project_id,
        service_id,
        database: database.to_string(),
        backup_id: None,
        restore_id: None,
        schedule_id: None,
        target_database: None,
        overwrite: None,
        fields_changed: Vec::new(),
    }
}

/// The caller holds `permission` in every other project that shares the
/// target database.
async fn require_on_sharing_projects(
    state: &DatabaseBackupAppState,
    auth: &temps_auth::AuthContext,
    target: &ProjectDatabase,
    permission: Permission,
    operation: &str,
) -> Result<(), Problem> {
    require_permission_on_projects(
        state.project_access_checker.as_deref(),
        auth,
        &target.shared_with_project_ids,
        permission,
        &format!(
            "database '{}' on service {}",
            target.database, target.service_id
        ),
        operation,
    )
    .await
}

/// The caller holds `backups:write` in every other project whose link now
/// resolves to the database `backup` was taken from: its contents are theirs
/// too.
async fn require_on_backup_sharers(
    state: &DatabaseBackupAppState,
    auth: &temps_auth::AuthContext,
    backup: &database_backups::Model,
    operation: &str,
) -> Result<(), Problem> {
    let sharing = state.service.projects_sharing_backup(backup).await?;
    require_permission_on_projects(
        state.project_access_checker.as_deref(),
        auth,
        &sharing,
        Permission::BackupsWrite,
        &format!(
            "dump {} of database '{}' on service {}",
            backup.id, backup.database_name, backup.service_id
        ),
        operation,
    )
    .await
}

fn backup_list(page: Page<database_backups::Model>) -> DatabaseBackupListResponse {
    DatabaseBackupListResponse {
        backups: page.items.into_iter().map(Into::into).collect(),
        total: page.total,
        page: page.page,
        page_size: page.page_size,
    }
}

// ── Handlers ──────────────────────────────────────────────────────────────

/// The PostgreSQL and MariaDB databases this project's links give it, and
/// whether this Temps can keep backups at all.
#[utoipa::path(
    tag = "Database Backups",
    get,
    path = "/projects/{project_id}/databases",
    params(("project_id" = i32, Path, description = "Project ID")),
    responses(
        (status = 200, description = "The project's databases", body = ProjectDatabasesResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_project_databases(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path(project_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, BackupsRead, project_id, &state.project_access_checker);
    let databases = state.service.project_databases(project_id).await?;
    let storage = state.service.storage_status().await?;
    Ok(Json(ProjectDatabasesResponse {
        databases: databases.into_iter().map(Into::into).collect(),
        storage: storage.into(),
    }))
}

/// This project's database dumps, newest first.
#[utoipa::path(
    tag = "Database Backups",
    get,
    path = "/projects/{project_id}/databases/backups",
    params(("project_id" = i32, Path, description = "Project ID"), DatabaseBackupListQuery),
    responses(
        (status = 200, description = "A page of dumps", body = DatabaseBackupListResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_database_backups(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<DatabaseBackupListQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, BackupsRead, project_id, &state.project_access_checker);
    let (page, page_size) = normalize_pagination(query.page, query.page_size);
    let backups = state
        .service
        .list_backups(
            project_id,
            query.service_id,
            query.database.as_deref(),
            page,
            page_size,
        )
        .await?;
    Ok(Json(backup_list(backups)))
}

/// Back up one of this project's databases now. Returns at once; poll
/// `GET /projects/{project_id}/databases/backups/{backup_id}`.
#[utoipa::path(
    tag = "Database Backups",
    post,
    path = "/projects/{project_id}/databases/backups",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = CreateDatabaseBackupRequest,
    responses(
        (status = 202, description = "Backup started", body = DatabaseBackupResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "The project has no such database", body = ProblemDetails),
        (status = 409, description = "A backup of it is already running, no backup storage is configured, or it cannot be backed up on its own here", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_database_backup(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateDatabaseBackupRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        DatabaseBackupsCreate,
        project_id,
        &state.project_access_checker
    );
    let target = state
        .service
        .resolve_target(project_id, request.service_id, &request.database)
        .await?;
    require_on_sharing_projects(
        &state,
        &auth,
        &target,
        Permission::DatabaseBackupsCreate,
        "back up",
    )
    .await?;
    let backup = state
        .service
        .start_backup(&target, TRIGGER_MANUAL, None, Some(auth.user_id()))
        .await?;
    let mut event = audit(
        audit_context(&auth, &metadata),
        "DATABASE_BACKUP_STARTED",
        project_id,
        backup.service_id,
        &backup.database_name,
    );
    event.backup_id = Some(backup.id);
    record_audit(&state, event).await;
    Ok((
        StatusCode::ACCEPTED,
        Json(DatabaseBackupResponse::from(backup)),
    ))
}

/// One of this project's dumps.
#[utoipa::path(
    tag = "Database Backups",
    get,
    path = "/projects/{project_id}/databases/backups/{backup_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("backup_id" = i32, Path, description = "Database backup ID")
    ),
    responses(
        (status = 200, description = "The dump", body = DatabaseBackupResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "No such dump in this project", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_database_backup(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path((project_id, backup_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, BackupsRead, project_id, &state.project_access_checker);
    let backup = state.service.get_backup(project_id, backup_id).await?;
    Ok(Json(DatabaseBackupResponse::from(backup)))
}

/// Delete a finished dump and its object in the backup storage.
#[utoipa::path(
    tag = "Database Backups",
    delete,
    path = "/projects/{project_id}/databases/backups/{backup_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("backup_id" = i32, Path, description = "Database backup ID")
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "No such dump in this project", body = ProblemDetails),
        (status = 409, description = "The dump is still running, is being restored, or is already being deleted", body = ProblemDetails),
        (status = 502, description = "The backup storage refused the delete", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_database_backup(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path((project_id, backup_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        BackupsDelete,
        project_id,
        &state.project_access_checker
    );
    let backup = state.service.delete_backup(project_id, backup_id).await?;
    let mut event = audit(
        audit_context(&auth, &metadata),
        "DATABASE_BACKUP_DELETED",
        project_id,
        backup.service_id,
        &backup.database_name,
    );
    event.backup_id = Some(backup.id);
    record_audit(&state, event).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Download a completed dump: `pg_dump -Fc` output (`.dump`, restore with
/// `pg_restore`) for PostgreSQL, gzipped SQL (`.sql.gz`) for MariaDB.
#[utoipa::path(
    tag = "Database Backups",
    get,
    path = "/projects/{project_id}/databases/backups/{backup_id}/download",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("backup_id" = i32, Path, description = "Database backup ID")
    ),
    responses(
        (status = 200, description = "The dump, as an attachment", content_type = "application/octet-stream"),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "No such dump in this project", body = ProblemDetails),
        (status = 409, description = "The dump has not completed", body = ProblemDetails),
        (status = 502, description = "The backup storage could not be read", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn download_database_backup(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path((project_id, backup_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        BackupsWrite,
        project_id,
        &state.project_access_checker
    );
    let backup = state.service.get_backup(project_id, backup_id).await?;
    require_on_backup_sharers(&state, &auth, &backup, "download").await?;
    let download = state.service.open_download(project_id, backup_id).await?;

    let mut event = audit(
        audit_context(&auth, &metadata),
        "DATABASE_BACKUP_DOWNLOADED",
        project_id,
        backup.service_id,
        &backup.database_name,
    );
    event.backup_id = Some(backup.id);
    record_audit(&state, event).await;

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(download.content_type),
    );
    // The name is a checked database name and a timestamp: always a valid
    // header value; fall back to a fixed name rather than fail the download.
    let disposition =
        HeaderValue::from_str(&format!("attachment; filename=\"{}\"", download.file_name))
            .unwrap_or_else(|_| {
                HeaderValue::from_static("attachment; filename=\"database-backup\"")
            });
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Some(length) = download.content_length.filter(|length| *length >= 0) {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    let stream = futures::stream::try_unfold(download.body, |mut body| async move {
        match body.try_next().await {
            Ok(Some(bytes)) => Ok(Some((bytes, body))),
            Ok(None) => Ok(None),
            Err(error) => Err(std::io::Error::other(error)),
        }
    })
    .map_err(|error: std::io::Error| error);
    Ok((headers, Body::from_stream(stream)))
}

/// Restore a dump into a database on the server it came from: a new
/// database by default, never replacing one unless `overwrite` is true.
/// Returns at once; poll `GET /projects/{project_id}/databases/restores/{restore_id}`.
/// To make the app read the restored database, point the project's link at
/// it (`PUT /external-services/{id}/projects/{project_id}/database`).
#[utoipa::path(
    tag = "Database Backups",
    post,
    path = "/projects/{project_id}/databases/backups/{backup_id}/restore",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("backup_id" = i32, Path, description = "Database backup ID")
    ),
    request_body = RestoreDatabaseBackupRequest,
    responses(
        (status = 202, description = "Restore started", body = DatabaseRestoreResponse),
        (status = 400, description = "Invalid target database name", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions, or the target is not this project's own unshared database", body = ProblemDetails),
        (status = 404, description = "No such dump in this project", body = ProblemDetails),
        (status = 409, description = "The target exists and overwrite is false, a restore into it is running, or the dump has not completed", body = ProblemDetails),
        (status = 502, description = "The database server or backup storage failed", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn restore_database_backup(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path((project_id, backup_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<RestoreDatabaseBackupRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        BackupsWrite,
        project_id,
        &state.project_access_checker
    );
    if request.overwrite {
        project_permission_guard!(
            auth,
            ExternalServicesWrite,
            project_id,
            &state.project_access_checker
        );
    }
    let backup = state.service.get_backup(project_id, backup_id).await?;
    require_on_backup_sharers(&state, &auth, &backup, "restore").await?;
    let restore = state
        .service
        .start_restore(
            project_id,
            backup_id,
            request.target_database,
            request.overwrite,
            Some(auth.user_id()),
        )
        .await?;
    let mut event = audit(
        audit_context(&auth, &metadata),
        "DATABASE_RESTORE_STARTED",
        project_id,
        restore.service_id,
        &restore.source_database,
    );
    event.backup_id = Some(backup_id);
    event.restore_id = Some(restore.id);
    event.target_database = Some(restore.target_database.clone());
    event.overwrite = Some(restore.overwrite);
    record_audit(&state, event).await;
    Ok((
        StatusCode::ACCEPTED,
        Json(DatabaseRestoreResponse::from(restore)),
    ))
}

/// This project's database restores, newest first.
#[utoipa::path(
    tag = "Database Backups",
    get,
    path = "/projects/{project_id}/databases/restores",
    params(("project_id" = i32, Path, description = "Project ID"), PageQuery),
    responses(
        (status = 200, description = "A page of restores", body = DatabaseRestoreListResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_database_restores(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<PageQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, BackupsRead, project_id, &state.project_access_checker);
    let (page, page_size) = normalize_pagination(query.page, query.page_size);
    let restores = state
        .service
        .list_restores(project_id, page, page_size)
        .await?;
    Ok(Json(DatabaseRestoreListResponse {
        restores: restores.items.into_iter().map(Into::into).collect(),
        total: restores.total,
        page: restores.page,
        page_size: restores.page_size,
    }))
}

/// One of this project's database restores.
#[utoipa::path(
    tag = "Database Backups",
    get,
    path = "/projects/{project_id}/databases/restores/{restore_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("restore_id" = i32, Path, description = "Database restore ID")
    ),
    responses(
        (status = 200, description = "The restore", body = DatabaseRestoreResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "No such restore in this project", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_database_restore(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path((project_id, restore_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, BackupsRead, project_id, &state.project_access_checker);
    let restore = state.service.get_restore(project_id, restore_id).await?;
    Ok(Json(DatabaseRestoreResponse::from(restore)))
}

/// The schedules that back up this project's databases.
#[utoipa::path(
    tag = "Database Backups",
    get,
    path = "/projects/{project_id}/databases/backup-schedules",
    params(("project_id" = i32, Path, description = "Project ID"), PageQuery),
    responses(
        (status = 200, description = "A page of schedules", body = DatabaseBackupScheduleListResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_database_backup_schedules(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<PageQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(auth, BackupsRead, project_id, &state.project_access_checker);
    let (page, page_size) = normalize_pagination(query.page, query.page_size);
    let schedules = state
        .service
        .list_schedules(project_id, page, page_size)
        .await?;
    Ok(Json(DatabaseBackupScheduleListResponse {
        schedules: schedules.items.into_iter().map(Into::into).collect(),
        total: schedules.total,
        page: schedules.page,
        page_size: schedules.page_size,
    }))
}

/// Back up one of this project's databases on a schedule, keeping each dump
/// `retention_days`.
#[utoipa::path(
    tag = "Database Backups",
    post,
    path = "/projects/{project_id}/databases/backup-schedules",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = CreateDatabaseBackupScheduleRequest,
    responses(
        (status = 201, description = "Schedule created", body = DatabaseBackupScheduleResponse),
        (status = 400, description = "Invalid cron expression or retention", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "The project has no such database", body = ProblemDetails),
        (status = 409, description = "A schedule already covers it, no backup storage is configured, or it cannot be backed up on its own here", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_database_backup_schedule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateDatabaseBackupScheduleRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        BackupsCreate,
        project_id,
        &state.project_access_checker
    );
    let target = state
        .service
        .resolve_target(project_id, request.service_id, &request.database)
        .await?;
    require_on_sharing_projects(
        &state,
        &auth,
        &target,
        Permission::BackupsCreate,
        "schedule backups of",
    )
    .await?;
    let schedule = state
        .service
        .create_schedule(
            &target,
            &NewSchedule {
                service_id: request.service_id,
                database: request.database,
                cron_expression: request.cron_expression,
                retention_days: request.retention_days,
                enabled: request.enabled,
            },
            Some(auth.user_id()),
        )
        .await?;
    let mut event = audit(
        audit_context(&auth, &metadata),
        "DATABASE_BACKUP_SCHEDULE_CREATED",
        project_id,
        schedule.service_id,
        &schedule.database_name,
    );
    event.schedule_id = Some(schedule.id);
    record_audit(&state, event).await;
    Ok((
        StatusCode::CREATED,
        Json(DatabaseBackupScheduleResponse::from(schedule)),
    ))
}

/// Change how often a database is backed up, how long dumps are kept, or
/// pause the schedule.
#[utoipa::path(
    tag = "Database Backups",
    patch,
    path = "/projects/{project_id}/databases/backup-schedules/{schedule_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("schedule_id" = i32, Path, description = "Database backup schedule ID")
    ),
    request_body = UpdateDatabaseBackupScheduleRequest,
    responses(
        (status = 200, description = "Schedule updated", body = DatabaseBackupScheduleResponse),
        (status = 400, description = "Invalid cron expression or retention", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "No such schedule in this project", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_database_backup_schedule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path((project_id, schedule_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateDatabaseBackupScheduleRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        BackupsWrite,
        project_id,
        &state.project_access_checker
    );
    // The scheduler dumps a shared database for every project the schedule
    // was authorized for at creation, so changing or re-enabling it needs
    // what creating it needed in each of them.
    let current = state.service.get_schedule(project_id, schedule_id).await?;
    require_permission_on_projects(
        state.project_access_checker.as_deref(),
        &auth,
        &current.authorized_project_ids,
        Permission::BackupsCreate,
        &format!(
            "database '{}' on service {} (schedule {})",
            current.database_name, current.service_id, current.id
        ),
        "change the schedule of",
    )
    .await?;
    let mut fields_changed = Vec::new();
    if request.cron_expression.is_some() {
        fields_changed.push("cron_expression".to_string());
    }
    if request.retention_days.is_some() {
        fields_changed.push("retention_days".to_string());
    }
    if request.enabled.is_some() {
        fields_changed.push("enabled".to_string());
    }
    let schedule = state
        .service
        .update_schedule(
            project_id,
            schedule_id,
            ScheduleChanges {
                cron_expression: request.cron_expression,
                retention_days: request.retention_days,
                enabled: request.enabled,
            },
        )
        .await?;
    let mut event = audit(
        audit_context(&auth, &metadata),
        "DATABASE_BACKUP_SCHEDULE_UPDATED",
        project_id,
        schedule.service_id,
        &schedule.database_name,
    );
    event.schedule_id = Some(schedule.id);
    event.fields_changed = fields_changed;
    record_audit(&state, event).await;
    Ok(Json(DatabaseBackupScheduleResponse::from(schedule)))
}

/// Stop backing up a database on a schedule. Its dumps are kept until each
/// one's retention passes. Managing a schedule is one permission
/// (`backups:write`, a project admin), whether it is changed or removed.
#[utoipa::path(
    tag = "Database Backups",
    delete,
    path = "/projects/{project_id}/databases/backup-schedules/{schedule_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("schedule_id" = i32, Path, description = "Database backup schedule ID")
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "No such schedule in this project", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_database_backup_schedule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DatabaseBackupAppState>>,
    Path((project_id, schedule_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        BackupsWrite,
        project_id,
        &state.project_access_checker
    );
    let schedule = state
        .service
        .delete_schedule(project_id, schedule_id)
        .await?;
    let mut event = audit(
        audit_context(&auth, &metadata),
        "DATABASE_BACKUP_SCHEDULE_DELETED",
        project_id,
        schedule.service_id,
        &schedule.database_name,
    );
    event.schedule_id = Some(schedule.id);
    record_audit(&state, event).await;
    Ok(StatusCode::NO_CONTENT)
}

pub fn configure_routes() -> Router<Arc<DatabaseBackupAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/databases",
            get(list_project_databases),
        )
        .route(
            "/projects/{project_id}/databases/backups",
            get(list_database_backups).post(create_database_backup),
        )
        .route(
            "/projects/{project_id}/databases/backups/{backup_id}",
            get(get_database_backup).delete(delete_database_backup),
        )
        .route(
            "/projects/{project_id}/databases/backups/{backup_id}/download",
            get(download_database_backup),
        )
        .route(
            "/projects/{project_id}/databases/backups/{backup_id}/restore",
            post(restore_database_backup),
        )
        .route(
            "/projects/{project_id}/databases/restores",
            get(list_database_restores),
        )
        .route(
            "/projects/{project_id}/databases/restores/{restore_id}",
            get(get_database_restore),
        )
        .route(
            "/projects/{project_id}/databases/backup-schedules",
            get(list_database_backup_schedules).post(create_database_backup_schedule),
        )
        .route(
            "/projects/{project_id}/databases/backup-schedules/{schedule_id}",
            patch(update_database_backup_schedule).delete(delete_database_backup_schedule),
        )
}

#[derive(OpenApi)]
#[openapi(
    paths(
        list_project_databases,
        list_database_backups,
        create_database_backup,
        get_database_backup,
        delete_database_backup,
        download_database_backup,
        restore_database_backup,
        list_database_restores,
        get_database_restore,
        list_database_backup_schedules,
        create_database_backup_schedule,
        update_database_backup_schedule,
        delete_database_backup_schedule,
    ),
    components(schemas(
        DatabaseEngine,
        ProjectDatabaseResponse,
        BackupStorageStatus,
        ProjectDatabasesResponse,
        DatabaseBackupResponse,
        DatabaseRestoreResponse,
        DatabaseBackupScheduleResponse,
        DatabaseBackupListResponse,
        DatabaseRestoreListResponse,
        DatabaseBackupScheduleListResponse,
        CreateDatabaseBackupRequest,
        RestoreDatabaseBackupRequest,
        CreateDatabaseBackupScheduleRequest,
        UpdateDatabaseBackupScheduleRequest,
    )),
    tags((name = "Database Backups", description = "Back up, restore and download one project's own database on a shared server"))
)]
pub struct DatabaseBackupApiDoc;
