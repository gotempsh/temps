// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

mod alerts;
mod backup;
mod backup_alarms;
mod capability;
pub mod database_backup;
mod notifier;
mod restore;
mod restore_cancel;
mod restore_login_rules;
mod restore_reconcile;
// `pub(crate)` so the upload path in `engines::v2_common::apply_object_tags`
// can reuse `is_unsupported_error` to decide whether a tagging failure is
// "this provider doesn't support tags" (warn + continue) vs a real error.
pub(crate) mod s3_lifecycle;
pub(crate) mod s3_probe;
pub use alerts::{sweep_backup_alerts, SweepStats, OVERDUE_GRACE};
pub use backup::{
    BackupAccessScope, BackupAlertEntry, BackupCancellation, BackupCollectionAccessScope,
    BackupError, BackupScheduleAccessScope, BackupService, BackupTriggerParams,
    BackupWithAccessScope, ChildBackupEntry, DefaultS3SourceChange, EnqueuedJob,
    InternalArchiveReconcile, PromotedDefaultSource, RecoverySetPublication,
    RetentionCleanupFailure, RetentionCleanupReport, S3SourceDeletion, ScheduleRunEntry,
    ScheduleRunJobEntry, ScheduleRunListResponse, ScheduleRunOutcome, ScheduleRunResponse,
    ScheduleRunSummary, ScheduleRunSummaryList, ServiceBackupEntry, ServiceProjectScope,
    TriggerSource, NO_ARCHIVE_DESTINATION_COMMAND, SCHEDULE_BACKUP_TYPE,
};
pub use backup_alarms::{close_recovered_backup_alarms, BackupAlarmError};
pub use capability::{BackupCapabilityError, ExternalServiceBackupCapability};
pub use database_backup::{
    DatabaseBackupError, DatabaseBackupService, DatabaseEngine, ProjectDatabase, StorageStatus,
};
pub use notifier::BackupNotificationAdapter;
pub use restore::{
    BackupProducerServices, BackupSelector, ManagerWorkerRestoreResume, PlanSourceBackup,
    PlanTarget, RestoreError, RestoreOriginBinding, RestorePlan, RestoreRequestMode,
    RestoreRunSourceBackup, RestoreRunView, RestoreService, RestoreServiceIdentity,
};
pub use restore::{
    MissingLinkedDatabase, RestoredDatabase, RestoredDatabaseKind, RestoredDatabaseUse,
    RestoredDatabasesReport, RestoredDatabasesResponse, RestoredRole,
};
pub use restore_cancel::{cancellable_phases, run_is_destructive, RestoreCancellations};
pub use restore_login_rules::{
    rebuild_login_rules, LoginRulesReport, RestoredDatabaseServer, WaitingLoginRules,
};
pub use restore_reconcile::{
    active_restore_run_ids, reconcile_interrupted_restores, FenceTarget, ManagerRestoreFence,
    RestoreHelperFence, RestoreReconcileReport, WorkerRestoreResume, INTERRUPTED_STATUS,
};
pub use s3_lifecycle::{ReconcileOutcome, S3LifecycleService};
pub use s3_probe::S3ProbeFailureKind;
