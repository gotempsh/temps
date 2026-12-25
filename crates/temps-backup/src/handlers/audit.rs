// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::Serialize;
use std::collections::HashMap;
pub use temps_core::AuditContext;
use temps_core::AuditOperation;

// Re-export AuditContext from temps_audit

// S3 Source audit structs
#[derive(Debug, Clone, Serialize)]
pub struct S3SourceCreatedAudit {
    pub context: AuditContext,
    pub source_id: i32,
    pub name: String,
    pub bucket_name: String,
    /// `scoped` or `allow_full` (ADR-102).
    pub worker_credentials: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct S3SourceUpdatedAudit {
    pub context: AuditContext,
    pub source_id: i32,
    pub name: String,
    pub bucket_name: String,
    pub updated_fields: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct S3SourceDeletedAudit {
    pub context: AuditContext,
    pub source_id: i32,
    pub name: String,
    pub bucket_name: String,
    /// Source that became the default because the deleted one was it.
    pub promoted_default_source_id: Option<i32>,
    pub promoted_default_source_name: Option<String>,
}

/// The default S3 destination changed: new backups that name no source go to
/// `source_id` from now on.
#[derive(Debug, Clone, Serialize)]
pub struct S3SourceDefaultChangedAudit {
    pub context: AuditContext,
    pub source_id: i32,
    pub name: String,
    pub bucket_name: String,
    /// The default before the change; `None` when there was none.
    pub previous_source_id: Option<i32>,
    pub previous_source_name: Option<String>,
}

// Backup audit structs
/// What a backup schedule covers, where it writes and how long it keeps it,
/// recorded when the schedule is created and when it is deleted.
#[derive(Debug, Clone, Serialize)]
pub struct BackupScheduleSummary {
    pub schedule_id: i32,
    pub schedule_name: String,
    pub s3_source_id: i32,
    pub schedule_expression: String,
    /// Days.
    pub retention_period: i32,
    pub enabled: bool,
    pub target_all_services: bool,
    pub include_control_plane: bool,
}

impl From<&temps_entities::backup_schedules::Model> for BackupScheduleSummary {
    fn from(schedule: &temps_entities::backup_schedules::Model) -> Self {
        Self {
            schedule_id: schedule.id,
            schedule_name: schedule.name.clone(),
            s3_source_id: schedule.s3_source_id,
            schedule_expression: schedule.schedule_expression.clone(),
            retention_period: schedule.retention_period,
            enabled: schedule.enabled,
            target_all_services: schedule.target_all_services,
            include_control_plane: schedule.include_control_plane,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupScheduleCreatedAudit {
    pub context: AuditContext,
    #[serde(flatten)]
    pub schedule: BackupScheduleSummary,
    /// Services named as targets; empty when the schedule covers them all.
    pub service_ids: Vec<i32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupScheduleDeletedAudit {
    pub context: AuditContext,
    #[serde(flatten)]
    pub schedule: BackupScheduleSummary,
}

/// A backup that was waiting or running was cancelled.
#[derive(Debug, Clone, Serialize)]
pub struct BackupCancelledAudit {
    pub context: AuditContext,
    pub backup_id: i32,
    /// The schedule run it belongs to, and whether this cancellation closed
    /// it: it stays open while another of its backups is live.
    pub schedule_run_id: Option<i64>,
    pub run_closed: bool,
}

/// A schedule run was cancelled with the backups it still had to finish, or
/// was left open with none live and is now closed by a cancellation.
#[derive(Debug, Clone, Serialize)]
pub struct BackupScheduleRunCancelledAudit {
    pub context: AuditContext,
    /// `None` when it could not be read; the run is known either way.
    pub schedule_id: Option<i32>,
    pub schedule_run_id: i64,
    pub cancelled_backups: u64,
    /// False when a backup could not be cancelled, or the run could not be
    /// closed: it is then still open.
    pub run_closed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupScheduleStatusChangedAudit {
    pub context: AuditContext,
    pub schedule_id: i32,
    pub name: String,
    pub new_status: String,
}

/// Audit record emitted when a backup schedule is updated via PATCH.
/// `fields_changed` lists the names of fields that were present in the request
/// (i.e., the caller intended to change them), for forensic purposes.
#[derive(Debug, Clone, Serialize)]
pub struct BackupScheduleUpdatedAudit {
    pub context: AuditContext,
    pub schedule_id: i32,
    pub schedule_name: String,
    /// Names of fields that were present in the PATCH body.
    pub fields_changed: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupRunAudit {
    pub context: AuditContext,
    pub source_id: i32,
    pub source_name: String,
    pub backup_id: String,
    pub backup_type: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupDeletedAudit {
    pub context: AuditContext,
    pub backup_id: String,
    pub s3_source_id: i32,
    pub s3_location: String,
    pub outcome: String,
    pub failure_reason: Option<String>,
    pub deleted_objects: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupRetentionCleanupAudit {
    pub context: AuditContext,
    pub requested_backup_ids: Vec<String>,
    pub requested_backup_ids_truncated: bool,
    pub expired: u64,
    pub deleted: u64,
    pub failed: u64,
    pub deleted_backup_ids: Vec<String>,
    pub deleted_backup_ids_truncated: bool,
    pub partially_deleted_backup_ids: Vec<String>,
    pub partially_deleted_backup_ids_truncated: bool,
    pub outcome: String,
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceBackupRunAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub service_name: String,
    pub service_type: String,
    pub backup_id: i32,
    pub backup_type: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreRunAudit {
    pub context: AuditContext,
    pub restore_run_id: i32,
    pub source_service_id: i32,
    pub source_service_name: String,
    pub service_type: String,
    pub source_backup_id: Option<i32>,
    pub mode: String,
    pub target_service_name: Option<String>,
    /// Services recorded as having produced the backup (empty when unknown).
    pub backup_origin_service_ids: Vec<i32>,
    /// Whether the restore targets a service other than the backup's origin.
    pub cross_service: bool,
    /// Whether the caller explicitly confirmed a cross-service restore.
    pub cross_service_confirmed: bool,
}

/// A restore run cancelled before it wrote to an existing service.
#[derive(Debug, Clone, Serialize)]
pub struct RestoreRunCancelledAudit {
    pub context: AuditContext,
    pub restore_run_id: i32,
    /// The service the restore targeted (overwritten in place, or the
    /// template for a new service).
    pub service_id: i32,
    pub service_name: String,
    pub service_type: String,
    /// Local backup row, when the backup is tracked on this server.
    pub source_backup_id: Option<i32>,
    pub mode: String,
    /// Name of the service a new-service restore would have created.
    pub target_service_name: Option<String>,
    /// Phase the run was in when the cancellation was accepted: `prepare` or
    /// `download` for an in-place restore, up to `provision`/`recover` for one
    /// creating a new service.
    pub phase: String,
}

/// Security audit record for a PostgreSQL major-upgrade mutation.
///
/// A service may be linked to more than one project, so the complete project
/// set is retained rather than selecting an arbitrary project as the owner.
#[derive(Debug, Clone, Serialize)]
pub struct PgUpgradeMutationAudit {
    pub context: AuditContext,
    pub action: PgUpgradeAuditAction,
    pub project_ids: Vec<i32>,
    pub service_id: i32,
    pub upgrade_id: i32,
    pub from_version: String,
    pub to_version: String,
    pub status: String,
    pub phase: String,
    pub attempt: i32,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PgUpgradeAuditAction {
    Started,
    Retried,
    CancellationRequested,
    RolledBack,
}

impl PgUpgradeAuditAction {
    fn operation_type(self) -> &'static str {
        match self {
            Self::Started => "POSTGRES_MAJOR_UPGRADE_STARTED",
            Self::Retried => "POSTGRES_MAJOR_UPGRADE_RETRIED",
            Self::CancellationRequested => "POSTGRES_MAJOR_UPGRADE_CANCELLATION_REQUESTED",
            Self::RolledBack => "POSTGRES_MAJOR_UPGRADE_ROLLED_BACK",
        }
    }
}

// Implement AuditOperation for S3 Source audit structs
impl AuditOperation for S3SourceCreatedAudit {
    fn operation_type(&self) -> String {
        "S3_SOURCE_CREATED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for S3SourceUpdatedAudit {
    fn operation_type(&self) -> String {
        "S3_SOURCE_UPDATED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for S3SourceDeletedAudit {
    fn operation_type(&self) -> String {
        "S3_SOURCE_DELETED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for S3SourceDefaultChangedAudit {
    fn operation_type(&self) -> String {
        "S3_SOURCE_DEFAULT_CHANGED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

// Implement AuditOperation for backup audit structs
impl AuditOperation for BackupScheduleCreatedAudit {
    fn operation_type(&self) -> String {
        "BACKUP_SCHEDULE_CREATED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for BackupScheduleDeletedAudit {
    fn operation_type(&self) -> String {
        "BACKUP_SCHEDULE_DELETED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for BackupCancelledAudit {
    fn operation_type(&self) -> String {
        "BACKUP_CANCELLED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for BackupScheduleRunCancelledAudit {
    fn operation_type(&self) -> String {
        "BACKUP_SCHEDULE_RUN_CANCELLED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for BackupScheduleUpdatedAudit {
    fn operation_type(&self) -> String {
        "BACKUP_SCHEDULE_UPDATED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for BackupScheduleStatusChangedAudit {
    fn operation_type(&self) -> String {
        "BACKUP_SCHEDULE_STATUS_CHANGED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for BackupRunAudit {
    fn operation_type(&self) -> String {
        "BACKUP_RUN".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for BackupDeletedAudit {
    fn operation_type(&self) -> String {
        "BACKUP_DELETED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for BackupRetentionCleanupAudit {
    fn operation_type(&self) -> String {
        "BACKUP_RETENTION_CLEANUP".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for ExternalServiceBackupRunAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_BACKUP_RUN".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Audit record emitted when external services are attached to a backup
/// schedule via `POST /api/backups/schedules/{id}/services`.
#[derive(Debug, Clone, Serialize)]
pub struct ScheduleServicesAttachedAudit {
    pub context: AuditContext,
    pub schedule_id: i32,
    /// IDs that the caller requested be attached (after dedup).
    pub requested_service_ids: Vec<i32>,
    /// Number of rows actually inserted (post `ON CONFLICT DO NOTHING`).
    pub inserted_count: u64,
}

impl AuditOperation for ScheduleServicesAttachedAudit {
    fn operation_type(&self) -> String {
        "BACKUP_SCHEDULE_SERVICES_ATTACHED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Audit record emitted when an external service is detached from a backup
/// schedule via `DELETE /api/backups/schedules/{id}/services/{service_id}`.
#[derive(Debug, Clone, Serialize)]
pub struct ScheduleServiceDetachedAudit {
    pub context: AuditContext,
    pub schedule_id: i32,
    pub service_id: i32,
    /// Whether a row was actually removed (false ⇒ idempotent no-op).
    pub removed: bool,
}

impl AuditOperation for ScheduleServiceDetachedAudit {
    fn operation_type(&self) -> String {
        "BACKUP_SCHEDULE_SERVICE_DETACHED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Audit record emitted when an operator triggers an immediate (manual) run of
/// a backup schedule via `POST /api/backups/schedules/{id}/run`.
#[derive(Debug, Clone, Serialize)]
pub struct ScheduleRunNowAudit {
    pub context: AuditContext,
    /// ID of the schedule that was triggered.
    pub schedule_id: i32,
    /// Human-readable name of the schedule.
    pub schedule_name: String,
    /// ID of the newly created backup row.
    pub backup_id: i32,
    /// Job ID assigned by the runner.
    pub job_id: i64,
}

impl AuditOperation for ScheduleRunNowAudit {
    fn operation_type(&self) -> String {
        "BACKUP_SCHEDULE_RUN_NOW".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for RestoreRunAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_RESTORE_RUN".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for RestoreRunCancelledAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_RESTORE_RUN_CANCELLED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl AuditOperation for PgUpgradeMutationAudit {
    fn operation_type(&self) -> String {
        self.action.operation_type().to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orphan_restore_start_and_cancellation_audit_a_null_source() -> Result<(), serde_json::Error>
    {
        let context = AuditContext {
            user_id: 1,
            ip_address: None,
            user_agent: "test".into(),
        };
        let start = RestoreRunAudit {
            context: context.clone(),
            restore_run_id: 3,
            source_service_id: 4,
            source_service_name: "service-a".into(),
            service_type: "postgres".into(),
            source_backup_id: None,
            mode: "in_place".into(),
            target_service_name: None,
            backup_origin_service_ids: vec![],
            cross_service: true,
            cross_service_confirmed: true,
        };
        let cancel = RestoreRunCancelledAudit {
            context,
            restore_run_id: 3,
            service_id: 4,
            service_name: "service-a".into(),
            service_type: "postgres".into(),
            source_backup_id: None,
            mode: "in_place".into(),
            target_service_name: None,
            phase: "prepare".into(),
        };
        for audit in [serde_json::to_value(start)?, serde_json::to_value(cancel)?] {
            assert_eq!(
                audit.get("source_backup_id"),
                Some(&serde_json::Value::Null)
            );
        }
        Ok(())
    }
}

/// Audit record of a per-database backup operation (one project's database
/// on a shared server): a backup started or deleted, a dump downloaded, a
/// restore started, a schedule created, changed or deleted.
#[derive(Debug, Clone, Serialize)]
pub struct DatabaseBackupAudit {
    pub context: AuditContext,
    /// `DATABASE_BACKUP_STARTED`, `DATABASE_BACKUP_DELETED`,
    /// `DATABASE_BACKUP_DOWNLOADED`, `DATABASE_RESTORE_STARTED`,
    /// `DATABASE_BACKUP_SCHEDULE_CREATED`, `..._UPDATED` or `..._DELETED`.
    pub operation: &'static str,
    pub project_id: i32,
    pub service_id: i32,
    pub database: String,
    pub backup_id: Option<i32>,
    pub restore_id: Option<i32>,
    pub schedule_id: Option<i32>,
    /// Restores: the database the dump was loaded into.
    pub target_database: Option<String>,
    /// Restores: an existing database was replaced.
    pub overwrite: Option<bool>,
    /// Schedule updates: the fields the request changed.
    pub fields_changed: Vec<String>,
}

impl AuditOperation for DatabaseBackupAudit {
    fn operation_type(&self) -> String {
        self.operation.to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}
