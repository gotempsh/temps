// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The `BackupError` type and its conversions from database, S3 and anyhow
//! errors.

use super::*;

#[derive(Error, Debug)]
pub enum BackupError {
    #[error("Database error: {0}")]
    Database(sea_orm::DbErr),

    #[error("S3 error: {0}")]
    S3(String),

    /// An S3 destination could not be verified: it is unreachable, or it
    /// rejected the configured credentials or bucket. Returned by creating,
    /// updating and testing a destination; nothing is saved.
    #[error(
        "Could not verify S3 bucket '{bucket}' at {endpoint}: {}. {}. Cause: {cause}",
        .kind.summary(),
        .kind.hint()
    )]
    S3Unreachable {
        endpoint: String,
        bucket: String,
        kind: crate::services::s3_probe::S3ProbeFailureKind,
        cause: String,
    },

    /// The endpoint entered for an S3 source cannot be used as entered:
    /// unsupported scheme, malformed, or a scheme that disagrees with the
    /// TLS setting next to it. Nothing is saved.
    #[error("Invalid endpoint for S3 source '{source_name}': {error}")]
    InvalidS3Endpoint {
        source_name: String,
        #[source]
        error: temps_core::s3_endpoint::S3EndpointError,
    },

    #[error("Schedule error: {0}")]
    Schedule(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{resource} not found: {detail}")]
    NotFound { resource: String, detail: String },

    #[error("Invalid configuration: {0}")]
    Configuration(String),

    #[error("External service error: {0}")]
    ExternalService(String),

    #[error("Validation error: {0}")]
    Validation(String),

    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("Internal error: {message}")]
    Internal { message: String },

    #[error("Unsupported: {0}")]
    Unsupported(String),

    #[error("Notification error: {0}")]
    NotificationError(String),

    /// The inline service backup was asked for a cluster, whose backups only
    /// the cluster engine takes. Refused before anything is recorded.
    #[error(
        "Service '{service_name}' (id {service_id}) is a cluster, which cannot be backed up as \
         part of another operation. Nothing was backed up; run a backup from the service's page \
         or on a schedule"
    )]
    ClusterBackupUnsupported {
        service_id: i32,
        service_name: String,
    },

    /// A backup job for the same engine + target is already in flight.
    ///
    /// Returned by `run_schedule_now` when the runner's concurrency guard fires.
    /// Surfaces as `409 Conflict` in handlers.
    #[error(
        "A backup is already in flight (existing job id: {existing_job_id}); \
         refuse to enqueue a duplicate"
    )]
    AlreadyInFlight { existing_job_id: i64 },

    /// A `schedule_runs` row for this schedule already has `finished_at IS NULL`
    /// (at least one child backup is still pending or running).
    ///
    /// Returned by [`BackupService::run_schedule_now`] when the fan-out detects
    /// an in-flight run. Surfaces as `409 Conflict` in handlers.
    #[error(
        "A run for this schedule is already in flight (existing run id: {existing_run_id}); \
         wait for it to finish before triggering a new run"
    )]
    ScheduleRunAlreadyInFlight { existing_run_id: i64 },

    #[error("Cannot delete backup {backup_id} while it is in state '{state}'; cancel it first and wait for it to become terminal")]
    BackupNotTerminal { backup_id: String, state: String },

    #[error("Cannot delete backup {backup_id}: it is referenced by {restore_count} restore history record(s)")]
    BackupHasRestoreHistory {
        backup_id: String,
        restore_count: u64,
    },

    #[error("Backup {backup_id} was only partially deleted: {deleted_objects} object(s) confirmed removed; {reason}")]
    PartialDeletion {
        backup_id: String,
        deleted_objects: u64,
        reason: String,
    },

    #[error("Cleanup preview is stale: {detail}. Run a new dry-run preview before deleting")]
    CleanupPreviewStale { detail: String },

    /// A schedule's targets changed between authorizing an update and
    /// applying it. Nothing was written; reload the schedule and retry.
    #[error(
        "Backup schedule {schedule_id} was not updated: its targets changed while the update was being authorized; reload the schedule and retry"
    )]
    ScheduleTargetsChanged { schedule_id: i32 },

    /// Another request changed which S3 source is the default while this one
    /// was writing it. Nothing was saved; repeating the request is safe.
    #[error(
        "S3 source '{name}' could not be saved: another request changed the default S3 source at the same time; retry the request"
    )]
    DefaultSourceConflict { name: String },

    /// The operation failed for a reason expected to clear by itself (a
    /// managed service being stopped or removed, a database connection that
    /// could not be acquired). Nothing irreversible happened; the client
    /// should repeat the request after `retry_after_secs`.
    #[error("Could not {operation}: {reason}. Retry in {retry_after_secs} seconds")]
    TemporarilyUnavailable {
        operation: String,
        reason: String,
        retry_after_secs: u64,
    },

    /// A check from a service's container was refused: the container has no
    /// cluster resolver, so it cannot resolve the overlay address its
    /// backups use for an object store on another node. `reason` names the
    /// service and the node, and says whether recreating the container fixes
    /// it. Nothing was run.
    #[error("Service {service_id} ('{service_name}') cannot reach {endpoint}: {reason}")]
    ServiceClusterDnsUnavailable {
        service_id: i32,
        service_name: String,
        endpoint: String,
        reason: String,
    },

    /// The worker the service runs on turned down a check in its container:
    /// its host policy denies it, or its agent is too old to have it. Nothing
    /// was run.
    #[error("Cannot check service {service_id} on its worker node: {source}")]
    ServiceOperationRefused {
        service_id: i32,
        /// Boxed: this enum's `Err` is returned from nearly every method.
        #[source]
        source: Box<temps_providers::ExternalServiceError>,
    },

    /// A command could not be started in a managed service's container: the
    /// container is missing, stopped or restarting, usually because the
    /// service is being stopped or deleted at the same time. `reason` is the
    /// container runtime's message; it is logged, never sent to clients.
    #[error(
        "Managed service '{service_name}' could not run the command in its container \
         (it may be restarting, stopping or being deleted): {reason}"
    )]
    ServiceContainerUnavailable {
        service_name: String,
        container: String,
        reason: String,
        /// 1 when a deletion had already removed the backup itself and only the
        /// clean-up after it could not run; 0 otherwise.
        deleted_objects: u64,
    },

    /// The repository of a WAL-G backup could not be listed, so nothing was
    /// deleted: whether the backup is still there cannot be told. `reader`
    /// says where the listing ran, `reason` is what WAL-G answered.
    #[error(
        "Backup {backup_id} was not deleted: its storage (S3 source '{s3_source}') could not be \
         read from {reader}: {reason}. The backup is kept; delete it again once the storage can \
         be reached from there"
    )]
    BackupStorageUnreadable {
        backup_id: String,
        s3_source: String,
        reader: String,
        reason: String,
    },

    /// The control plane could not run the temporary container that deletes a
    /// WAL-G backup when the database's own container is not on this host.
    /// Nothing was deleted. `problem` is for clients; `reason` is the
    /// container runtime's message, which is logged and never sent to them.
    #[error(
        "Backup {backup_id} was not deleted: {problem} ({reason}). The control plane deletes this \
         backup with a temporary container, which needs Docker there. The backup is kept"
    )]
    BackupCleanupUnavailable {
        backup_id: String,
        problem: String,
        reason: String,
    },

    /// A schedule would back up nothing: it targets neither all databases
    /// nor any selected one, and it does not include the Temps control
    /// plane. A schedule that includes only the control plane is valid.
    /// Nothing was saved.
    #[error(
        "Cannot {operation} backup schedule {schedule}: it would back up nothing, because it \
         includes no databases and does not include the Temps control plane. Turn on the \
         control plane, select at least one database, or choose all databases"
    )]
    ScheduleHasNoTargets {
        /// The schedule, as `'name'` on create and `id N` afterwards.
        schedule: String,
        /// What was attempted: `create`, `update` or `detach service N from`.
        operation: String,
    },

    #[error("Access denied to {resource}: {detail}")]
    Forbidden { resource: String, detail: String },

    #[error("Failed to verify access to {resource}: {detail}")]
    Authorization { resource: String, detail: String },
}

impl BackupError {
    /// What a client may read about this error. The container runtime's messages
    /// name containers and hosts, so they are left out here and belong in the
    /// log; every other error reads the same as its `Display`.
    pub fn client_message(&self) -> String {
        match self {
            BackupError::ServiceContainerUnavailable { service_name, .. } => format!(
                "Managed service '{service_name}' could not run the backup command in \
                 its container; it may be restarting, stopping or being deleted. \
                 Retry the request"
            ),
            BackupError::BackupCleanupUnavailable {
                backup_id, problem, ..
            } => format!(
                "Backup {backup_id} was not deleted: {problem}. The control plane \
                 deletes this backup with a temporary container, which needs Docker \
                 there. The backup is kept, and the server log has the details"
            ),
            // Named one by one, so a new error needs a decision here.
            BackupError::Database(..)
            | BackupError::S3(..)
            | BackupError::S3Unreachable { .. }
            | BackupError::InvalidS3Endpoint { .. }
            | BackupError::Schedule(..)
            | BackupError::Io(..)
            | BackupError::NotFound { .. }
            | BackupError::Configuration(..)
            | BackupError::ExternalService(..)
            | BackupError::Validation(..)
            | BackupError::Serialization(..)
            | BackupError::Internal { .. }
            | BackupError::Unsupported(..)
            | BackupError::NotificationError(..)
            | BackupError::ClusterBackupUnsupported { .. }
            | BackupError::AlreadyInFlight { .. }
            | BackupError::ScheduleRunAlreadyInFlight { .. }
            | BackupError::BackupNotTerminal { .. }
            | BackupError::BackupHasRestoreHistory { .. }
            | BackupError::PartialDeletion { .. }
            | BackupError::CleanupPreviewStale { .. }
            | BackupError::ScheduleTargetsChanged { .. }
            | BackupError::DefaultSourceConflict { .. }
            | BackupError::TemporarilyUnavailable { .. }
            | BackupError::ServiceClusterDnsUnavailable { .. }
            | BackupError::ServiceOperationRefused { .. }
            | BackupError::BackupStorageUnreadable { .. }
            | BackupError::ScheduleHasNoTargets { .. }
            | BackupError::Forbidden { .. }
            | BackupError::Authorization { .. } => self.to_string(),
        }
    }

    /// A database failure that clears without operator action: the pool
    /// could not hand out a connection, or the connection dropped. Repeating
    /// the request is the right response to it.
    pub fn is_transient_database_failure(&self) -> bool {
        matches!(
            self,
            BackupError::Database(sea_orm::DbErr::ConnectionAcquire(_) | sea_orm::DbErr::Conn(_))
        )
    }
}

impl From<aws_sdk_s3::error::SdkError<aws_sdk_s3::operation::put_object::PutObjectError>>
    for BackupError
{
    fn from(
        err: aws_sdk_s3::error::SdkError<aws_sdk_s3::operation::put_object::PutObjectError>,
    ) -> Self {
        BackupError::S3(crate::engines::v2_common::describe_sdk_error(
            "put_object",
            &err,
        ))
    }
}

impl From<aws_sdk_s3::error::SdkError<aws_sdk_s3::operation::delete_object::DeleteObjectError>>
    for BackupError
{
    fn from(
        err: aws_sdk_s3::error::SdkError<aws_sdk_s3::operation::delete_object::DeleteObjectError>,
    ) -> Self {
        BackupError::S3(crate::engines::v2_common::describe_sdk_error(
            "delete_object",
            &err,
        ))
    }
}

impl
    From<
        aws_sdk_s3::error::SdkError<
            aws_sdk_s3::operation::complete_multipart_upload::CompleteMultipartUploadError,
        >,
    > for BackupError
{
    fn from(
        err: aws_sdk_s3::error::SdkError<
            aws_sdk_s3::operation::complete_multipart_upload::CompleteMultipartUploadError,
        >,
    ) -> Self {
        BackupError::S3(crate::engines::v2_common::describe_sdk_error(
            "complete_multipart_upload",
            &err,
        ))
    }
}

// Conversion from anyhow::Error is used by service methods whose helper functions
// return anyhow::Result. This is a transitional impl; the goal is to convert all
// helper functions to return BackupError directly.
impl From<anyhow::Error> for BackupError {
    fn from(err: anyhow::Error) -> Self {
        BackupError::Internal {
            message: format!("{:#}", err),
        }
    }
}

impl From<sea_orm::DbErr> for BackupError {
    fn from(err: sea_orm::DbErr) -> Self {
        match err {
            sea_orm::DbErr::RecordNotFound(msg) => BackupError::NotFound {
                resource: "Backup resource".to_string(),
                detail: msg,
            },
            _ => BackupError::Database(err),
        }
    }
}
