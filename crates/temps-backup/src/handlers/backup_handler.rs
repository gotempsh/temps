// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::engines::dispatch::{rejected_check, ResolveEngineError};
use crate::handlers::audit::{
    AuditContext, BackupCancelledAudit, BackupDeletedAudit, BackupRetentionCleanupAudit,
    BackupRunAudit, BackupScheduleCreatedAudit, BackupScheduleDeletedAudit,
    BackupScheduleRunCancelledAudit, BackupScheduleStatusChangedAudit, BackupScheduleSummary,
    BackupScheduleUpdatedAudit, ExternalServiceBackupRunAudit, S3SourceCreatedAudit,
    S3SourceDefaultChangedAudit, S3SourceDeletedAudit, S3SourceUpdatedAudit, ScheduleRunNowAudit,
    ScheduleServiceDetachedAudit, ScheduleServicesAttachedAudit,
};
use crate::handlers::authz::{
    accessible_service_ids, filter_accessible_schedules, require_admin_for_instance_wide_schedule,
    require_backup_access, require_backup_collection_access,
    require_backup_collection_scope_access, require_global_backup_admin,
    require_instance_wide_schedule_admin, require_schedule_access, require_schedule_attach_access,
    require_schedule_target_changes, require_service_access, require_whole_services_access,
    schedule_authority,
};
use crate::handlers::types::BackupAppState;
use crate::services::BackupTriggerParams;
use crate::services::{
    BackupAccessScope, BackupCancellation, BackupCapabilityError, BackupError, ChildBackupEntry,
    EnqueuedJob, ExternalServiceBackupCapability, RetentionCleanupReport, ScheduleRunEntry,
    ScheduleRunJobEntry, ScheduleRunListResponse, ScheduleRunResponse, ScheduleRunSummary,
    ScheduleRunSummaryList,
};
use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, patch, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use temps_auth::{permission_guard, require_sensitive_action, Permission, RequireAuth};
use temps_core::detached_write::run_to_completion;
use temps_core::problemdetails;
use temps_core::problemdetails::{Problem, ProblemDetails};
use temps_core::secret_string::SecretString;
use temps_core::RequestMetadata;
use temps_core::SensitiveAction;
use tracing::{error, warn};
use utoipa::{IntoParams, OpenApi, ToSchema};

impl From<ResolveEngineError> for Problem {
    fn from(error: ResolveEngineError) -> Self {
        match error {
            ResolveEngineError::Unsupported { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Unsupported Service Type")
                .with_detail(error.to_string()),
            ResolveEngineError::WalgProbeFailed { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Engine Detection Failed")
                    .with_detail(error.to_string())
            }
            ResolveEngineError::LocalDockerUnavailable { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Docker Unavailable")
                    .with_detail(error.to_string())
            }
            // A refusal is the answer every endpoint gives for it, with what
            // it stopped here. A rejected request (this server's token, a
            // container the node does not have) needs someone to look at the
            // node, not a retry. Anything else can pass. The last two can name
            // the agent's address, so they are logged and not returned.
            ResolveEngineError::WorkerCheckFailed {
                service_id,
                node_id,
                ref source,
                ..
            } => match (
                temps_providers::service_operation_refused(source),
                rejected_check(source),
            ) {
                (Some(refused), _) => refused.with_detail(error.to_string()),
                (None, Some(reason)) => {
                    warn!(service_id, node_id, error = %source, "worker rejected the backup tool check");
                    problemdetails::new(StatusCode::CONFLICT)
                        .with_title("Backup Check Rejected By Node")
                        .with_detail(format!(
                            "The backup tools of service {service_id} could not be checked on \
                             worker node {node_id}, and nothing was started: {reason}"
                        ))
                        .with_value("error_code", "NODE_REJECTED_BACKUP_CHECK")
                }
                (None, None) => {
                    warn!(service_id, node_id, error = %source, "worker gave no answer to the backup tool check");
                    temporarily_unavailable_problem(
                        format!(
                            "The backup tools of service {service_id} could not be checked on \
                             worker node {node_id}, which decides the kind of backup. Nothing was \
                             started. Check that the node and the service are running, then retry"
                        ),
                        SERVICE_CONTAINER_RETRY_AFTER_SECS,
                    )
                }
            }
            .with_value("service_id", service_id)
            .with_value("node_id", node_id),
        }
    }
}

impl From<BackupError> for Problem {
    fn from(error: BackupError) -> Self {
        match error {
            BackupError::NotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Resource Not Found")
                .with_detail(error.to_string()),

            BackupError::Validation(ref msg) => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Validation Error")
                .with_detail(msg.clone()),

            BackupError::InvalidS3Endpoint { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid S3 Endpoint")
                .with_detail(error.to_string()),

            BackupError::ScheduleHasNoTargets { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_type(SCHEDULE_HAS_NO_TARGETS_PROBLEM_TYPE)
                    .with_title("Backup Schedule Would Back Up Nothing")
                    .with_detail(error.to_string())
            }

            BackupError::Schedule(ref msg) => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Schedule Error")
                .with_detail(msg.clone()),

            BackupError::AlreadyInFlight { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Backup Already In Flight")
                .with_detail(error.to_string()),

            BackupError::ScheduleRunAlreadyInFlight { existing_run_id } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Schedule Run Already In Flight")
                    .with_detail(format!(
                        "A run for this schedule is already in flight \
                         (existing run id: {}). Wait for it to finish \
                         before triggering a new run.",
                        existing_run_id
                    ))
            }

            BackupError::BackupNotTerminal { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Backup Is Still Running")
                .with_detail(error.to_string()),

            BackupError::BackupHasRestoreHistory { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Backup Is Referenced By Restore History")
                    .with_detail(error.to_string())
            }

            BackupError::CleanupPreviewStale { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Cleanup Preview Is Stale")
                .with_detail(error.to_string()),

            BackupError::ScheduleTargetsChanged { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Backup Schedule Targets Changed")
                .with_detail(error.to_string()),

            BackupError::ClusterBackupUnsupported { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Cluster Backup Not Supported Here")
                    .with_detail(error.to_string())
            }

            BackupError::Unsupported(_) => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Backup Cannot Be Safely Deleted")
                .with_detail(error.to_string()),

            BackupError::Forbidden { .. } => problemdetails::new(StatusCode::FORBIDDEN)
                .with_title("Insufficient Permissions")
                .with_detail(error.to_string()),

            BackupError::S3Unreachable {
                ref endpoint, kind, ..
            } => {
                let status = if kind.is_configuration_error() {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::BAD_GATEWAY
                };
                problemdetails::new(status)
                    .with_title(kind.title())
                    .with_value("failure", kind.slug())
                    .with_value("endpoint", endpoint.clone())
                    .with_detail(error.to_string())
            }

            BackupError::PartialDeletion { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Backup Was Partially Deleted")
                    .with_detail(error.to_string())
            }

            BackupError::DefaultSourceConflict { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_type(DEFAULT_SOURCE_CONFLICT_PROBLEM_TYPE)
                .with_title("Default S3 Source Changed Concurrently")
                .with_detail(error.to_string()),

            BackupError::TemporarilyUnavailable {
                retry_after_secs, ..
            } => temporarily_unavailable_problem(error.to_string(), retry_after_secs),

            // Nothing failed: the service's container must be recreated (or,
            // on the control plane, backed up elsewhere) first.
            BackupError::ServiceClusterDnsUnavailable { service_id, .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_type(SERVICE_CLUSTER_DNS_UNAVAILABLE_PROBLEM_TYPE)
                    .with_title("Service Container Lacks Cluster DNS")
                    .with_value("service_id", service_id)
                    .with_detail(error.to_string())
            }

            // The same answer every endpoint gives for a refused operation.
            BackupError::ServiceOperationRefused {
                service_id,
                ref source,
            } => temps_providers::service_operation_refused(source)
                .unwrap_or_else(|| {
                    problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .with_title("Service Check Failed")
                })
                .with_value("service_id", service_id)
                .with_detail(error.to_string()),

            // The runtime's message names containers and hosts: log it, and
            // tell the client which service was busy and when to retry.
            BackupError::ServiceContainerUnavailable {
                ref service_name,
                ref container,
                ref reason,
                ..
            } => {
                warn!(
                    service = %service_name,
                    container = %container,
                    reason = %reason,
                    "managed service container could not run a backup command"
                );
                temporarily_unavailable_problem(
                    error.client_message(),
                    SERVICE_CONTAINER_RETRY_AFTER_SECS,
                )
            }

            BackupError::BackupStorageUnreadable { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Backup Storage Could Not Be Read")
                    .with_value("failure", "object_storage")
                    .with_detail(error.to_string())
            }

            // As above: the runtime's message is logged, not sent.
            BackupError::BackupCleanupUnavailable {
                ref backup_id,
                ref problem,
                ref reason,
            } => {
                error!(
                    backup_id = %backup_id,
                    problem = %problem,
                    reason = %reason,
                    "the control plane could not run the backup cleanup container"
                );
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Backup Cleanup Container Could Not Run")
                    .with_value("failure", "cleanup_container")
                    .with_detail(error.client_message())
            }

            // A pool that could not hand out a connection, or a connection
            // that dropped, clears by itself: tell the client to retry
            // instead of reporting a failure it cannot act on.
            BackupError::Database(ref db_error) if error.is_transient_database_failure() => {
                error!(error = %db_error, "backup request hit a transient database failure");
                temporarily_unavailable_problem(
                    "The backup database is temporarily unavailable; retry the request".to_string(),
                    TRANSIENT_RETRY_AFTER_SECS,
                )
            }

            internal_error @ (BackupError::Database(_)
            | BackupError::S3(_)
            | BackupError::Configuration(_)
            | BackupError::ExternalService(_)
            | BackupError::Internal { .. }
            | BackupError::NotificationError(_)
            | BackupError::Io(_)
            | BackupError::Serialization(_)
            | BackupError::Authorization { .. }) => {
                error!(error = %internal_error, "backup request failed internally");
                // The underlying message can name endpoints, containers or
                // credentials' owners, so it stays in the server log. The
                // client still learns which part failed, which is what it
                // needs to decide between retrying and giving up.
                let (failure, detail) = internal_failure_summary(&internal_error);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_value("failure", failure)
                    .with_detail(detail)
            }
        }
    }
}

/// Problem `type` for a create or set-default that lost a race for the
/// default S3 source.
pub const DEFAULT_SOURCE_CONFLICT_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/s3-source-default-conflict";

/// Problem `type` for a schedule create, update or detach that would leave
/// the schedule with no databases and without the control plane.
pub const SCHEDULE_HAS_NO_TARGETS_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/backup-schedule-has-no-targets";

/// Problem `type` for a check from a service whose container cannot resolve
/// overlay addresses.
pub const SERVICE_CLUSTER_DNS_UNAVAILABLE_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/service-cluster-dns-unavailable";

/// Problem `type` for a backup request that failed for a transient reason.
pub const TEMPORARILY_UNAVAILABLE_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/backup-temporarily-unavailable";

/// Seconds a client should wait before retrying after a transient failure.
const TRANSIENT_RETRY_AFTER_SECS: u64 = 5;

/// Seconds to wait when a managed service's container was busy: long enough
/// for a stop, restart or deletion to finish.
const SERVICE_CONTAINER_RETRY_AFTER_SECS: u64 = 15;

fn temporarily_unavailable_problem(detail: String, retry_after_secs: u64) -> Problem {
    problemdetails::new(StatusCode::SERVICE_UNAVAILABLE)
        .with_type(TEMPORARILY_UNAVAILABLE_PROBLEM_TYPE)
        .with_title("Temporarily Unavailable")
        .with_value("retry_after_seconds", retry_after_secs)
        .with_detail(detail)
        .with_retry_after(retry_after_secs)
}

/// What part of a backup request failed, as a stable slug and a sentence that
/// carries no internal detail.
fn internal_failure_summary(error: &BackupError) -> (&'static str, &'static str) {
    match error {
        BackupError::Database(_) => (
            "database",
            "A database operation failed while processing the backup request",
        ),
        BackupError::S3(_) => (
            "object_storage",
            "The request to the backup's object storage failed",
        ),
        BackupError::Configuration(_) => (
            "configuration",
            "The stored backup configuration could not be used",
        ),
        BackupError::ExternalService(_) => (
            "managed_service",
            "The managed service the backup belongs to could not run the operation",
        ),
        BackupError::NotificationError(_) => {
            ("notification", "Sending the backup notification failed")
        }
        BackupError::Io(_) => ("io", "A local file operation failed"),
        BackupError::Serialization(_) => (
            "metadata",
            "The backup's stored metadata could not be read or written",
        ),
        BackupError::Authorization { .. } => (
            "authorization",
            "Access to the backup could not be verified",
        ),
        BackupError::Internal { .. }
        | BackupError::Validation(_)
        | BackupError::InvalidS3Endpoint { .. }
        | BackupError::ScheduleHasNoTargets { .. }
        | BackupError::S3Unreachable { .. }
        | BackupError::Schedule(_)
        | BackupError::NotFound { .. }
        | BackupError::Unsupported(_)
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
        | BackupError::ServiceContainerUnavailable { .. }
        | BackupError::BackupStorageUnreadable { .. }
        | BackupError::BackupCleanupUnavailable { .. }
        | BackupError::ServiceClusterDnsUnavailable { .. }
        | BackupError::ServiceOperationRefused { .. }
        | BackupError::Forbidden { .. } => {
            ("internal", "The backup operation could not be completed")
        }
    }
}

impl From<BackupCapabilityError> for Problem {
    fn from(error: BackupCapabilityError) -> Self {
        match error {
            BackupCapabilityError::ServiceNotFound { service_id } => {
                let detail = format!(
                    "External service {service_id} was not found while checking backup capability"
                );
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("External Service Not Found")
                    .with_detail(detail)
            }
            BackupCapabilityError::LoadService { service_id, source } => {
                error!(service_id, error = %source, "Could not load backup capability source");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Backup Capability Unavailable")
                    .with_detail(format!(
                        "Could not determine backup capability for external service {service_id}"
                    ))
            }
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(
        list_s3_sources,
        create_s3_source,
        get_s3_source,
        update_s3_source,
        delete_s3_source,
        set_default_s3_source,
        test_s3_source_connection,
        test_s3_connection_preview,
        list_backup_schedules,
        create_backup_schedule,
        get_backup_schedule,
        delete_backup_schedule,
        list_backups_for_schedule,
        list_schedule_runs,
        list_schedule_run_jobs,
        run_backup_for_source,
        run_schedule_now,
        cancel_backup,
        cancel_schedule_run,
        list_source_backups,
        list_external_service_backups,
        get_backup,
        delete_backup,
        cleanup_expired_backups,
        list_backup_children,
        disable_backup_schedule,
        enable_backup_schedule,
        update_backup_schedule,
        run_external_service_backup,
        external_service_backup_preflight,
        get_external_service_backup_capability,
        list_backup_alerts,
        list_schedule_services,
        attach_schedule_services,
        detach_schedule_service,
        list_service_schedules
    ),
    components(
        schemas(
            CreateS3SourceRequest,
            UpdateS3SourceRequest,
            CreateBackupScheduleRequest,
            UpdateBackupScheduleRequest,
            RunBackupRequest,
            RunExternalServiceBackupRequest,
            ExternalServiceBackupPreflightResponse,
            S3SourceResponse,
            S3ConnectionTestResponse,
            S3ConnectionCheckOrigin,
            BackupScheduleResponse,
            BackupResponse,
            BackupList,
            ExternalServiceSummary,
            ExternalServiceBackupCapabilityResponse,
            ExternalServiceBackupResponse,
            SourceBackupIndexResponse,
            SourceBackupEntry,
            ServiceBackupListResponse,
            ServiceBackupEntryResponse,
            BackupAlertResponse,
            BackupAlertListResponse,
            ScheduleRunEntry,
            ScheduleRunListResponse,
            ScheduleRunSummary,
            ScheduleRunSummaryList,
            ScheduleRunJobEntry,
            ScheduleRunResponse,
            EnqueuedJob,
            CancelBackupResponse,
            RetentionCleanupReport,
            ChildBackupEntryResponse,
            ChildBackupListResponse,
            AttachScheduleServicesRequest,
            AttachScheduleServicesResponse,
        )
    ),
    info(
        title = "Backups API",
        description = "API endpoints for managing backup operations and schedules. \
        Handles S3 source configuration, backup scheduling, execution, and monitoring.",
        version = "1.0.0"
    ),
    tags(
        (name = "Backups", description = "Backup management endpoints")
    )
)]
pub struct BackupApiDoc;

#[derive(Deserialize, ToSchema, Clone)]
pub struct CreateS3SourceRequest {
    pub name: String,
    pub bucket_name: String,
    pub bucket_path: String,
    /// Access key ID of the bucket's credentials, for example `AKIA...` on AWS.
    /// Required, except with `backing_service_id`: left out together with
    /// `secret_key`, the managed service's own keys are used.
    // A credential type, so the assistant collects it in the same private form
    // as the secret key and never sees either.
    #[serde(default)]
    pub access_key_id: SecretString,
    /// Secret access key that goes with the access key ID. Shown once by the
    /// provider; stored encrypted and never returned. Left out with
    /// `access_key_id` when `backing_service_id` supplies them.
    #[serde(default)]
    pub secret_key: SecretString,
    /// Region of the bucket. Required, except with `backing_service_id`,
    /// where it defaults to `us-east-1` (what Temps-managed stores answer to).
    #[serde(default)]
    pub region: String,
    /// Optional endpoint for S3-compatible services like MinIO or RustFS,
    /// with or without a scheme. Stored with an explicit scheme: without
    /// one, `use_tls` decides it (plain `http://` when that is unset too).
    /// With `backing_service_id` and no endpoint, the address the control
    /// plane reaches the managed service at is used; backups that run in a
    /// container reach it by its internal name instead, unless both run on the control plane.
    #[schema(example = "http://minio.example.com:9000")]
    pub endpoint: Option<String>,
    /// Whether the endpoint is reached over TLS. Only needed for an endpoint
    /// entered without a scheme; one that conflicts with the endpoint's
    /// scheme is rejected.
    #[serde(default)]
    #[schema(example = false)]
    pub use_tls: Option<bool>,
    /// Whether to use path-style addressing (default: true). Forced on for
    /// an IP-address endpoint and a Temps-managed object store.
    #[schema(example = true)]
    pub force_path_style: Option<bool>,
    /// When true, make this the default source (will swap out any existing default).
    /// The very first S3 source is always created as default regardless of this flag.
    #[schema(example = false)]
    pub is_default: Option<bool>,
    /// Managed RustFS/S3 service that supplies this destination. When set,
    /// schedules using this source can never target that service itself,
    /// and a missing endpoint, region and key pair are taken from it.
    pub backing_service_id: Option<i32>,
    /// What a worker node receives when it backs up or restores one of its
    /// services into this source. Default `scoped`.
    #[serde(default)]
    pub worker_credentials: Option<WorkerCredentialsPolicy>,
}

/// What a worker node may receive from an S3 source (ADR-102).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkerCredentialsPolicy {
    /// Only a credential limited to the job's own backup and operations.
    /// A source that cannot mint one (no STS) refuses worker jobs.
    Scoped,
    /// The source's own credential when it cannot mint a scoped one. The
    /// worker can then read and delete every object in the bucket.
    AllowFull,
}

impl WorkerCredentialsPolicy {
    pub fn as_column(self) -> &'static str {
        match self {
            Self::Scoped => temps_entities::s3_sources::WORKER_CREDENTIALS_SCOPED,
            Self::AllowFull => temps_entities::s3_sources::WORKER_CREDENTIALS_ALLOW_FULL,
        }
    }

    /// The stored value; anything but `allow_full` reads as `scoped`, the
    /// safe one.
    pub fn from_column(value: &str) -> Self {
        if value == temps_entities::s3_sources::WORKER_CREDENTIALS_ALLOW_FULL {
            Self::AllowFull
        } else {
            Self::Scoped
        }
    }
}

#[derive(Deserialize, ToSchema, Clone)]
pub struct UpdateS3SourceRequest {
    /// Optional new name for the source
    pub name: Option<String>,
    /// Optional new bucket name
    pub bucket_name: Option<String>,
    /// Optional new bucket path
    pub bucket_path: Option<String>,
    /// Optional new access key ID
    pub access_key_id: Option<SecretString>,
    /// Optional new secret key
    pub secret_key: Option<SecretString>,
    /// Optional new region
    pub region: Option<String>,
    /// Optional new endpoint for S3-compatible services, with or without a
    /// scheme. An empty string clears it (AWS S3 itself).
    #[schema(example = "http://minio.example.com:9000")]
    pub endpoint: Option<String>,
    /// Whether the endpoint is reached over TLS; decides the scheme of an
    /// endpoint entered without one, and must agree with one entered with it.
    #[serde(default)]
    #[schema(example = false)]
    pub use_tls: Option<bool>,
    /// Optional new path-style addressing setting
    #[schema(example = true)]
    pub force_path_style: Option<bool>,
    /// Optional new worker credentials policy.
    #[serde(default)]
    pub worker_credentials: Option<WorkerCredentialsPolicy>,
}

#[derive(Deserialize, ToSchema)]
pub struct CreateBackupScheduleRequest {
    pub name: String,
    /// Always `full`: every scheduled run takes a full backup.
    #[schema(schema_with = schedule_backup_type_schema)]
    pub backup_type: String,
    pub retention_period: i32,
    /// Optional S3 source. If omitted, the current default S3 source is used.
    pub s3_source_id: Option<i32>,
    /// Cron expression with a leading seconds field: `sec min hour day-of-month
    /// month day-of-week`, for example `0 0 3 * * *` for every day at 03:00
    /// UTC. A five-field expression such as `0 3 * * *` is rejected.
    #[schema(example = "0 0 3 * * *")]
    pub schedule_expression: String,
    pub enabled: bool,
    pub description: Option<String>,
    pub tags: Vec<String>,
    /// Optional wall-clock timeout override for jobs created by this schedule
    /// (seconds). When set, overrides the engine-family default. `null` means
    /// "use engine default." The per-job `max_runtime_secs` in
    /// `EnqueueJobParams` can still override this for ad-hoc triggers.
    pub max_runtime_secs: Option<i64>,
    /// When `true` (default), the schedule backs up every external service
    /// on the host — including databases created in the future. When
    /// `false`, the schedule backs up only the services supplied in
    /// `service_ids` (or later attached through the schedule-services API).
    /// Omit to use the default.
    #[serde(default)]
    pub target_all_services: Option<bool>,
    /// When `true` (default), every run also produces a `control_plane`
    /// backup of Temps's own database. Operators who use Temps purely as
    /// a backup orchestrator for external DBs can set this to `false` to
    /// keep the run history focused on those services.
    #[serde(default)]
    pub include_control_plane: Option<bool>,
    /// External services to target when `target_all_services` is `false`.
    /// The schedule and these memberships are created atomically, so an
    /// enabled schedule can never be observed without its requested targets.
    #[serde(default)]
    pub service_ids: Vec<i32>,
}

/// Deserializer for `Option<Option<i64>>` that maps:
/// - field absent → `None` (leave the column unchanged)
/// - field present with JSON `null` → `Some(None)` (clear the column)
/// - field present with a number → `Some(Some(n))` (set to value)
fn deserialize_optional_optional_i64<'de, D>(
    deserializer: D,
) -> Result<Option<Option<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // This function is only invoked when the key is *present* — serde uses the
    // field's `#[serde(default)]` (→ `None`, "leave unchanged") for an absent key.
    // Deserialize as `serde_json::Value` (NOT `Option<Value>`): the latter
    // collapses a present `null` to `None`, losing the "clear" signal, so a
    // present `null` → `Value::Null` → `Some(None)` (clear), number → `Some(Some(n))`.
    let value: serde_json::Value = serde::Deserialize::deserialize(deserializer)?;
    match value {
        serde_json::Value::Null => Ok(Some(None)),
        v => {
            let n: i64 = serde_json::from_value(v).map_err(serde::de::Error::custom)?;
            Ok(Some(Some(n)))
        }
    }
}

/// Request body for updating an existing backup schedule via `PATCH /api/backups/schedules/{id}`.
///
/// All fields are optional; only present fields are updated. Absent fields
/// leave the corresponding column unchanged.
#[derive(Debug, Deserialize, ToSchema, Clone)]
pub struct UpdateBackupScheduleRequest {
    /// New schedule name. Skipped when `None`. Must not be empty if provided.
    pub name: Option<String>,
    /// New human-readable description. Pass an empty string `""` to clear.
    pub description: Option<String>,
    /// New cron expression with a leading seconds field (`sec min hour
    /// day-of-month month day-of-week`, e.g. `0 0 3 * * *`). When changed,
    /// `next_run` is recomputed.
    #[schema(example = "0 0 3 * * *")]
    pub schedule_expression: Option<String>,
    /// Days to retain backups produced by this schedule. Must be >= 1.
    pub retention_period: Option<i32>,
    /// Per-schedule wall-clock timeout override (seconds).
    ///
    /// - `None` (field absent) — leave current value unchanged
    /// - `Some(None)` (field present, JSON `null`) — clear override; fall back to engine default
    /// - `Some(Some(n))` — set to `n` seconds (must be >= 60)
    #[serde(default, deserialize_with = "deserialize_optional_optional_i64")]
    pub max_runtime_secs: Option<Option<i64>>,
    /// Enable or disable the schedule. Skipped when `None`.
    pub enabled: Option<bool>,
    /// Replace the full tag list. Skipped when `None`.
    pub tags: Option<Vec<String>>,
    /// Toggle between "back up every database" (`true`) and "back up only
    /// the explicit list" (`false`). When set to `true`, the server clears
    /// the explicit membership rows for this schedule.
    pub target_all_services: Option<bool>,
    /// Toggle whether the control-plane backup is produced on every run.
    pub include_control_plane: Option<bool>,
    /// Replace the explicit external-service selection atomically with the
    /// schedule update. Only meaningful when `target_all_services` resolves
    /// to `false`; an empty list explicitly clears the selection.
    pub service_ids: Option<Vec<i32>>,
}

/// Returns the names of fields that are present (i.e., `Some`) in the patch
/// request, for inclusion in the audit log.
fn changed_fields_for_audit(request: &UpdateBackupScheduleRequest) -> Vec<String> {
    let mut fields = Vec::new();
    if request.name.is_some() {
        fields.push("name".to_string());
    }
    if request.description.is_some() {
        fields.push("description".to_string());
    }
    if request.schedule_expression.is_some() {
        fields.push("schedule_expression".to_string());
    }
    if request.retention_period.is_some() {
        fields.push("retention_period".to_string());
    }
    if request.max_runtime_secs.is_some() {
        fields.push("max_runtime_secs".to_string());
    }
    if request.enabled.is_some() {
        fields.push("enabled".to_string());
    }
    if request.tags.is_some() {
        fields.push("tags".to_string());
    }
    if request.target_all_services.is_some() {
        fields.push("target_all_services".to_string());
    }
    if request.include_control_plane.is_some() {
        fields.push("include_control_plane".to_string());
    }
    if request.service_ids.is_some() {
        fields.push("service_ids".to_string());
    }
    fields
}

#[derive(Deserialize, ToSchema, Clone)]
pub struct RunBackupRequest {
    /// Type of backup to perform
    #[schema(example = "full")]
    pub backup_type: String,
}

#[derive(Deserialize, ToSchema, Clone)]
pub struct RunExternalServiceBackupRequest {
    /// ID of the S3 source to store the backup. If omitted, the current default S3 source is used.
    #[schema(example = 1)]
    pub s3_source_id: Option<i32>,
    /// Type of backup to perform (e.g., "full", "incremental")
    #[schema(example = "full")]
    pub backup_type: Option<String>,
    /// Acknowledge that this backup restarts the database. Required (`true`)
    /// when `GET /backups/external-services/{id}/run-preflight` reports
    /// `restarts_database`; otherwise the request is refused with a 409 and
    /// nothing is started.
    #[serde(default)]
    pub confirm_restart: Option<bool>,
}

/// What running a backup of this service now would do, so a client can warn
/// before starting it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ExternalServiceBackupPreflightResponse {
    pub service_id: i32,
    /// Engine that would run the backup (e.g. "postgres_walg").
    #[schema(example = "postgres_walg")]
    pub engine: String,
    /// The backup restarts the database (PostgreSQL with WAL archiving off).
    /// Send `confirm_restart: true` to run it.
    pub restarts_database: bool,
    /// Why, when `restarts_database` is true.
    pub reason: Option<String>,
}

/// Response type for external service backup
#[derive(Debug, Serialize, ToSchema)]
pub struct ExternalServiceBackupResponse {
    pub id: i32,
    pub service_id: i32,
    pub backup_id: i32,
    pub backup_type: String,
    pub state: String,
    #[schema(example = "2025-01-15T14:30:00.123Z")]
    pub started_at: String,
    #[schema(example = "2025-01-15T14:35:00.456Z")]
    pub finished_at: Option<String>,
    pub size_bytes: Option<i64>,
    pub s3_location: String,
    pub error_message: Option<String>,
    pub metadata: serde_json::Value,
    pub checksum: Option<String>,
    pub compression_type: String,
    pub created_by: i32,
    #[schema(example = "2025-02-15T14:30:00.123Z")]
    pub expires_at: Option<String>,
    /// Immutable provenance retained when the source service is deleted.
    pub service_name_snapshot: Option<String>,
    pub service_type_snapshot: Option<String>,
    /// Set on the response to a manual run: this backup restarts the
    /// database to turn WAL archiving on before backing it up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restarts_database: Option<bool>,
}

impl From<temps_entities::external_service_backups::Model> for ExternalServiceBackupResponse {
    fn from(backup: temps_entities::external_service_backups::Model) -> Self {
        Self {
            id: backup.id,
            service_id: backup.service_id,
            backup_id: backup.backup_id,
            backup_type: backup.backup_type,
            state: backup.state,
            started_at: backup.started_at.to_rfc3339(),
            finished_at: backup.finished_at.map(|dt| dt.to_rfc3339()),
            size_bytes: backup.size_bytes,
            s3_location: backup.s3_location,
            error_message: backup.error_message,
            metadata: backup.metadata.clone(),
            checksum: backup.checksum,
            compression_type: backup.compression_type,
            created_by: backup.created_by,
            expires_at: backup.expires_at.map(|dt| dt.to_rfc3339()),
            service_name_snapshot: backup.service_name_snapshot,
            service_type_snapshot: backup.service_type_snapshot,
            restarts_database: None,
        }
    }
}

/// A single child backup entry in the `GET /backups/{id}/children` response.
///
/// Each entry corresponds to one `external_service_backups` row joined with
/// `external_services`, providing service metadata without a second request.
#[derive(Debug, Serialize, ToSchema)]
pub struct ChildBackupEntryResponse {
    /// Row ID from `external_service_backups`.
    pub id: i32,
    /// FK to `external_services.id`.
    pub service_id: i32,
    /// Human-readable name of the external service (e.g. "redis-prod").
    pub service_name: String,
    /// Service type string (e.g. "postgres", "redis", "mongodb", "s3").
    #[schema(example = "postgres")]
    pub service_type: String,
    /// Current state: "pending" | "running" | "completed" | "failed".
    pub state: String,
    /// Backup variant (e.g. "full", "incremental").
    pub backup_type: String,
    /// When the child backup started (RFC 3339).
    #[schema(example = "2025-01-15T14:30:00.123Z")]
    pub started_at: String,
    /// When the child backup finished, if known.
    #[schema(example = "2025-01-15T14:35:00.456Z")]
    pub finished_at: Option<String>,
    /// Size of the child backup in bytes, if available.
    pub size_bytes: Option<i64>,
    /// Object key or `s3://` URL where the backup data lives.
    pub s3_location: String,
    /// Engine-reported error message when `state = "failed"`.
    pub error_message: Option<String>,
    /// Compression algorithm used (e.g. "gzip", "lz4").
    pub compression_type: String,
}

impl From<ChildBackupEntry> for ChildBackupEntryResponse {
    fn from(entry: ChildBackupEntry) -> Self {
        Self {
            id: entry.id,
            service_id: entry.service_id,
            service_name: entry.service_name,
            service_type: entry.service_type,
            state: entry.state,
            backup_type: entry.backup_type,
            started_at: entry.started_at.to_rfc3339(),
            finished_at: entry.finished_at.map(|dt| dt.to_rfc3339()),
            size_bytes: entry.size_bytes,
            s3_location: entry.s3_location,
            error_message: entry.error_message,
            compression_type: entry.compression_type,
        }
    }
}

/// Response body for `GET /backups/{id}/children`.
///
/// Returns an empty `children` list (not 404) when the parent backup has no
/// child records (e.g. control-plane backups).
#[derive(Debug, Serialize, ToSchema)]
pub struct ChildBackupListResponse {
    /// Zero or more child backup entries ordered by `external_service_backups.id` ASC.
    pub children: Vec<ChildBackupEntryResponse>,
}

/// Response type for S3 source
#[derive(Serialize, ToSchema)]
pub struct S3SourceResponse {
    pub id: i32,
    pub name: String,
    pub bucket_name: String,
    pub bucket_path: String,
    #[schema(example = "AKIAXXXXXXXXXXXXXXXX")]
    pub access_key_id: String,
    #[schema(write_only)]
    pub secret_key: String,
    pub region: String,
    #[schema(example = "http://minio.example.com:9000")]
    pub endpoint: Option<String>,
    /// The endpoint every client (WAL-G, restore and worker jobs) receives,
    /// always with an explicit scheme. `None` for AWS S3 itself.
    #[schema(example = "http://10.0.0.5:9000")]
    pub effective_endpoint: Option<String>,
    pub force_path_style: Option<bool>,
    /// Whether clients actually use path-style addressing.
    pub effective_force_path_style: bool,
    /// Why `effective_force_path_style` has its value: the source's own
    /// setting, or forced because the endpoint is an IP address or a
    /// Temps-managed object store.
    pub path_style_reason: temps_core::s3_endpoint::PathStyleReason,
    pub is_default: bool,
    /// True when this source was auto-provisioned by a Temps Cloud link
    /// rather than entered by an operator. Managed sources cannot be edited
    /// or deleted from this API; disconnect Temps Cloud to remove one.
    pub managed_by_cloud: bool,
    /// What a worker node receives from this source (ADR-102).
    pub worker_credentials: WorkerCredentialsPolicy,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Response body for an S3 connection test.
#[derive(Serialize, ToSchema)]
pub struct S3ConnectionTestResponse {
    /// Whether the connection and credentials worked, from everywhere that
    /// was checked.
    pub ok: bool,
    /// Human-readable message (success confirmation or error detail),
    /// saying where the connection was checked from.
    pub message: String,
    /// Where the connection was checked from.
    pub checked_from: S3ConnectionCheckOrigin,
    /// With `service_id`: the endpoint that service's backups use, which is
    /// the managed store's internal name unless both run on the control plane.
    pub service_endpoint: Option<String>,
}

/// Where an S3 connection test ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum S3ConnectionCheckOrigin {
    /// The control plane's own process only. A backup of a service on a
    /// worker node connects from that node, which this does not prove.
    ControlPlane,
    /// The control plane (credentials and bucket) and, for the connection,
    /// the service's own container on its node, where its backups run.
    ServiceContainer,
}

/// Query of the S3 source connection test.
#[derive(Debug, Deserialize, IntoParams)]
pub struct TestS3SourceQuery {
    /// Also check the connection from inside this PostgreSQL service's
    /// container, on its node: where its WAL-G backups connect from. Other
    /// engines upload from the control plane and are refused with 400.
    pub service_id: Option<i32>,
}

/// Response type for backup schedule
#[derive(Serialize, ToSchema)]
pub struct BackupScheduleResponse {
    pub id: i32,
    pub name: String,
    pub backup_type: String,
    pub retention_period: i32,
    pub s3_source_id: i32,
    #[schema(example = "0 0 3 * * *")]
    pub schedule_expression: String,
    pub enabled: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub next_run: Option<chrono::DateTime<chrono::Utc>>,
    pub last_run: Option<chrono::DateTime<chrono::Utc>>,
    /// Per-schedule wall-clock timeout override for backup jobs (seconds).
    /// `null` means the default of four hours (14400 seconds) is used.
    pub max_runtime_secs: Option<i64>,
    /// When `true`, the schedule auto-includes every external service on
    /// the host (and any future ones). When `false`, the schedule only
    /// targets services attached via `backup_schedule_services`.
    pub target_all_services: bool,
    /// When `true`, every run also produces a `control_plane` backup
    /// (Temps's own Postgres). When `false`, only the external service
    /// fan-out happens.
    pub include_control_plane: bool,
}

/// Body for `POST /api/backups/schedules/{id}/services` — attach external
/// services to a backup schedule. Idempotent.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AttachScheduleServicesRequest {
    /// External service ids to attach. Duplicates are de-duplicated server-side.
    pub service_ids: Vec<i32>,
}

/// Response for `POST /api/backups/schedules/{id}/services`.
#[derive(Debug, Serialize, ToSchema)]
pub struct AttachScheduleServicesResponse {
    /// Number of rows actually inserted (excludes rows skipped by
    /// `ON CONFLICT DO NOTHING`).
    pub inserted: u64,
    /// Total number of services now attached to the schedule.
    pub total_attached: usize,
}

/// Summary of the external service that owns a backup. Only populated for
/// external-service backups (Redis, Postgres, etc.); absent for control-plane
/// backups.
#[derive(Debug, Serialize, ToSchema)]
pub struct ExternalServiceSummary {
    /// Database id of the external service.
    pub id: i32,
    /// Human-readable service name (e.g. "redis-prod").
    pub name: String,
    /// Service type string (e.g. "postgres", "redis", "mongodb").
    #[schema(example = "postgres")]
    pub service_type: String,
}

/// Response type for backup
#[derive(Debug, Serialize, ToSchema)]
pub struct BackupResponse {
    pub id: i32,
    pub name: String,
    pub backup_id: String,
    pub schedule_id: Option<i32>,
    pub backup_type: String,
    pub state: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Final size of the backup once completed. Null while running.
    pub size_bytes: Option<i64>,
    /// Best-effort partial size while a backup is still running, computed
    /// by listing the S3 prefix. Null when the backup is finished
    /// (`size_bytes` is authoritative in that case).
    pub live_size_bytes: Option<i64>,
    pub file_count: Option<i32>,
    pub s3_source_id: i32,
    pub s3_location: String,
    pub error_message: Option<String>,
    pub metadata: serde_json::Value,
    pub checksum: Option<String>,
    pub compression_type: String,
    pub created_by: i32,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub tags: Vec<String>,
    /// External service that owns this backup (Redis, Postgres, etc.).
    /// `null` for control-plane backups (the Temps server's own database).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_service: Option<ExternalServiceSummary>,
    /// Name of the engine step currently executing (e.g., `"walg_push"`).
    /// `null` when no `backup_jobs` row exists for this backup (legacy rows
    /// pre-dating ADR-014), or when the job has not yet completed its first step.
    pub current_step: Option<String>,
    /// How many times this job has been claimed and run. `null` for legacy
    /// backups with no `backup_jobs` row.
    pub attempts: Option<i32>,
    /// Maximum attempts before the job is permanently failed. `null` for
    /// legacy backups.
    pub max_attempts: Option<i32>,
    /// Resolved wall-clock timeout for this backup job (seconds). `null` for
    /// legacy backups. Derived from the three-tier resolution order:
    /// caller override → schedule override → engine default.
    pub max_runtime_secs: Option<i64>,
}

temps_core::paginated_response!(
    /// One page of a schedule's backups, newest first.
    BackupList,
    BackupResponse
);

/// Response type for source backup index
#[derive(Serialize, ToSchema)]
pub struct SourceBackupIndexResponse {
    /// Errors encountered during the optional bucket scan.
    pub scan_errors: Vec<String>,
    /// List of backups in the source
    pub backups: Vec<SourceBackupEntry>,
    /// When the index was last updated
    #[schema(example = "2024-01-15T14:30:00.123Z")]
    pub last_updated: String,
}

/// Entry in the source backup index. Covers both DB-tracked backups
/// (have a row in `backups`) and S3-scan discoveries (raw S3 objects with
/// no DB row — used for disaster-recovery from another Temps instance).
#[derive(Serialize, ToSchema)]
pub struct SourceBackupEntry {
    /// DB row id. Zero for S3-scan entries that have no DB row.
    #[schema(example = 1)]
    pub id: i32,
    /// UUID identifier from the DB row. Empty for S3-scan entries.
    #[schema(example = "550e8400-e29b-41d4-a716-446655440000")]
    pub backup_id: String,
    /// Human-friendly display name ("postgres backup (svc-name)" for DB
    /// rows, or a synthesized label derived from the S3 path for scans).
    #[schema(example = "postgres backup (postgres-n4ea)")]
    pub name: String,
    /// Backup variant as recorded by the backup pipeline (e.g. "full").
    #[schema(example = "full")]
    pub backup_type: String,
    /// When the backup was created. For S3-scan entries this is the
    /// object's LastModified time.
    #[schema(example = "2024-01-15T14:30:00.123Z")]
    pub created_at: String,
    /// When retention deletes this backup, if it is governed by a schedule.
    /// `null` for manual backups and S3-scan entries — those are kept until
    /// someone deletes them.
    #[schema(example = "2024-02-14T14:30:00.123Z")]
    pub expires_at: Option<String>,
    /// Size of the backup in bytes, if known.
    #[schema(example = 1024000)]
    pub size_bytes: Option<i64>,
    /// Raw S3 URL / key where the backup sits. For Postgres WAL-G backups
    /// this starts with `s3://`; for pg_dump-style backups it's the
    /// relative object key.
    #[schema(example = "s3://bucket/external_services/postgres/svc-name/walg")]
    pub location: String,
    /// Sidecar metadata.json location, if any. Empty when none.
    #[schema(example = "")]
    pub metadata_location: String,
    /// Engine that produced the backup ("postgres", "redis", "mongodb",
    /// "s3", "rustfs"). Used by the UI to mark engine-compat with the
    /// target service.
    #[schema(example = "postgres")]
    pub engine: Option<String>,
    /// Name of the service that produced the backup. For S3-scan entries
    /// this is parsed from the S3 path.
    #[schema(example = "postgres-n4ea")]
    pub origin_service_name: Option<String>,
    /// Storage format: "walg" for continuous-archive (PITR-capable),
    /// "pg_dump" for point-in-time dumps, "" for non-postgres.
    #[schema(example = "walg")]
    pub format: Option<String>,
    /// Provenance: "db" for rows in this Temps, "s3_scan" for objects
    /// discovered by the S3 bucket walk (e.g., backups made by another
    /// Temps instance).
    #[schema(example = "db")]
    pub source: String,
    /// Observed state ("completed", "running", "failed") — DB only.
    /// Empty string for S3-scan entries.
    #[schema(example = "completed")]
    pub state: String,
}

impl From<temps_entities::s3_sources::Model> for S3SourceResponse {
    fn from(source: temps_entities::s3_sources::Model) -> Self {
        // `true` when unset: what every client building from this source
        // assumes for a NULL `force_path_style`.
        let path_style = source.effective_path_style(true);
        let effective_endpoint = source.endpoint_url();
        Self {
            id: source.id,
            name: source.name,
            bucket_name: source.bucket_name,
            bucket_path: source.bucket_path,
            // Credentials are encrypted at rest — mask them in API responses
            access_key_id: "***".to_string(),
            secret_key: "***".to_string(),
            region: source.region,
            effective_endpoint,
            effective_force_path_style: path_style.force_path_style,
            path_style_reason: path_style.reason,
            endpoint: source.endpoint,
            force_path_style: source.force_path_style,
            is_default: source.is_default,
            managed_by_cloud: source.managed_by_cloud,
            worker_credentials: WorkerCredentialsPolicy::from_column(&source.worker_credentials),
            created_at: source.created_at,
            updated_at: source.updated_at,
        }
    }
}

impl From<temps_entities::backup_schedules::Model> for BackupScheduleResponse {
    fn from(schedule: temps_entities::backup_schedules::Model) -> Self {
        Self {
            id: schedule.id,
            name: schedule.name,
            backup_type: schedule.backup_type,
            retention_period: schedule.retention_period,
            s3_source_id: schedule.s3_source_id,
            schedule_expression: schedule.schedule_expression,
            enabled: schedule.enabled,
            created_at: schedule.created_at,
            updated_at: schedule.updated_at,
            description: schedule.description,
            tags: serde_json::from_str(&schedule.tags).unwrap_or_default(),
            next_run: schedule.next_run,
            last_run: schedule.last_run,
            max_runtime_secs: schedule.max_runtime_secs,
            target_all_services: schedule.target_all_services,
            include_control_plane: schedule.include_control_plane,
        }
    }
}

impl From<temps_entities::external_services::Model> for ExternalServiceSummary {
    fn from(svc: temps_entities::external_services::Model) -> Self {
        Self {
            id: svc.id,
            name: svc.name,
            service_type: svc.service_type,
        }
    }
}

impl From<temps_entities::backups::Model> for BackupResponse {
    fn from(backup: temps_entities::backups::Model) -> Self {
        Self {
            id: backup.id,
            name: backup.name,
            backup_id: backup.backup_id,
            schedule_id: backup.schedule_id,
            backup_type: backup.backup_type,
            state: backup.state,
            started_at: backup.started_at,
            completed_at: backup.finished_at,
            size_bytes: backup.size_bytes,
            live_size_bytes: None,
            file_count: backup.file_count,
            s3_source_id: backup.s3_source_id,
            s3_location: backup.s3_location,
            error_message: backup.error_message,
            metadata: serde_json::from_str(&backup.metadata).unwrap_or_default(),
            checksum: backup.checksum,
            compression_type: backup.compression_type,
            created_by: backup.created_by,
            expires_at: backup.expires_at,
            tags: serde_json::from_str(&backup.tags).unwrap_or_default(),
            // Populated by the handler when the linked external service is available.
            external_service: None,
            // Populated by the handler via get_latest_job_for_backup.
            current_step: None,
            attempts: None,
            max_attempts: None,
            max_runtime_secs: None,
        }
    }
}

/// Query parameters for the S3-source backup listing.
#[derive(serde::Deserialize, utoipa::IntoParams)]
struct ListSourceBackupsParams {
    /// When `true`, scan the S3 bucket for backups not tracked in the
    /// local database (useful after disaster-recovery from another Temps
    /// instance).  Defaults to `false` — the fast DB-only path.
    #[serde(default)]
    include_s3_scan: bool,
}

/// List all backups in an S3 source
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/s3-sources/{id}/backups",
    params(ListSourceBackupsParams),
    responses(
        (status = 200, description = "List of all backups in the source", body = SourceBackupIndexResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "S3 source not found"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn list_source_backups(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    axum::extract::Query(params): axum::extract::Query<ListSourceBackupsParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_global_backup_admin(&app_state, &auth, "list backups stored in an S3 source")?;

    let index = app_state
        .backup_service
        .list_source_backups(id, params.include_s3_scan)
        .await
        .map_err(Problem::from)?;

    let response = SourceBackupIndexResponse {
        backups: index
            .backups
            .into_iter()
            .map(|entry| SourceBackupEntry {
                id: entry.id,
                backup_id: entry.backup_id,
                name: entry.name,
                backup_type: entry.backup_type,
                created_at: entry
                    .created_at
                    .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
                    .unwrap_or_default(),
                expires_at: entry.expires_at,
                size_bytes: entry.size_bytes,
                location: entry.location,
                metadata_location: entry.metadata_location,
                engine: entry.engine,
                origin_service_name: entry.origin_service_name,
                format: entry.format,
                source: entry.source,
                state: entry.state,
            })
            .collect(),
        last_updated: index.last_updated,
        scan_errors: index.scan_errors,
    };
    Ok(Json(response))
}

/// Paginated list of backups for a specific external service.
///
/// Returned by `GET /backups/external-services/{service_id}/backups`.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct ServiceBackupListResponse {
    /// Backups belonging to this service, newest first.
    pub backups: Vec<ServiceBackupEntryResponse>,
    /// Total number of backups for this service across all pages.
    pub total: i64,
    /// Current page (1-based).
    pub page: i64,
    /// Number of items per page.
    pub page_size: i64,
}

/// A single backup entry in the per-service backup list.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct ServiceBackupEntryResponse {
    /// Row ID from the `backups` table.
    pub id: i32,
    /// UUID string assigned at backup creation time.
    pub backup_id: String,
    /// Human-friendly display name.
    pub name: String,
    /// Current state: "completed", "running", "failed".
    pub state: String,
    /// Backup variant (e.g. "full", "incremental").
    pub backup_type: String,
    /// ISO 8601 timestamp when the backup started.
    #[schema(example = "2025-01-15T14:30:00Z")]
    pub started_at: String,
    /// ISO 8601 timestamp when the backup finished, if known.
    #[schema(example = "2025-01-15T14:35:00Z")]
    pub finished_at: Option<String>,
    /// Size of the backup in bytes, if available.
    pub size_bytes: Option<i64>,
    /// Object key or `s3://` URL for the backup data.
    pub s3_location: String,
    /// Engine-reported error message, populated when `state = "failed"`.
    pub error_message: Option<String>,
    /// Compression algorithm used (e.g. "gzip").
    pub compression_type: String,
    /// FK to `s3_sources.id`.
    pub s3_source_id: i32,
    /// Human-readable name of the S3 source.
    pub s3_source_name: String,
    /// Row ID from `external_service_backups`.
    pub external_service_backup_id: i32,
}

impl From<crate::services::ServiceBackupEntry> for ServiceBackupEntryResponse {
    fn from(e: crate::services::ServiceBackupEntry) -> Self {
        Self {
            id: e.id,
            backup_id: e.backup_id,
            name: e.name,
            state: e.state,
            backup_type: e.backup_type,
            started_at: e.started_at.to_rfc3339(),
            finished_at: e
                .finished_at
                .map(|dt: chrono::DateTime<chrono::Utc>| dt.to_rfc3339()),
            size_bytes: e.size_bytes,
            s3_location: e.s3_location,
            error_message: e.error_message,
            compression_type: e.compression_type,
            s3_source_id: e.s3_source_id,
            s3_source_name: e.s3_source_name,
            external_service_backup_id: e.external_service_backup_id,
        }
    }
}

/// Query parameters for the per-service backup listing.
#[derive(serde::Deserialize, utoipa::IntoParams)]
struct ListExternalServiceBackupsParams {
    /// Page number (1-based). Defaults to 1.
    #[serde(default = "default_page")]
    page: i64,
    /// Items per page. Defaults to 20, max 100.
    #[serde(default = "default_page_size")]
    page_size: i64,
}

fn default_page() -> i64 {
    1
}

fn default_page_size() -> i64 {
    20
}

/// The `(page, page_size)` the per-service backup list serves, which is also
/// what its body reports: the page within `1..=MAX_PAGE`, the size within
/// `1..=100`. The service applies the same bounds, so the echo never claims a
/// size (0, negative or 10 000) that was not used.
fn clamp_service_backup_page(page: i64, page_size: i64) -> (i64, i64) {
    (
        page.clamp(1, temps_core::config::MAX_PAGE as i64),
        page_size.clamp(1, 100),
    )
}

/// List all backups for a specific external service (DB-only, no S3 scan).
///
/// Returns a paginated list of backups that belong to this service.
/// Completes in <100 ms regardless of S3 endpoint latency because it
/// never touches S3.
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/external-services/{service_id}/backups",
    params(
        ("service_id" = i32, Path, description = "External service ID"),
        ListExternalServiceBackupsParams
    ),
    responses(
        (status = 200, description = "Paginated list of backups for this service", body = ServiceBackupListResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn list_external_service_backups(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(service_id): Path<i32>,
    axum::extract::Query(params): axum::extract::Query<ListExternalServiceBackupsParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_service_access(
        &app_state,
        &auth,
        service_id,
        Permission::BackupsRead,
        "external service",
        "backup",
    )
    .await?;

    let (page, page_size) = clamp_service_backup_page(params.page, params.page_size);
    let (entries, total) = app_state
        .backup_service
        .list_external_service_backups(service_id, page, page_size)
        .await
        .map_err(Problem::from)?;

    let response = ServiceBackupListResponse {
        backups: entries.into_iter().map(Into::into).collect(),
        total,
        page,
        page_size,
    };

    Ok(Json(response))
}

/// List the external services attached to a backup schedule.
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/schedules/{id}/services",
    params(("id" = i32, Path, description = "Schedule ID")),
    responses(
        (status = 200, description = "Services attached to this schedule", body = Vec<ExternalServiceSummary>),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Schedule not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn list_schedule_services(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_schedule_access(
        &app_state,
        &auth,
        id,
        Permission::BackupsRead,
        "list services for",
    )
    .await?;
    let services = app_state
        .backup_service
        .list_services_for_schedule(id)
        .await
        .map_err(Problem::from)?;

    let body: Vec<ExternalServiceSummary> = services.into_iter().map(Into::into).collect();
    Ok(Json(body))
}

/// Attach one or more external services to a backup schedule. Idempotent —
/// services that are already attached are silently skipped (`ON CONFLICT
/// DO NOTHING`). Returns the count of newly inserted rows + the total
/// membership after the operation.
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/schedules/{id}/services",
    params(("id" = i32, Path, description = "Schedule ID")),
    request_body = AttachScheduleServicesRequest,
    responses(
        (status = 200, description = "Services attached", body = AttachScheduleServicesResponse),
        (status = 400, description = "Validation error", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Schedule not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn attach_schedule_services(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
    Json(request): Json<AttachScheduleServicesRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsCreate);
    require_schedule_attach_access(
        &app_state,
        &auth,
        id,
        &request.service_ids,
        Permission::BackupsCreate,
    )
    .await?;
    require_admin_for_instance_wide_schedule(&app_state, &auth, id, "attach services to").await?;

    let inserted = app_state
        .backup_service
        .attach_services_to_schedule(id, &request.service_ids)
        .await
        .map_err(Problem::from)?;

    // Fetch the post-attach membership for the response so the UI doesn't
    // have to issue a follow-up GET.
    let total_attached = app_state
        .backup_service
        .list_services_for_schedule(id)
        .await
        .map_err(Problem::from)?
        .len();

    let audit = ScheduleServicesAttachedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        schedule_id: id,
        requested_service_ids: request.service_ids.clone(),
        inserted_count: inserted,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for attach_schedule_services: {}",
            e
        );
    }

    Ok(Json(AttachScheduleServicesResponse {
        inserted,
        total_attached,
    }))
}

/// Detach a single external service from a backup schedule. Returns `204` when
/// the service was detached, `404` when it wasn't attached to the schedule, and
/// `400` when it is the last database of a schedule that does not include the
/// control plane (the schedule would back up nothing).
#[utoipa::path(
    tag = "Backups",
    delete,
    path = "/backups/schedules/{id}/services/{service_id}",
    params(
        ("id" = i32, Path, description = "Schedule ID"),
        ("service_id" = i32, Path, description = "External service ID"),
    ),
    responses(
        (status = 204, description = "Service detached"),
        (status = 400, description = "Detaching would leave the schedule with nothing to back up", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "The service is not attached to this schedule", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn detach_schedule_service(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((id, service_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsDelete);
    require_schedule_access(
        &app_state,
        &auth,
        id,
        Permission::BackupsDelete,
        "detach services from",
    )
    .await?;
    require_admin_for_instance_wide_schedule(&app_state, &auth, id, "detach services from").await?;
    require_service_access(
        &app_state,
        &auth,
        service_id,
        Permission::BackupsDelete,
        "external service",
        "backup",
    )
    .await?;

    let removed = app_state
        .backup_service
        .detach_service_from_schedule(id, service_id)
        .await
        .map_err(Problem::from)?;
    // Nothing changed, so there is nothing to report as done or to audit.
    if !removed {
        return Err(temps_core::error_builder::not_found()
            .title("Service Not Attached")
            .detail(format!(
                "External service {service_id} is not attached to backup schedule {id}"
            ))
            .build());
    }

    let audit = ScheduleServiceDetachedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        schedule_id: id,
        service_id,
        removed,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for detach_schedule_service: {}",
            e
        );
    }

    Ok(StatusCode::NO_CONTENT)
}

/// List the schedules that target a specific external service. Useful for
/// the service detail page ("which schedules back this DB up?").
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/external-services/{service_id}/schedules",
    params(("service_id" = i32, Path, description = "External service ID")),
    responses(
        (status = 200, description = "Schedules backing up this service", body = Vec<BackupScheduleResponse>),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Service not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn list_service_schedules(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(service_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_service_access(
        &app_state,
        &auth,
        service_id,
        Permission::BackupsRead,
        "external service",
        "backup",
    )
    .await?;
    let schedules = app_state
        .backup_service
        .list_schedules_for_service(service_id)
        .await
        .map_err(Problem::from)?;
    let schedules = filter_accessible_schedules(
        &app_state,
        &auth,
        schedules,
        Permission::BackupsRead,
        "list schedules",
    )
    .await?;
    let body: Vec<BackupScheduleResponse> = schedules.into_iter().map(Into::into).collect();
    Ok(Json(body))
}

pub fn configure_routes() -> Router<Arc<BackupAppState>> {
    Router::new()
        .route(
            "/backups/s3-sources",
            get(list_s3_sources).post(create_s3_source),
        )
        .route(
            "/backups/s3-sources/{id}",
            get(get_s3_source)
                .patch(update_s3_source)
                .delete(delete_s3_source),
        )
        .route(
            "/backups/s3-sources/{id}/set-default",
            post(set_default_s3_source),
        )
        .route(
            "/backups/s3-sources/{id}/test",
            post(test_s3_source_connection),
        )
        .route("/backups/s3-sources/test", post(test_s3_connection_preview))
        .route("/backups/s3-sources/{id}/run", post(run_backup_for_source))
        .route(
            "/backups/schedules",
            get(list_backup_schedules).post(create_backup_schedule),
        )
        .route(
            "/backups/schedules/{id}",
            get(get_backup_schedule)
                .patch(update_backup_schedule)
                .delete(delete_backup_schedule),
        )
        .route(
            "/backups/schedules/{id}/backups",
            get(list_backups_for_schedule),
        )
        .route("/backups/schedules/{id}/runs", get(list_schedule_runs))
        .route("/backups/schedules/{id}/run", post(run_schedule_now))
        .route(
            "/backups/schedules/{id}/services",
            get(list_schedule_services).post(attach_schedule_services),
        )
        .route(
            "/backups/schedules/{id}/services/{service_id}",
            axum::routing::delete(detach_schedule_service),
        )
        .route(
            "/backups/external-services/{service_id}/schedules",
            get(list_service_schedules),
        )
        .route(
            "/backups/schedule-runs/{id}/jobs",
            get(list_schedule_run_jobs),
        )
        .route(
            "/backups/schedule-runs/{id}/cancel",
            post(cancel_schedule_run),
        )
        .route("/backups/{id}/cancel", post(cancel_backup))
        .route("/backups/s3-sources/{id}/backups", get(list_source_backups))
        .route(
            "/backups/external-services/{id}/backups",
            get(list_external_service_backups),
        )
        .route("/backups/cleanup", post(cleanup_expired_backups))
        .route("/backups/{id}", get(get_backup).delete(delete_backup))
        .route("/backups/{id}/children", get(list_backup_children))
        .route(
            "/backups/schedules/{id}/disable",
            patch(disable_backup_schedule),
        )
        .route(
            "/backups/schedules/{id}/enable",
            patch(enable_backup_schedule),
        )
        .route(
            "/backups/external-services/{id}/run-preflight",
            get(external_service_backup_preflight),
        )
        .route(
            "/backups/external-services/{id}/run",
            post(run_external_service_backup),
        )
        .route(
            "/backups/external-services/{id}/capability",
            get(get_external_service_backup_capability),
        )
        .route("/backups/alerts", get(list_backup_alerts))
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ExternalServiceBackupCapabilityResponse {
    /// Whether this running service can produce the physical WAL-G repository
    /// required by Temps Cloud. Logical dump fallback is intentionally not
    /// considered compatible.
    pub cloud_backup_compatible: bool,
    /// False when Docker or the target container was unavailable, meaning the
    /// endpoint intentionally did not guess whether required tools exist.
    pub verified: bool,
    pub wal_g_installed: bool,
    pub engine: String,
    /// Concrete artifact Cloud would mirror, such as `walg_repository`,
    /// `redis_walg_stream`, or `object_set`.
    pub artifact: String,
    pub reason: Option<String>,
    pub remediation: Option<String>,
    pub recommended_image: Option<String>,
}

impl From<ExternalServiceBackupCapability> for ExternalServiceBackupCapabilityResponse {
    fn from(capability: ExternalServiceBackupCapability) -> Self {
        Self {
            cloud_backup_compatible: capability.cloud_backup_compatible,
            verified: capability.verified,
            wal_g_installed: capability.wal_g_installed,
            engine: capability.engine,
            artifact: capability.artifact,
            reason: capability.reason,
            remediation: capability.remediation,
            recommended_image: capability.recommended_image,
        }
    }
}

/// Report whether an existing service can produce a Cloud-restorable backup.
///
/// This probes the running container instead of trusting its configured image
/// name: operators can build their own WAL-G image, and an image label alone
/// cannot prove that the binary is actually executable.
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/external-services/{id}/capability",
    responses(
        (status = 200, description = "Cloud backup compatibility", body = ExternalServiceBackupCapabilityResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 404, description = "External service not found", body = ProblemDetails),
        (status = 500, description = "Capability could not be loaded", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn get_external_service_backup_capability(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_service_access(
        &app_state,
        &auth,
        id,
        Permission::BackupsRead,
        "external service",
        "backup",
    )
    .await?;
    let capability = app_state
        .backup_service
        .get_external_service_backup_capability(id)
        .await?;
    Ok(Json(ExternalServiceBackupCapabilityResponse::from(
        capability,
    )))
}

/// List all S3 sources
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/s3-sources",
    responses(
        (status = 200, description = "List of S3 sources", body = Vec<S3SourceResponse>),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn list_s3_sources(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_global_backup_admin(&app_state, &auth, "list S3 backup sources")?;
    let sources = app_state
        .backup_service
        .list_s3_sources()
        .await
        .map_err(Problem::from)?;

    let responses: Vec<S3SourceResponse> = sources.into_iter().map(Into::into).collect();
    Ok(Json(responses))
}

/// Create a new S3 source
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/s3-sources",
    request_body = CreateS3SourceRequest,
    responses(
        (status = 201, description = "S3 source created", body = S3SourceResponse),
        (status = 400, description = "Invalid request", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 409, description = "Another request changed the default source at the same time; nothing was saved, retry", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn create_s3_source(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateS3SourceRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsCreate);
    require_global_backup_admin(&app_state, &auth, "create an S3 backup source")?;
    let source = app_state
        .backup_service
        .create_s3_source(request.clone())
        .await
        .map_err(Problem::from)?;

    // Create audit log
    let audit = S3SourceCreatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        source_id: source.id,
        name: source.name.clone(),
        bucket_name: source.bucket_name.clone(),
        worker_credentials: source.worker_credentials.clone(),
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok((StatusCode::CREATED, Json(S3SourceResponse::from(source))))
}

/// Get an S3 source by ID
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/s3-sources/{id}",
    responses(
        (status = 200, description = "S3 source details", body = S3SourceResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "S3 source not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_s3_source(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_global_backup_admin(&app_state, &auth, "read an S3 backup source")?;
    let source = app_state.backup_service.get_s3_source(id).await?;

    Ok(Json(S3SourceResponse::from(source)))
}

/// Update an S3 source
#[utoipa::path(
    tag = "Backups",
    patch,
    path = "/backups/s3-sources/{id}",
    request_body = UpdateS3SourceRequest,
    responses(
        (status = 200, description = "S3 source updated", body = S3SourceResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "S3 source not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn update_s3_source(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateS3SourceRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsWrite);
    require_global_backup_admin(&app_state, &auth, "update an S3 backup source")?;
    let source = app_state
        .backup_service
        .update_s3_source(id, request.clone())
        .await
        .map_err(Problem::from)?;

    let updated_fields = s3_source_updated_fields(&request);

    let audit = S3SourceUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        source_id: source.id,
        name: source.name.clone(),
        bucket_name: source.bucket_name.clone(),
        updated_fields,
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(Json(S3SourceResponse::from(source)))
}

/// What an S3 source update changed, for its audit entry. Credentials are
/// only ever "updated"; the worker credentials policy is recorded with its
/// new value, since allowing full credentials is the change to audit.
fn s3_source_updated_fields(request: &UpdateS3SourceRequest) -> HashMap<String, String> {
    let mut updated_fields = HashMap::new();
    if request.name.is_some() {
        updated_fields.insert("name".to_string(), "updated".to_string());
    }
    if request.bucket_name.is_some() {
        updated_fields.insert("bucket_name".to_string(), "updated".to_string());
    }
    if request.bucket_path.is_some() {
        updated_fields.insert("bucket_path".to_string(), "updated".to_string());
    }
    // A masked (`***`) or empty credential is sent back unchanged by edit
    // forms and is not stored; see `BackupService::update_s3_source`.
    let credential_changed =
        |value: Option<&str>| value.is_some_and(|v| !v.is_empty() && v != "***");
    if credential_changed(request.access_key_id.as_ref().map(SecretString::expose)) {
        updated_fields.insert("access_key_id".to_string(), "updated".to_string());
    }
    if credential_changed(request.secret_key.as_ref().map(SecretString::expose)) {
        updated_fields.insert("secret_key".to_string(), "updated".to_string());
    }
    if request.region.is_some() {
        updated_fields.insert("region".to_string(), "updated".to_string());
    }

    if let Some(policy) = request.worker_credentials {
        updated_fields.insert(
            "worker_credentials".to_string(),
            policy.as_column().to_string(),
        );
    }
    updated_fields
}

/// Delete an S3 source
#[utoipa::path(
    tag = "Backups",
    delete,
    path = "/backups/s3-sources/{id}",
    description = "Delete an S3 source. A source still referenced by a backup schedule or by backup records is refused with 400 (delete those first). Deleting the default source while others exist makes the oldest remaining source the default, in the same transaction; the change is recorded in the audit log.",
    responses(
        (status = 204, description = "S3 source deleted"),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "S3 source not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn delete_s3_source(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsDelete);
    require_global_backup_admin(&app_state, &auth, "delete an S3 backup source")?;
    // Get source details before deletion for audit log
    let source = app_state.backup_service.get_s3_source(id).await?;

    let deletion = app_state.backup_service.delete_s3_source(id).await?;

    let audit = S3SourceDeletedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        source_id: source.id,
        name: source.name,
        bucket_name: source.bucket_name,
        promoted_default_source_id: deletion.promoted_default.as_ref().map(|next| next.id),
        promoted_default_source_name: deletion.promoted_default.map(|next| next.name),
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Mark an S3 source as the default. All new backups/schedules/services that do not
/// explicitly reference a source will use the default. Returns the updated source.
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/s3-sources/{id}/set-default",
    responses(
        (status = 200, description = "S3 source marked as default", body = S3SourceResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "S3 source not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn set_default_s3_source(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsWrite);
    require_global_backup_admin(&app_state, &auth, "change the default S3 backup source")?;

    let context = audit_context(&auth, &metadata);
    let operation = format!("make S3 source {id} the default");
    let source = run_to_completion(operation, async move {
        let change = app_state
            .backup_service
            .set_default_s3_source(id)
            .await
            .map_err(Problem::from)?;
        // Choosing the source that already is the default changes nothing.
        if change.previous.as_ref().map(|previous| previous.id) != Some(change.source.id) {
            let audit = S3SourceDefaultChangedAudit {
                context,
                source_id: change.source.id,
                name: change.source.name.clone(),
                bucket_name: change.source.bucket_name.clone(),
                previous_source_id: change.previous.as_ref().map(|previous| previous.id),
                previous_source_name: change.previous.map(|previous| previous.name),
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!(source_id = id, error = %e, "Failed to create audit log for a new default S3 source");
            }
        }
        Ok(change.source)
    })
    .await?;

    Ok(Json(S3SourceResponse::from(source)))
}

/// Test connectivity to an existing S3 source using its stored credentials.
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/s3-sources/{id}/test",
    params(
        ("id" = i32, Path, description = "S3 source ID"),
        TestS3SourceQuery
    ),
    responses(
        (status = 200, description = "Connection test result", body = S3ConnectionTestResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions, or the service's worker node denies the check in its host policy (code host_policy_denied)", body = ProblemDetails),
        (status = 400, description = "The service cannot be checked from (not PostgreSQL, a cluster, or local workloads are disabled)", body = ProblemDetails),
        (status = 404, description = "S3 source or service not found", body = ProblemDetails),
        (status = 409, description = "The agent of the service's worker node is too old for the check from the container (error_code NODE_AGENT_UPDATE_REQUIRED), or the container cannot resolve the cluster's addresses and must be recreated: the check from the container did not run", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn test_s3_source_connection(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    Query(query): Query<TestS3SourceQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_global_backup_admin(&app_state, &auth, "test an S3 backup source")?;

    if let Some(service_id) = query.service_id {
        let report = app_state
            .backup_service
            .test_s3_source_connection_from_service(id, service_id)
            .await
            .map_err(Problem::from)?;
        return Ok(Json(S3ConnectionTestResponse {
            ok: report.ok,
            message: report.message,
            checked_from: S3ConnectionCheckOrigin::ServiceContainer,
            service_endpoint: report.service_endpoint,
        }));
    }

    match app_state.backup_service.test_s3_source_connection(id).await {
        Ok(()) => Ok(Json(S3ConnectionTestResponse {
            ok: true,
            message: CONTROL_PLANE_ONLY_SUCCESS.to_string(),
            checked_from: S3ConnectionCheckOrigin::ControlPlane,
            service_endpoint: None,
        })),
        Err(BackupError::NotFound { .. }) => Err(Problem::from(BackupError::NotFound {
            resource: "S3Source".to_string(),
            detail: format!("S3 source {} not found", id),
        })),
        Err(e) => Ok(Json(S3ConnectionTestResponse {
            ok: false,
            message: e.to_string(),
            checked_from: S3ConnectionCheckOrigin::ControlPlane,
            service_endpoint: None,
        })),
    }
}

/// What a passed test without `service_id` proves, and what it does not.
const CONTROL_PLANE_ONLY_SUCCESS: &str =
    "Connection successful from the control plane, where MongoDB, Redis and MariaDB backups \
     upload from. PostgreSQL backups upload from inside the database's container, on its \
     node, which this does not check: test again with that PostgreSQL service's ID to check \
     from there";

/// Test S3 connectivity against a prospective source configuration (before creating it).
/// The credentials are NOT persisted. Useful for validating the form in the UI.
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/s3-sources/test",
    request_body = CreateS3SourceRequest,
    responses(
        (status = 200, description = "Connection test result", body = S3ConnectionTestResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 400, description = "Invalid request", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn test_s3_connection_preview(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Json(request): Json<CreateS3SourceRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsCreate);
    require_global_backup_admin(&app_state, &auth, "test prospective S3 backup credentials")?;

    match app_state
        .backup_service
        .test_s3_connection_from_request(&request)
        .await
    {
        Ok(()) => Ok(Json(S3ConnectionTestResponse {
            ok: true,
            message: "Credentials valid and bucket reachable from the control plane".to_string(),
            checked_from: S3ConnectionCheckOrigin::ControlPlane,
            service_endpoint: None,
        })),
        Err(BackupError::Validation(msg)) => Err(Problem::from(BackupError::Validation(msg))),
        Err(e) => Ok(Json(S3ConnectionTestResponse {
            ok: false,
            message: e.to_string(),
            checked_from: S3ConnectionCheckOrigin::ControlPlane,
            service_endpoint: None,
        })),
    }
}

/// List all backup schedules
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/schedules",
    responses(
        (status = 200, description = "List of backup schedules", body = Vec<BackupScheduleResponse>),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn list_backup_schedules(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    let schedules = app_state.backup_service.list_backup_schedules().await?;
    let schedules = filter_accessible_schedules(
        &app_state,
        &auth,
        schedules,
        Permission::BackupsRead,
        "list schedules",
    )
    .await?;

    let responses: Vec<BackupScheduleResponse> = schedules.into_iter().map(Into::into).collect();
    Ok(Json(responses))
}

/// The `backup_type` a new schedule accepts: only `full`. The field stays a
/// string in Rust, so another value reaches the service and is refused with a
/// 400 that says why rather than a generic deserialization error. Responses
/// keep an open string: a schedule stored with another label before this
/// rule still loads.
fn schedule_backup_type_schema() -> utoipa::openapi::schema::Schema {
    use utoipa::openapi::schema::{ObjectBuilder, Schema, Type};

    Schema::Object(
        ObjectBuilder::new()
            .schema_type(Type::String)
            .enum_values(Some([crate::services::SCHEDULE_BACKUP_TYPE]))
            .description(Some(
                "Always `full`: every scheduled run takes a full backup of each target.",
            ))
            .build(),
    )
}

/// Create a new backup schedule
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/schedules",
    request_body = CreateBackupScheduleRequest,
    responses(
        (status = 201, description = "Backup schedule created", body = BackupScheduleResponse),
        (status = 400, description = "Invalid schedule: a backup_type other than full, a blank name, an invalid cron expression, a retention period out of range, or no targets", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn create_backup_schedule(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateBackupScheduleRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsCreate);
    // Both flags default to true, so an omitted field is an instance-wide
    // schedule. That needs an instance administrator even on a plain OSS
    // install, where the guard below fails open (NV1).
    if request.target_all_services.unwrap_or(true) || request.include_control_plane.unwrap_or(true)
    {
        require_instance_wide_schedule_admin(
            &auth,
            &format!("backup schedule '{}'", request.name),
            "create",
        )?;
    }
    // A schedule cannot have project ownership until services are attached
    // after creation, so every new schedule is initially global or ownerless
    // under project-aware authorization.
    require_global_backup_admin(
        &app_state,
        &auth,
        "create an initially ownerless backup schedule",
    )?;

    let context = audit_context(&auth, &metadata);
    let authority = schedule_authority(&auth);
    let schedule = run_to_completion("create a backup schedule", async move {
        let mut service_ids = request.service_ids.clone();
        service_ids.sort_unstable();
        service_ids.dedup();
        let schedule = app_state
            .backup_service
            .create_backup_schedule(request, authority)
            .await
            .map_err(|e| {
                error!("Failed to create backup schedule: {}", e);
                Problem::from(e)
            })?;
        app_state.telemetry.report(
            temps_core::telemetry::TelemetryEvent::new(
                temps_core::telemetry::TelemetryEventKind::BackupConfigured,
            )
            .with("backup_type", schedule.backup_type.clone())
            .with("enabled", schedule.enabled)
            .with("target_all_services", schedule.target_all_services)
            .with("include_control_plane", schedule.include_control_plane)
            .with("retention_period_days", schedule.retention_period)
            .with("has_custom_timeout", schedule.max_runtime_secs.is_some())
            .with("has_schedule", true),
        );
        let audit = BackupScheduleCreatedAudit {
            context,
            schedule: BackupScheduleSummary::from(&schedule),
            service_ids,
        };
        if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
            error!(schedule_id = schedule.id, error = %e, "Failed to create audit log for a new backup schedule");
        }
        Ok(schedule)
    })
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(BackupScheduleResponse::from(schedule)),
    ))
}

/// Get a backup schedule by ID
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/schedules/{id}",
    responses(
        (status = 200, description = "Backup schedule details", body = BackupScheduleResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Backup schedule not found"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_backup_schedule(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_schedule_access(&app_state, &auth, id, Permission::BackupsRead, "read").await?;
    let schedule = app_state.backup_service.get_backup_schedule(id).await?;
    Ok(Json(BackupScheduleResponse::from(schedule)))
}

/// Delete a backup schedule
#[utoipa::path(
    tag = "Backups",
    delete,
    path = "/backups/schedules/{id}",
    responses(
        (status = 204, description = "Backup schedule deleted"),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Backup schedule not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn delete_backup_schedule(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, temps_core::problemdetails::Problem> {
    permission_guard!(auth, BackupsDelete);
    require_schedule_access(&app_state, &auth, id, Permission::BackupsDelete, "delete").await?;
    require_admin_for_instance_wide_schedule(&app_state, &auth, id, "delete").await?;
    let context = audit_context(&auth, &metadata);
    let authority = schedule_authority(&auth);
    run_to_completion(format!("delete backup schedule {id}"), async move {
        let schedule = app_state
            .backup_service
            .delete_backup_schedule(id, authority)
            .await?;
        let audit = BackupScheduleDeletedAudit {
            context,
            schedule: BackupScheduleSummary::from(&schedule),
        };
        if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
            error!(schedule_id = id, error = %e, "Failed to create audit log for a deleted backup schedule");
        }
        Ok(())
    })
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

/// List backups for a schedule
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/schedules/{id}/backups",
    params(
        ("id" = i32, Path, description = "Backup schedule ID"),
        temps_core::PageQuery
    ),
    responses(
        (status = 200, description = "One page of the schedule's backups, newest first", body = BackupList),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Backup schedule not found"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn list_backups_for_schedule(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    axum::extract::Query(page): axum::extract::Query<temps_core::PageQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_schedule_access(
        &app_state,
        &auth,
        id,
        Permission::BackupsRead,
        "list backups for",
    )
    .await?;
    let history_scope = app_state
        .backup_service
        .backup_history_access_scope_for_schedule(id)
        .await?;
    require_backup_collection_scope_access(
        &app_state,
        &auth,
        &history_scope,
        Permission::BackupsRead,
        "list historical backups for this schedule",
    )
    .await?;
    let (backups, total) = app_state
        .backup_service
        .list_backups_for_schedule(id, page)
        .await?;
    let responses: Vec<BackupResponse> = backups.into_iter().map(Into::into).collect();
    Ok(Json(BackupList::new(responses, total, page)))
}

/// Query parameters for `GET /api/backups/schedules/{id}/runs`.
#[derive(serde::Deserialize, utoipa::IntoParams)]
struct ListScheduleRunsParams {
    /// Page number (1-based, defaults to 1, clamped to 1 if < 1).
    #[serde(default = "default_page")]
    page: i64,
    /// Items per page (defaults to 20, clamped to 100 if > 100).
    #[serde(default = "default_page_size")]
    page_size: i64,
}

/// Query parameters for `GET /api/backups/schedule-runs/{id}/jobs`.
#[derive(serde::Deserialize, utoipa::IntoParams)]
struct ListScheduleRunJobsParams {
    /// Page number (1-based, defaults to 1).
    #[serde(default = "default_page")]
    page: i64,
    /// Items per page (defaults to 50, clamped to 200 if > 200).
    #[serde(default = "default_run_job_page_size")]
    page_size: i64,
}

fn default_run_job_page_size() -> i64 {
    50
}

/// Paginated run history for a backup schedule (one row per scheduler tick).
///
/// Returns one [`ScheduleRunSummary`] per scheduler tick, with child backup
/// counts aggregated in a single SQL round-trip. Legacy `backups` rows (pre-
/// fan-out) are surfaced as synthetic single-job runs so history does not
/// disappear. Ordered by `started_at DESC` (newest first).
///
/// Use `GET /backups/schedule-runs/{run_id}/jobs` to drill into a single run.
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/schedules/{id}/runs",
    params(ListScheduleRunsParams),
    responses(
        (status = 200, description = "Paginated run history for the schedule", body = ScheduleRunSummaryList),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Schedule not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn list_schedule_runs(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    axum::extract::Query(params): axum::extract::Query<ListScheduleRunsParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_schedule_access(
        &app_state,
        &auth,
        id,
        Permission::BackupsRead,
        "list run history for",
    )
    .await?;

    let history_scope = app_state
        .backup_service
        .backup_history_access_scope_for_schedule(id)
        .await?;
    require_backup_collection_scope_access(
        &app_state,
        &auth,
        &history_scope,
        Permission::BackupsRead,
        "list historical runs for this schedule",
    )
    .await?;

    let result = app_state
        .backup_service
        .list_schedule_runs(id, params.page, params.page_size)
        .await
        .map_err(Problem::from)?;

    Ok(Json(result))
}

/// List the individual backup jobs for a single scheduler run.
///
/// Returns each child `backups` row joined with its external service name and
/// the most-recent `backup_jobs` engine key. Used by the schedule detail
/// accordion to show per-job detail on row expand.
///
/// `page_size` defaults to 50 and is capped at 200.
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/schedule-runs/{id}/jobs",
    params(ListScheduleRunJobsParams),
    responses(
        (status = 200, description = "Jobs for this scheduler run", body = Vec<ScheduleRunJobEntry>),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn list_schedule_run_jobs(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i64>,
    axum::extract::Query(params): axum::extract::Query<ListScheduleRunJobsParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    let schedule_id = app_state.backup_service.schedule_id_for_run(id).await?;
    require_schedule_access(
        &app_state,
        &auth,
        schedule_id,
        Permission::BackupsRead,
        "list run jobs for",
    )
    .await?;

    let run_backups = app_state
        .backup_service
        .backups_with_access_scopes_for_schedule_run(id)
        .await?;
    require_backup_collection_access(
        &app_state,
        &auth,
        &run_backups,
        Permission::BackupsRead,
        "list historical jobs for this schedule run",
    )
    .await?;

    let (jobs, _total) = app_state
        .backup_service
        .list_schedule_run_jobs(id, params.page, params.page_size)
        .await
        .map_err(Problem::from)?;

    Ok(Json(jobs))
}

/// Immediately fan-out a run for the given schedule (Run Now).
///
/// Creates one `schedule_runs` row, one control-plane backup job, and one
/// backup job per supported external service — all in a single transaction.
/// Returns `202 Accepted` with a [`ScheduleRunResponse`] containing the new
/// `schedule_run_id` and the list of enqueued jobs. Returns `409 Conflict` if
/// a run for this schedule is already in flight or if the schedule is disabled.
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/schedules/{id}/run",
    responses(
        (status = 202, description = "Fan-out run enqueued for async execution", body = ScheduleRunResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Schedule not found", body = ProblemDetails),
        (status = 409, description = "Run already in flight or schedule disabled", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn run_schedule_now(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsCreate);
    require_schedule_access(&app_state, &auth, id, Permission::BackupsCreate, "run").await?;
    require_admin_for_instance_wide_schedule(&app_state, &auth, id, "run").await?;

    let response = app_state
        .backup_service
        .run_schedule_now(id, Some(auth.user_id()))
        .await
        .map_err(Problem::from)?;

    // Audit the trigger. Use the first enqueued job's ids as representative
    // (the control-plane job is always first in the vec).
    let representative_backup_id = response.jobs.first().map(|j| j.backup_id).unwrap_or(0);
    let representative_job_id = response.jobs.first().map(|j| j.job_id).unwrap_or(0);

    let audit = ScheduleRunNowAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        schedule_id: id,
        // The schedule name is not returned in the fan-out response. Use the
        // run id as a unique identifier for the audit log.
        schedule_name: format!("run-{}", response.schedule_run_id),
        backup_id: representative_backup_id,
        job_id: representative_job_id,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log for run_schedule_now: {}", e);
    }

    tracing::info!(
        schedule_id = id,
        schedule_run_id = response.schedule_run_id,
        job_count = response.jobs.len(),
        "run_schedule_now: fan-out run enqueued",
    );

    Ok((StatusCode::ACCEPTED, Json(response)).into_response())
}

/// Response body for cancel endpoints.
#[derive(Serialize, ToSchema)]
pub struct CancelBackupResponse {
    /// Number of rows that were actually flipped to `failed`. `0` is a valid
    /// success and means the backup was already terminal — the call is
    /// idempotent.
    pub cancelled: u64,
}

/// Cancel a single in-flight backup.
///
/// Flips the parent `backups` row + its latest `backup_jobs` row to
/// `failed` with reason `"cancelled by user <uid>"`. The in-process
/// `CancellationToken` is observed on the next heartbeat tick (≤5s), so the
/// engine exits cleanly and rollback reaps the sidecar. Idempotent: cancelling
/// an already-terminal backup is a 200 with `cancelled = 0`.
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/{id}/cancel",
    responses(
        (status = 200, description = "Cancel processed (idempotent)", body = CancelBackupResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Backup not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn cancel_backup(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsDelete);
    let scoped_backup = app_state
        .backup_service
        .backup_with_access_scope_by_id(id)
        .await?;
    require_backup_access(
        &app_state,
        &auth,
        &scoped_backup.access_scope,
        Permission::BackupsDelete,
        "cancel this backup",
    )
    .await?;

    let context = audit_context(&auth, &metadata);
    // Read before anything changes, for the record of a run that is closed. A
    // run deleted with its schedule leaves its backups: they can be cancelled,
    // and there is no run left to close. A failed read must not keep the backup
    // running, so it only costs the record the schedule.
    let schedule_run = match scoped_backup.backup.schedule_run_id {
        Some(run_id) => match app_state.backup_service.schedule_id_for_run(run_id).await {
            Ok(schedule_id) => Some((run_id, Some(schedule_id))),
            Err(BackupError::NotFound { .. }) => None,
            Err(error) => {
                error!(backup_id = id, schedule_run_id = run_id, error = %error, "Failed to read the schedule of a backup that is being cancelled");
                Some((run_id, None))
            }
        },
        None => None,
    };
    let cancelled = run_to_completion(format!("cancel backup {id}"), async move {
        let user_id = context.user_id;
        let BackupCancellation {
            cancelled,
            run_closed,
            failure,
        } = app_state
            .backup_service
            .cancel_backup(id, Some(user_id))
            .await
            .map_err(Problem::from)?;

        tracing::info!(
            backup_id = id,
            cancelled,
            user_id,
            "cancel_backup: completed",
        );
        // Cancelling a backup that had already ended changes nothing, unless
        // its run was left open: that is then closed.
        if cancelled > 0 {
            let audit = BackupCancelledAudit {
                context,
                backup_id: id,
                schedule_run_id: schedule_run.map(|(run_id, _)| run_id),
                run_closed,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!(backup_id = id, error = %e, "Failed to create audit log for a cancelled backup");
            }
        } else if let Some((schedule_run_id, schedule_id)) = schedule_run.filter(|_| run_closed) {
            record_cancelled_schedule_run(
                &app_state,
                BackupScheduleRunCancelledAudit {
                    context,
                    schedule_id,
                    schedule_run_id,
                    cancelled_backups: 0,
                    run_closed,
                },
            )
            .await;
        }
        // Recorded first: what was cancelled stays cancelled.
        match failure {
            Some(error) => Err(Problem::from(error)),
            None => Ok(cancelled),
        }
    })
    .await?;

    Ok((StatusCode::OK, Json(CancelBackupResponse { cancelled })).into_response())
}

async fn record_cancelled_schedule_run(
    app_state: &BackupAppState,
    audit: BackupScheduleRunCancelledAudit,
) {
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!(schedule_run_id = audit.schedule_run_id, error = %e, "Failed to create audit log for a cancelled backup schedule run");
    }
}

/// Cancel every non-terminal child backup belonging to a schedule run.
///
/// Loops over `state IN ('pending','running')` children and flips each via
/// the same path as the per-backup cancel endpoint. The parent
/// `schedule_runs.finished_at` is stamped automatically once no live
/// children remain. Idempotent: cancelling a run with no live children is
/// a 200 with `cancelled = 0`.
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/schedule-runs/{id}/cancel",
    responses(
        (status = 200, description = "Cancel processed (idempotent)", body = CancelBackupResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Schedule run not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn cancel_schedule_run(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsDelete);
    let schedule_id = app_state.backup_service.schedule_id_for_run(id).await?;
    require_schedule_access(
        &app_state,
        &auth,
        schedule_id,
        Permission::BackupsDelete,
        "cancel a run for",
    )
    .await?;

    let live_backups = app_state
        .backup_service
        .live_backups_with_access_scopes_for_schedule_run(id)
        .await?;
    require_backup_collection_access(
        &app_state,
        &auth,
        &live_backups,
        Permission::BackupsDelete,
        "cancel live backups in this schedule run",
    )
    .await?;

    let context = audit_context(&auth, &metadata);
    let cancelled = run_to_completion(format!("cancel backup schedule run {id}"), async move {
        let user_id = context.user_id;
        let BackupCancellation {
            cancelled,
            run_closed,
            failure,
        } = app_state
            .backup_service
            .cancel_schedule_run(id, Some(user_id))
            .await
            .map_err(Problem::from)?;

        tracing::info!(
            schedule_run_id = id,
            cancelled,
            user_id,
            "cancel_schedule_run: completed",
        );
        // Cancelling a run that had already ended changes nothing. One that
        // had not started a backup yet is closed with none to cancel.
        if cancelled > 0 || run_closed {
            record_cancelled_schedule_run(
                &app_state,
                BackupScheduleRunCancelledAudit {
                    context,
                    schedule_id: Some(schedule_id),
                    schedule_run_id: id,
                    cancelled_backups: cancelled,
                    run_closed,
                },
            )
            .await;
        }
        // Recorded first: what was cancelled stays cancelled.
        match failure {
            Some(error) => Err(Problem::from(error)),
            None => Ok(cancelled),
        }
    })
    .await?;

    Ok((StatusCode::OK, Json(CancelBackupResponse { cancelled })).into_response())
}

/// Run a backup immediately for an S3 source.
///
/// Enqueues the backup for asynchronous execution via the `BackupRunner`
/// (ADR-014). Returns `202 Accepted` immediately: a `backups` row is inserted
/// with `state='pending'` and a `backup_jobs` row is enqueued for the
/// `ControlPlaneEngine`. Poll `GET /backups/{id}` to observe
/// `pending → running → completed`.
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/s3-sources/{id}/run",
    request_body = RunBackupRequest,
    responses(
        (status = 202, description = "Backup enqueued for async execution", body = BackupResponse),
        (status = 400, description = "Invalid request", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "S3 source not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn run_backup_for_source(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<RunBackupRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsCreate);
    require_global_backup_admin(&app_state, &auth, "run a control-plane backup")?;

    // Insert the `backups` row and the `backup_jobs` row atomically: if either
    // insert fails, both are rolled back. This prevents orphan `backups` rows
    // that sit in `state='pending'` indefinitely with no job to drive them
    // (ADR-014 lifecycle bug fix).
    let trigger = BackupTriggerParams {
        engine: "control_plane".to_string(),
        params: serde_json::json!({ "s3_source_id": id }),
        max_runtime_secs: None,
    };

    let (backup, job_id) = app_state
        .backup_service
        .create_pending_backup_row(id, &request.backup_type, auth.user_id(), trigger)
        .await
        .map_err(|e| {
            error!(
                s3_source_id = id,
                error = %e,
                "run_backup_for_source: failed to create pending backup row and enqueue job",
            );
            Problem::from(e)
        })?;

    let audit = BackupRunAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        source_id: backup.id,
        source_name: backup.name.clone(),
        backup_id: backup.backup_id.clone(),
        backup_type: request.backup_type,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    tracing::info!(
        backup_id = backup.id,
        job_id,
        s3_source_id = id,
        "run_backup_for_source: job enqueued",
    );

    Ok((StatusCode::ACCEPTED, Json(BackupResponse::from(backup))).into_response())
}

/// Permanently delete one terminal backup from object storage and the database.
#[utoipa::path(
    tag = "Backups",
    delete,
    path = "/backups/{id}",
    params(("id" = String, Path, description = "Backup UUID (`backup_id`), or its integer `id` as returned by the backup lists")),
    responses(
        (status = 204, description = "Backup deleted"),
        (status = 400, description = "Backup artifact cannot be safely attributed", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Backup not found", body = ProblemDetails),
        (status = 409, description = "Backup is running, referenced, or lacks safe artifact identity", body = ProblemDetails),
        (status = 500, description = "Object storage or database error; the `failure` field says which", body = ProblemDetails),
        (status = 503, description = "Transient failure (the backup's service is restarting or being deleted, or the database is unavailable); retry after the `Retry-After` header", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn delete_backup(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(reference): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsDelete);
    // The UUID or the integer `id` the backup lists return, exactly as
    // `GET /backups/{id}` accepts. Everything below (the sensitive-action
    // binding, the audit entries, the deletion) uses the resolved UUID.
    let scoped_backup = app_state
        .backup_service
        .backup_with_access_scope_by_reference(&reference)
        .await?;
    let id = scoped_backup.backup.backup_id.clone();
    require_backup_access(
        &app_state,
        &auth,
        &scoped_backup.access_scope,
        Permission::BackupsDelete,
        "delete this backup",
    )
    .await?;
    require_sensitive_action(
        app_state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::DeleteBackup {
            backup_id: id.clone(),
        },
    )
    .await?;

    let existing = scoped_backup.backup;
    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    let attempted = BackupDeletedAudit {
        context: audit_context.clone(),
        backup_id: existing.backup_id.clone(),
        s3_source_id: existing.s3_source_id,
        s3_location: existing.s3_location.clone(),
        outcome: "attempted".to_string(),
        failure_reason: None,
        deleted_objects: 0,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&attempted).await {
        error!(error = %e, "Failed to create backup deletion attempt audit log");
        return Err(Problem::from(BackupError::Internal {
            message: format!(
                "Refusing to delete backup {} because the audit attempt could not be recorded: {}",
                id, e
            ),
        }));
    }

    let (deleted, deleted_objects) = match app_state.backup_service.delete_backup(&id).await {
        Ok(result) => result,
        Err(error) => {
            let failed = failed_deletion_audit(audit_context, existing, &error);
            if let Err(audit_error) = app_state.audit_service.create_audit_log(&failed).await {
                error!(error = %audit_error, "Failed to create backup deletion failure audit log");
            }
            return Err(Problem::from(error));
        }
    };

    let audit = BackupDeletedAudit {
        context: audit_context,
        backup_id: deleted.backup_id,
        s3_source_id: deleted.s3_source_id,
        s3_location: deleted.s3_location,
        outcome: "completed".to_string(),
        failure_reason: None,
        deleted_objects,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!(error = %e, "Failed to create backup deletion audit log");
    }

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
struct CleanupExpiredBackupsParams {
    /// Return the backups selected by retention without deleting anything.
    #[serde(default)]
    dry_run: bool,
    /// Limit cleanup to one backup schedule.
    schedule_id: Option<i32>,
}

#[derive(Debug, Default, Deserialize, ToSchema)]
struct CleanupExpiredBackupsRequest {
    /// Exact candidates returned by the dry run. Execution fails if the
    /// retention selection has changed since preview.
    expected_backup_ids: Option<Vec<String>>,
}

/// Preview or run retention using each selected schedule's configured retention days.
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/cleanup",
    params(CleanupExpiredBackupsParams),
    request_body = CleanupExpiredBackupsRequest,
    responses(
        (status = 200, description = "Retention cleanup completed", body = RetentionCleanupReport),
        (status = 400, description = "Missing or invalid preview candidate list", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Schedule or backup not found", body = ProblemDetails),
        (status = 409, description = "Cleanup preview is stale", body = ProblemDetails),
        (status = 500, description = "Cleanup could not be started", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn cleanup_expired_backups(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    axum::extract::Query(params): axum::extract::Query<CleanupExpiredBackupsParams>,
    request: Option<Json<CleanupExpiredBackupsRequest>>,
) -> Result<impl IntoResponse, Problem> {
    let required_permission = if params.dry_run {
        permission_guard!(auth, BackupsRead);
        Permission::BackupsRead
    } else {
        permission_guard!(auth, BackupsDelete);
        Permission::BackupsDelete
    };

    if let Some(schedule_id) = params.schedule_id {
        require_schedule_access(
            &app_state,
            &auth,
            schedule_id,
            required_permission,
            "clean up backups for",
        )
        .await?;
    } else {
        require_global_backup_admin(&app_state, &auth, "run global backup cleanup")?;
    }

    if params.dry_run {
        if let Some(schedule_id) = params.schedule_id {
            let candidate_scope = app_state
                .backup_service
                .retention_candidate_access_scope(schedule_id)
                .await?;
            require_backup_collection_scope_access(
                &app_state,
                &auth,
                &candidate_scope,
                Permission::BackupsRead,
                "preview retention candidates for this schedule",
            )
            .await?;
        }
        let report = app_state
            .backup_service
            .preview_retention(params.schedule_id)
            .await?;
        return Ok(Json(report));
    }

    let expected_backup_ids = request
        .as_ref()
        .and_then(|body| body.expected_backup_ids.as_deref())
        .ok_or_else(|| {
            Problem::from(BackupError::Validation(
                "Destructive cleanup requires expected_backup_ids from a dry-run preview"
                    .to_string(),
            ))
        })?;

    if params.schedule_id.is_some() {
        let expected_candidates = app_state
            .backup_service
            .backups_with_access_scopes_by_uuids(expected_backup_ids)
            .await?;
        require_backup_collection_access(
            &app_state,
            &auth,
            &expected_candidates,
            Permission::BackupsDelete,
            "delete previewed retention candidates for this schedule",
        )
        .await?;
    }

    let audit_context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    let attempted = BackupRetentionCleanupAudit {
        context: audit_context.clone(),
        requested_backup_ids: expected_backup_ids.to_vec(),
        requested_backup_ids_truncated: false,
        expired: 0,
        deleted: 0,
        failed: 0,
        deleted_backup_ids: Vec::new(),
        deleted_backup_ids_truncated: false,
        partially_deleted_backup_ids: Vec::new(),
        partially_deleted_backup_ids_truncated: false,
        outcome: "attempted".to_string(),
        failure_reason: None,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&attempted).await {
        error!(error = %e, "Failed to create retention cleanup attempt audit log");
        return Err(Problem::from(BackupError::Internal {
            message: format!(
                "Refusing to run backup cleanup because the audit attempt could not be recorded: {}",
                e
            ),
        }));
    }

    let report = match app_state
        .backup_service
        .enforce_retention(params.schedule_id, Some(expected_backup_ids))
        .await
    {
        Ok(report) => report,
        Err(error) => {
            let failed = BackupRetentionCleanupAudit {
                context: audit_context,
                requested_backup_ids: expected_backup_ids.to_vec(),
                requested_backup_ids_truncated: false,
                expired: 0,
                deleted: 0,
                failed: 1,
                deleted_backup_ids: Vec::new(),
                deleted_backup_ids_truncated: false,
                partially_deleted_backup_ids: Vec::new(),
                partially_deleted_backup_ids_truncated: false,
                outcome: "failed".to_string(),
                failure_reason: Some(error.client_message()),
            };
            if let Err(audit_error) = app_state.audit_service.create_audit_log(&failed).await {
                error!(error = %audit_error, "Failed to create retention cleanup failure audit log");
            }
            return Err(Problem::from(error));
        }
    };

    let audit = BackupRetentionCleanupAudit {
        context: audit_context,
        requested_backup_ids: expected_backup_ids.to_vec(),
        requested_backup_ids_truncated: false,
        expired: report.expired,
        deleted: report.deleted,
        failed: report.failed,
        deleted_backup_ids: report.deleted_backup_ids.clone(),
        deleted_backup_ids_truncated: report.deleted_backup_ids_truncated,
        partially_deleted_backup_ids: report.partially_deleted_backup_ids.clone(),
        partially_deleted_backup_ids_truncated: report.partially_deleted_backup_ids_truncated,
        outcome: if report.failed == 0 {
            "completed".to_string()
        } else if report.deleted > 0 || !report.partially_deleted_backup_ids.is_empty() {
            "partial".to_string()
        } else {
            "failed".to_string()
        },
        failure_reason: None,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!(error = %e, "Failed to create retention cleanup audit log");
    }

    Ok(Json(report))
}

/// Get a backup by ID
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/{id}",
    responses(
        (status = 200, description = "Backup details", body = BackupResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Backup not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_backup(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    // The UUID, or the number a run returned (`backup_id` of an external
    // service's run): both name the same backup.
    let scoped_backup = app_state
        .backup_service
        .backup_with_access_scope_by_reference(&id)
        .await?;
    require_backup_access(
        &app_state,
        &auth,
        &scoped_backup.access_scope,
        Permission::BackupsRead,
        "read this backup",
    )
    .await?;
    let backup = scoped_backup.backup;

    let backup_id_int = backup.id;

    // Compute partial size while the backup is still running. Best-effort
    // and capped to one S3 list call per request — `compute_live_size`
    // returns None for finished or unresolvable backups.
    let live_size = app_state.backup_service.compute_live_size(&backup).await;
    let mut response = BackupResponse::from(backup);
    response.live_size_bytes = live_size;

    // Populate the linked external service if this is an external-service backup.
    // A `None` result means this is a control-plane backup — that's fine.
    // Errors are downgraded to None so a DB hiccup never breaks the detail page.
    response.external_service = app_state
        .backup_service
        .get_backup_external_service(backup_id_int)
        .await
        .unwrap_or(None)
        .map(|svc| ExternalServiceSummary {
            id: svc.id,
            name: svc.name,
            service_type: svc.service_type,
        });

    // current_step / attempts / max_attempts / max_runtime_secs used to
    // come from the per-backup `backup_jobs` row. That table is gone in
    // the queue-consumer architecture; these response fields remain in
    // the schema for backwards compat but are always None.

    Ok(Json(response))
}

/// List the external-service child backups that belong to a parent backup.
///
/// Each entry in `children` corresponds to one `external_service_backups` row,
/// joined with `external_services` so the caller receives the service name and
/// type without a second request.
///
/// Returns an empty `{ "children": [] }` — **not 404** — when the parent
/// backup exists but has no children (e.g. control-plane backups).
/// Returns 404 when the parent backup itself does not exist.
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/{id}/children",
    params(
        ("id" = i32, Path, description = "Integer row id of the parent backup")
    ),
    responses(
        (status = 200, description = "Child backup list (may be empty)", body = ChildBackupListResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Parent backup not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn list_backup_children(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    let scoped_backup = app_state
        .backup_service
        .backup_with_access_scope_by_id(id)
        .await?;
    require_backup_access(
        &app_state,
        &auth,
        &scoped_backup.access_scope,
        Permission::BackupsRead,
        "list children for this backup",
    )
    .await?;

    let mut children = app_state
        .backup_service
        .list_child_backups(id)
        .await
        .map_err(Problem::from)?;

    match &scoped_backup.access_scope {
        // `ChildBackupEntry::id` identifies an external_service_backups row,
        // not a row in `backups`. Its authoritative tenant scope is therefore
        // the producer service. Resolve all child services in one batch and
        // omit inaccessible children so a mixed-project parent cannot leak
        // names or backup metadata across projects.
        BackupAccessScope::Services { .. } => {
            let child_service_ids: Vec<i32> =
                children.iter().map(|child| child.service_id).collect();
            let accessible_children = accessible_service_ids(
                &app_state,
                &auth,
                &child_service_ids,
                Permission::BackupsRead,
                "backup children",
                "list children for this backup",
            )
            .await?;
            children.retain(|child| accessible_children.contains(&child.service_id));
        }
        BackupAccessScope::Global { .. } => {}
    }

    let response = ChildBackupListResponse {
        children: children.into_iter().map(Into::into).collect(),
    };

    Ok(Json(response))
}

/// Disable a backup schedule
#[utoipa::path(
    tag = "Backups",
    patch,
    path = "/backups/schedules/{id}/disable",
    responses(
        (status = 200, description = "Backup schedule disabled", body = BackupScheduleResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Backup schedule not found"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn disable_backup_schedule(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsWrite);
    require_schedule_access(&app_state, &auth, id, Permission::BackupsWrite, "disable").await?;
    require_admin_for_instance_wide_schedule(&app_state, &auth, id, "disable").await?;
    let schedule = app_state.backup_service.disable_backup_schedule(id).await?;

    let audit = BackupScheduleStatusChangedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        schedule_id: schedule.id,
        name: schedule.name.clone(),
        new_status: "disabled".to_string(),
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(Json(BackupScheduleResponse::from(schedule)))
}

/// Enable a backup schedule
#[utoipa::path(
    tag = "Backups",
    patch,
    path = "/backups/schedules/{id}/enable",
    responses(
        (status = 200, description = "Backup schedule enabled", body = BackupScheduleResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Backup schedule not found"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn enable_backup_schedule(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsWrite);
    require_schedule_access(&app_state, &auth, id, Permission::BackupsWrite, "enable").await?;
    require_admin_for_instance_wide_schedule(&app_state, &auth, id, "enable").await?;
    let schedule = app_state.backup_service.enable_backup_schedule(id).await?;
    let audit = BackupScheduleStatusChangedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        schedule_id: schedule.id,
        name: schedule.name.clone(),
        new_status: "enabled".to_string(),
    };

    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(Json(BackupScheduleResponse::from(schedule)))
}

/// Update a backup schedule (partial update).
///
/// All request fields are optional; only fields that are present in the
/// JSON body are updated. Absent fields leave the corresponding column
/// unchanged. If `schedule_expression` is changed, `next_run` is
/// recomputed automatically.
#[utoipa::path(
    tag = "Backups",
    patch,
    path = "/backups/schedules/{id}",
    request_body = UpdateBackupScheduleRequest,
    responses(
        (status = 200, description = "Schedule updated", body = BackupScheduleResponse),
        (status = 400, description = "Validation error", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 404, description = "Schedule not found", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn update_backup_schedule(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateBackupScheduleRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsWrite);
    if let Some(service_ids) = request.service_ids.as_deref() {
        require_schedule_attach_access(
            &app_state,
            &auth,
            id,
            service_ids,
            Permission::BackupsWrite,
        )
        .await?;
    } else {
        require_schedule_access(&app_state, &auth, id, Permission::BackupsWrite, "update").await?;
    }
    if matches!(request.target_all_services, Some(true))
        || matches!(request.include_control_plane, Some(true))
    {
        require_instance_wide_schedule_admin(
            &auth,
            &format!("backup schedule {id}"),
            "make instance-wide",
        )?;
        require_global_backup_admin(&app_state, &auth, "make a backup schedule global")?;
    }
    require_admin_for_instance_wide_schedule(&app_state, &auth, id, "update").await?;

    // Read current memberships only once the caller may touch the schedule.
    let update = app_state
        .backup_service
        .prepare_schedule_update(id, request.clone(), schedule_authority(&auth))
        .await?;
    require_schedule_target_changes(&app_state, &auth, id, update.additions(), update.removals())
        .await?;

    let schedule = app_state
        .backup_service
        .apply_schedule_update(update)
        .await?;

    let audit = BackupScheduleUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        schedule_id: schedule.id,
        schedule_name: schedule.name.clone(),
        fields_changed: changed_fields_for_audit(&request),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for schedule update {}: {}",
            id, e
        );
    }

    Ok(Json(BackupScheduleResponse::from(schedule)))
}

/// Run a backup for an external service manually.
///
/// Enqueues the backup for asynchronous execution via the `BackupRunner`
/// (ADR-014). Returns `202 Accepted` immediately: pending parent and child
/// rows are inserted, and a `backup_jobs` row is enqueued for the resolved
/// engine. Poll `GET /backups/{id}` to observe `pending → running → completed`.
#[utoipa::path(
    tag = "Backups",
    post,
    path = "/backups/external-services/{id}/run",
    request_body = RunExternalServiceBackupRequest,
    responses(
        (status = 202, description = "Backup enqueued for async execution", body = ExternalServiceBackupResponse),
        (status = 400, description = "Invalid request", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions, or the service's worker node denies the check in its host policy (code host_policy_denied)", body = ProblemDetails),
        (status = 404, description = "External service or S3 source not found", body = ProblemDetails),
        (status = 409, description = "The backup would restart the database and `confirm_restart` was not true (error_code RESTART_CONFIRMATION_REQUIRED), or the agent of the service's worker node is too old for the check (error_code NODE_AGENT_UPDATE_REQUIRED) or rejected it, for example because it no longer accepts this server's token (error_code NODE_REJECTED_BACKUP_CHECK); nothing was started", body = ProblemDetails),
        (status = 503, description = "The backup tools could not be checked on the service's worker node (nothing was started), or the database is temporarily unavailable; retry", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(
        ("bearer_auth" = [])
    )
)]
async fn run_external_service_backup(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<RunExternalServiceBackupRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsCreate);
    // A whole-server backup covers (and its first WAL-G run may restart)
    // every project's database on the server.
    require_whole_services_access(
        &app_state,
        &auth,
        &[id],
        Permission::BackupsCreate,
        "external service",
        "backup",
    )
    .await?;

    let service = app_state
        .backup_service
        .get_external_service(id)
        .await
        .map_err(|e| {
            error!("Failed to get external service {} for backup: {}", id, e);
            Problem::from(e)
        })?;

    let backup_type = request.backup_type.as_deref().unwrap_or("full");

    let s3_source_id = app_state
        .backup_service
        .resolve_s3_source_id(request.s3_source_id)
        .await
        .map_err(Problem::from)?;

    // 1. Resolve which engine handles this service type (may probe Docker).
    // 2. Insert pending parent (`backups`) + child (`external_service_backups`)
    //    + `backup_jobs` rows in a single transaction.
    // 3. Return 202 immediately — the runner executes the backup asynchronously.
    // All three inserts are atomic: if any fails, the entire operation is rolled
    // back and the handler returns an error. No orphan rows are created.
    // Opens this host's Docker only when the choice inspects a local
    // container: a database on a worker node is checked by its node's
    // agent, and needs none.
    let engine_key = app_state
        .backup_service
        .resolve_engine_key_for_request(&service)
        .await
        .map_err(|e| {
            error!(service_id = id, error = %e, "run_external_service_backup: engine resolution failed");
            Problem::from(e)
        })?;

    // A WAL-G backup of a PostgreSQL service with archiving off restarts it
    // (#1415). Never do that without the caller having been told.
    let restart_reason = app_state
        .backup_service
        .backup_restart_reason(service.id, engine_key)
        .await
        .map_err(Problem::from)?;
    if let Some(reason) = &restart_reason {
        if request.confirm_restart != Some(true) {
            return Err(temps_core::error_builder::conflict()
                .title("Backup Restarts the Database")
                .detail(format!(
                    "{reason}. Nothing was started. Run the backup again with \
                     confirm_restart=true to proceed."
                ))
                .value("error_code", "RESTART_CONFIRMATION_REQUIRED")
                .value("service_id", service.id)
                .build());
        }
        tracing::warn!(
            service_id = id,
            service_name = %service.name,
            "run_external_service_backup: confirmed backup will restart PostgreSQL to enable WAL archiving",
        );
    }

    // Recorded on the job is the caller's consent, not this moment's
    // probe: the engine enforces it when it decides to restart, so a restart
    // that only became necessary after this request (archiving turned off by
    // a restore in between) happens only if the caller agreed to one.
    let allow_restart = request.confirm_restart == Some(true);
    let trigger = BackupTriggerParams {
        engine: engine_key.to_string(),
        params: serde_json::json!({
            "service_id": service.id,
            "s3_source_id": s3_source_id,
            "backup_type": backup_type,
            "allow_restart": allow_restart,
        }),
        max_runtime_secs: None,
    };

    let (pending, job_id) = app_state
        .backup_service
        .create_pending_external_service_backup_row(
            service.id,
            s3_source_id,
            backup_type,
            auth.user_id(),
            trigger,
        )
        .await
        .map_err(|e| {
            error!(
                service_id = id,
                engine = engine_key,
                error = %e,
                "run_external_service_backup: failed to create pending rows and enqueue job",
            );
            Problem::from(e)
        })?;

    let audit = ExternalServiceBackupRunAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_id: service.id,
        service_name: service.name.clone(),
        service_type: service.service_type.clone(),
        backup_id: pending.id,
        backup_type: backup_type.to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    tracing::info!(
        service_id = id,
        service_name = %service.name,
        engine = engine_key,
        job_id,
        "run_external_service_backup: job enqueued",
    );

    let mut response = ExternalServiceBackupResponse::from(pending);
    response.restarts_database = Some(restart_reason.is_some());
    Ok((StatusCode::ACCEPTED, Json(response)).into_response())
}

/// Report what running a backup of this external service now would do —
/// in particular whether it restarts the database — without starting it.
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/external-services/{id}/run-preflight",
    responses(
        (status = 200, description = "What a backup run would do", body = ExternalServiceBackupPreflightResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions, or the service's worker node denies the check in its host policy (code host_policy_denied)", body = ProblemDetails),
        (status = 404, description = "External service not found", body = ProblemDetails),
        (status = 409, description = "The agent of the service's worker node is too old for the check (error_code NODE_AGENT_UPDATE_REQUIRED) or rejected it, for example because it no longer accepts this server's token (error_code NODE_REJECTED_BACKUP_CHECK); nothing was checked", body = ProblemDetails),
        (status = 503, description = "The backup tools could not be checked on the service's worker node, or the database is temporarily unavailable; retry", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    params(("id" = i32, Path, description = "External service ID")),
    security(
        ("bearer_auth" = [])
    )
)]
async fn external_service_backup_preflight(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsCreate);
    require_service_access(
        &app_state,
        &auth,
        id,
        Permission::BackupsCreate,
        "external service",
        "backup",
    )
    .await?;
    let service = app_state
        .backup_service
        .get_external_service(id)
        .await
        .map_err(Problem::from)?;
    let engine_key = app_state
        .backup_service
        .resolve_engine_key_for_request(&service)
        .await
        .map_err(Problem::from)?;
    let reason = app_state
        .backup_service
        .backup_restart_reason(service.id, engine_key)
        .await
        .map_err(Problem::from)?;
    Ok(Json(ExternalServiceBackupPreflightResponse {
        service_id: service.id,
        engine: engine_key.to_string(),
        restarts_database: reason.is_some(),
        reason,
    }))
}

// ── Backup Alerts ──────────────────────────────────────────────────────────────

/// A single open backup alert surfaced in the UI banner.
///
/// Alerts are auto-opened by the watcher and auto-resolved when the triggering
/// condition clears. No manual dismiss is required or supported.
///
/// The optional `schedule_s3_source_id` field is included so the UI can
/// deep-link an `overdue_schedule` alert to the S3 source detail page that
/// hosts the schedule. `stalled_job` alerts no longer carry a deep-link
/// target — the alert message text contains the backup id for display.
#[derive(Debug, Serialize, ToSchema)]
pub struct BackupAlertResponse {
    /// Database id of the alert row.
    pub id: i64,
    /// `"overdue_schedule"` or `"stalled_job"`.
    pub kind: String,
    /// `"warning"` or `"critical"`.
    pub severity: String,
    /// FK to `backup_schedules.id`. Set for `overdue_schedule` alerts.
    pub schedule_id: Option<i32>,
    /// Human-readable name of the linked schedule, if applicable.
    pub schedule_name: Option<String>,
    /// FK to `backup_schedules.s3_source_id`. The UI uses this to deep-link
    /// the alert to the S3 source detail page that hosts the schedule.
    /// Set for `overdue_schedule` alerts.
    pub schedule_s3_source_id: Option<i32>,
    /// Human-readable description of the alert condition.
    pub message: String,
    /// RFC 3339 timestamp when the alert was opened.
    #[schema(example = "2026-05-15T10:00:00Z")]
    pub opened_at: String,
}

/// Response body for the list-backup-alerts endpoint.
#[derive(Debug, Serialize, ToSchema)]
pub struct BackupAlertListResponse {
    /// All currently open (unresolved) alerts, newest first.
    pub alerts: Vec<BackupAlertResponse>,
}

/// List open backup alerts.
///
/// Returns all alerts that have not yet been resolved, ordered by `opened_at`
/// descending (newest first). The UI renders these as a banner above the
/// Backups page content. Alerts are auto-opened by the watcher and
/// auto-resolved when the triggering condition clears.
///
/// **Schedule overdue** — the backup scheduler did not enqueue a job within
/// the expected window (1 hour past `next_run`). Usually means the scheduler
/// task is dead or wedged.
///
/// **Job stalled** — a `backup_jobs` row has been in `state='pending'` for
/// more than 1 hour. The runner never claimed the job. Usually means the
/// runner task is dead or the runner concurrency cap is too low.
#[utoipa::path(
    tag = "Backups",
    get,
    path = "/backups/alerts",
    responses(
        (status = 200, description = "List of open backup alerts", body = BackupAlertListResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn list_backup_alerts(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<BackupAppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, BackupsRead);
    require_global_backup_admin(&app_state, &auth, "list global backup alerts")?;

    let rows = app_state.backup_service.list_open_backup_alerts().await?;

    let alerts = rows
        .into_iter()
        .map(|row| BackupAlertResponse {
            id: row.id,
            kind: row.kind,
            severity: row.severity,
            schedule_id: row.schedule_id,
            schedule_name: row.schedule_name,
            schedule_s3_source_id: row.schedule_s3_source_id,
            message: row.message,
            opened_at: row.opened_at.to_rfc3339(),
        })
        .collect();

    Ok(Json(BackupAlertListResponse { alerts }))
}

/// The audit entry of a deletion that ended with `error`. Whoever may read the
/// audit log is a client too, so it says what a client may read; the container
/// runtime's message is in the server log.
fn failed_deletion_audit(
    context: AuditContext,
    backup: temps_entities::backups::Model,
    error: &BackupError,
) -> BackupDeletedAudit {
    let (outcome, deleted_objects) = match error {
        BackupError::PartialDeletion {
            deleted_objects, ..
        } => ("partial", *deleted_objects),
        _ => ("failed", 0),
    };
    BackupDeletedAudit {
        context,
        backup_id: backup.backup_id,
        s3_source_id: backup.s3_source_id,
        s3_location: backup.s3_location,
        outcome: outcome.to_string(),
        failure_reason: Some(error.client_message()),
        deleted_objects,
    }
}

fn audit_context(auth: &temps_auth::AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

#[cfg(test)]
mod worker_check_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// #2435: the per-service backup list reports the page it served.
    #[test]
    fn service_backup_list_echoes_the_served_page() {
        assert_eq!(clamp_service_backup_page(1, 0), (1, 1));
        assert_eq!(clamp_service_backup_page(0, -5), (1, 1));
        assert_eq!(clamp_service_backup_page(2, 10_000), (2, 100));
        assert_eq!(clamp_service_backup_page(3, 25), (3, 25));
    }

    /// A pass without a service tells MongoDB, Redis and MariaDB users it
    /// covers their backups, and sends only PostgreSQL users to the check
    /// from a service, which refuses the other engines.
    #[test]
    fn the_control_plane_pass_sends_only_postgres_to_the_service_check() {
        let message = CONTROL_PLANE_ONLY_SUCCESS;
        assert!(message.contains("MongoDB, Redis and MariaDB"), "{message}");
        assert!(message.contains("PostgreSQL service's ID"), "{message}");
        assert!(!message.contains("worker node"), "{message}");
    }

    /// ADR-102: the worker credentials policy is a snake_case enum on the
    /// wire, absent means unchanged, the stored column reads back safely, and
    /// allowing full credentials is audited with its value.
    #[test]
    fn the_worker_credentials_policy_round_trips_and_is_audited() {
        let update: UpdateS3SourceRequest =
            serde_json::from_value(serde_json::json!({ "worker_credentials": "allow_full" }))
                .expect("a policy-only update decodes");
        assert_eq!(
            update.worker_credentials,
            Some(WorkerCredentialsPolicy::AllowFull)
        );
        let fields = s3_source_updated_fields(&update);
        assert_eq!(
            fields.get("worker_credentials").map(String::as_str),
            Some("allow_full")
        );
        assert_eq!(fields.len(), 1, "{fields:?}");

        let unchanged: UpdateS3SourceRequest =
            serde_json::from_value(serde_json::json!({ "name": "renamed" })).expect("decodes");
        assert_eq!(unchanged.worker_credentials, None);
        assert!(!s3_source_updated_fields(&unchanged).contains_key("worker_credentials"));
        assert!(serde_json::from_value::<UpdateS3SourceRequest>(
            serde_json::json!({ "worker_credentials": "full" })
        )
        .is_err());

        for policy in [
            WorkerCredentialsPolicy::Scoped,
            WorkerCredentialsPolicy::AllowFull,
        ] {
            assert_eq!(
                WorkerCredentialsPolicy::from_column(policy.as_column()),
                policy
            );
        }
        assert_eq!(
            WorkerCredentialsPolicy::from_column("unexpected"),
            WorkerCredentialsPolicy::Scoped
        );
    }

    #[test]
    fn refused_backup_delete_problem_hides_the_audit_failure_text() {
        let audit_error =
            temps_core::AuditError::write("BACKUP_DELETED", "connection to audit store refused");
        let problem = Problem::from(BackupError::Internal {
            message: format!(
                "Refusing to delete backup 7 because the audit attempt could not be recorded: {audit_error}"
            ),
        });

        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(problem.body["title"], "Internal Server Error");
        assert_eq!(
            problem.body["detail"],
            "The backup operation could not be completed"
        );
    }

    /// The audit log is read through the API as well, so it does not say more
    /// than the response did.
    #[test]
    fn a_failed_deletion_is_audited_without_the_container_runtimes_message() {
        let backup = temps_entities::backups::Model {
            id: 7,
            name: "Backup 7".to_string(),
            backup_id: "backup-7".to_string(),
            schedule_id: None,
            schedule_run_id: None,
            backup_type: "full".to_string(),
            state: "completed".to_string(),
            started_at: chrono::Utc::now(),
            finished_at: Some(chrono::Utc::now()),
            s3_source_id: 1,
            s3_location: "s3://bucket/path".to_string(),
            error_message: None,
            metadata: "{}".to_string(),
            checksum: None,
            compression_type: "lz4".to_string(),
            created_by: 1,
            expires_at: None,
            size_bytes: Some(1024),
            file_count: None,
            tags: "[]".to_string(),
        };
        let audited = |error: BackupError| {
            let context = AuditContext {
                user_id: 1,
                ip_address: None,
                user_agent: "test".to_string(),
            };
            failed_deletion_audit(context, backup.clone(), &error)
        };

        let failed = audited(BackupError::BackupCleanupUnavailable {
            backup_id: backup.backup_id.clone(),
            problem: "Docker on the control plane did not answer".to_string(),
            reason: "connect /internal/docker.sock".to_string(),
        });
        assert_eq!(
            (failed.outcome.as_str(), failed.deleted_objects),
            ("failed", 0)
        );
        let reason = failed.failure_reason.unwrap_or_default();
        assert!(reason.contains("Docker on the control plane"), "{reason}");
        assert!(!reason.contains("docker.sock"), "{reason}");

        let partial = audited(BackupError::PartialDeletion {
            backup_id: backup.backup_id.clone(),
            deleted_objects: 1,
            reason: "archive cleanup failed".to_string(),
        });
        assert_eq!(
            (partial.outcome.as_str(), partial.deleted_objects),
            ("partial", 1)
        );
    }

    /// A deletion that cannot work yet says what is wrong instead of asking for
    /// a retry, and keeps the container runtime's message in the log.
    #[test]
    fn a_backup_that_cannot_be_deleted_says_why() {
        let problem = Problem::from(BackupError::BackupStorageUnreadable {
            backup_id: "backup-7".to_string(),
            s3_source: "offsite".to_string(),
            reader: "the control plane".to_string(),
            reason: "it did not answer within 35 seconds".to_string(),
        });
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(problem.body["failure"], "object_storage");
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        for part in ["backup-7", "'offsite'", "the control plane", "35 seconds"] {
            assert!(detail.contains(part), "{part} in {detail}");
        }

        let problem = Problem::from(BackupError::BackupCleanupUnavailable {
            backup_id: "backup-7".to_string(),
            problem: "Docker on the control plane did not answer".to_string(),
            reason: "connect /internal/docker.sock".to_string(),
        });
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(problem.body["failure"], "cleanup_container");
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("backup-7"), "{detail}");
        assert!(detail.contains("Docker on the control plane"), "{detail}");
        assert!(!detail.contains("internal"), "{detail}");
    }

    /// A container that vanished under a WAL-G command (its service being
    /// stopped or deleted) is a retryable 503 naming the service, not a
    /// generic 500; the runtime's message, which names the container, stays
    /// in the log.
    #[test]
    fn busy_service_container_is_a_retryable_503() {
        let problem = Problem::from(BackupError::ServiceContainerUnavailable {
            service_name: "orders-db".to_string(),
            container: "temps-postgres-orders-db-internal".to_string(),
            reason: "No such container: temps-postgres-orders-db-internal".to_string(),
            deleted_objects: 0,
        });

        assert_eq!(problem.status_code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(problem.retry_after_secs(), Some(15));
        assert_eq!(problem.body["type"], TEMPORARILY_UNAVAILABLE_PROBLEM_TYPE);
        assert_eq!(problem.body["retry_after_seconds"], 15);
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("orders-db"), "{detail}");
        assert!(!detail.contains("internal"), "{detail}");

        let response = axum::response::IntoResponse::into_response(problem);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("15")
        );
    }

    #[test]
    fn transient_database_failures_are_retryable_503s() {
        let problem = Problem::from(BackupError::Database(sea_orm::DbErr::ConnectionAcquire(
            sea_orm::error::ConnAcquireErr::Timeout,
        )));
        assert_eq!(problem.status_code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(problem.retry_after_secs(), Some(5));

        let problem = Problem::from(BackupError::TemporarilyUnavailable {
            operation: "delete backup 7".to_string(),
            reason: "the service is restarting".to_string(),
            retry_after_secs: 30,
        });
        assert_eq!(problem.status_code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(problem.retry_after_secs(), Some(30));

        // A query that failed for another reason is not transient.
        let problem = Problem::from(BackupError::Database(sea_orm::DbErr::Custom(
            "relation does not exist".to_string(),
        )));
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(problem.retry_after_secs(), None);
    }

    /// Different internal failures used to share one detail, so a client could
    /// not tell an object-store failure from a database one.
    #[test]
    fn internal_failures_say_which_part_failed_without_leaking_it() {
        let cases = [
            (
                BackupError::S3("put_object to s3://secret-bucket failed".to_string()),
                "object_storage",
            ),
            (
                BackupError::Database(sea_orm::DbErr::Custom("syntax error".to_string())),
                "database",
            ),
            (
                BackupError::ExternalService("docker exec failed on host-7".to_string()),
                "managed_service",
            ),
            (
                BackupError::Internal {
                    message: "anything".to_string(),
                },
                "internal",
            ),
        ];
        for (error, failure) in cases {
            let problem = Problem::from(error);
            assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(problem.body["failure"], failure);
            let detail = problem.body["detail"].as_str().unwrap_or_default();
            assert!(
                !detail.contains("secret-bucket")
                    && !detail.contains("host-7")
                    && !detail.contains("syntax"),
                "{detail}"
            );
        }
    }

    #[test]
    fn default_source_conflict_is_a_409_with_a_stable_type() {
        let problem = Problem::from(BackupError::DefaultSourceConflict {
            name: "primary".to_string(),
        });
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["type"], DEFAULT_SOURCE_CONFLICT_PROBLEM_TYPE);
        assert!(problem.body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("'primary'")));
    }

    #[test]
    fn schedule_with_no_targets_is_a_400_with_a_stable_type() {
        let problem = Problem::from(BackupError::ScheduleHasNoTargets {
            schedule: "id 12".to_string(),
            operation: "detach service 7 from".to_string(),
        });
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        assert_eq!(problem.body["type"], SCHEDULE_HAS_NO_TARGETS_PROBLEM_TYPE);
        assert_eq!(
            problem.body["title"],
            "Backup Schedule Would Back Up Nothing"
        );
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("detach service 7 from backup schedule id 12"),
            "{detail}"
        );
        assert!(detail.contains("Turn on the control plane"), "{detail}");
    }

    /// The secret key an operator (or the assistant, through a secret slot)
    /// supplies is published as a flagged credential, so tooling in front of
    /// the API can tell it from an ordinary string without a hand-kept list.
    #[test]
    fn s3_source_request_publishes_both_keys_as_credentials() {
        use utoipa::PartialSchema;

        for (name, schema) in [
            (
                "create",
                serde_json::to_value(CreateS3SourceRequest::schema()),
            ),
            (
                "update",
                serde_json::to_value(UpdateS3SourceRequest::schema()),
            ),
        ] {
            let schema = schema.expect("schema serializes");
            let rendered = schema["properties"]["secret_key"].to_string();
            assert!(
                rendered.contains("SecretString"),
                "the {name} request must type secret_key as SecretString, got {rendered}"
            );
            let access_key = schema["properties"]["access_key_id"].to_string();
            assert!(
                access_key.contains("SecretString"),
                "the {name} request must type access_key_id as SecretString so the assistant \
                 collects it in the private form with the secret key, got {access_key}"
            );
        }
    }

    /// The assistant's read tool exposes `list_s3_sources` and `get_s3_source`
    /// on the strength of this: a stored source never leaves the API with a
    /// usable credential, and no session token field exists to leak.
    #[test]
    fn s3_source_response_masks_both_keys() {
        let now = chrono::Utc::now();
        let source = temps_entities::s3_sources::Model {
            id: 7,
            name: "offsite".to_string(),
            bucket_name: "backups".to_string(),
            region: "eu-west-1".to_string(),
            endpoint: None,
            bucket_path: "/pg".to_string(),
            access_key_id: "AKIAEXAMPLEEXAMPLE00".to_string(),
            secret_key: "encrypted-secret-material".to_string(),
            session_token: Some("encrypted-session-token".to_string()),
            credentials_expire_at: None,
            force_path_style: Some(true),
            is_default: false,
            managed_by_cloud: false,
            lifecycle_reconcile_failed_at: None,
            lifecycle_reconcile_generation: 0,
            worker_credentials: "scoped".to_string(),
            created_at: now,
            updated_at: now,
            backing_service_id: None,
        };

        let response = S3SourceResponse::from(source);
        assert_eq!(response.access_key_id, "***");
        assert_eq!(response.secret_key, "***");
        let wire = serde_json::to_string(&response).expect("response serializes");
        for leaked in [
            "AKIAEXAMPLEEXAMPLE00",
            "encrypted-secret-material",
            "encrypted-session-token",
            "session_token",
        ] {
            assert!(!wire.contains(leaked), "`{leaked}` leaked into {wire}");
        }
        assert_eq!(
            response.bucket_name, "backups",
            "non-secret fields stay readable"
        );
    }

    #[test]
    fn capability_dto_preserves_service_result() {
        let response =
            ExternalServiceBackupCapabilityResponse::from(ExternalServiceBackupCapability {
                cloud_backup_compatible: true,
                verified: true,
                wal_g_installed: false,
                engine: "s3_mirror".to_string(),
                artifact: "object_set".to_string(),
                reason: None,
                remediation: None,
                recommended_image: None,
            });

        assert!(response.cloud_backup_compatible);
        assert!(response.verified);
        assert_eq!(response.engine, "s3_mirror");
        assert_eq!(response.artifact, "object_set");
    }

    #[test]
    fn capability_load_error_maps_context_without_leaking_database_detail() {
        let problem = Problem::from(BackupCapabilityError::LoadService {
            service_id: 71,
            source: sea_orm::DbErr::Custom("database-password=do-not-leak".to_string()),
        });

        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let body = serde_json::to_string(&problem.body).unwrap();
        assert!(body.contains("external service 71"));
        assert!(!body.contains("do-not-leak"));
        assert!(!body.contains("database-password"));
    }

    #[test]
    fn capability_not_found_maps_to_contextual_404() {
        let problem = Problem::from(BackupCapabilityError::ServiceNotFound { service_id: 404 });

        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
        assert!(serde_json::to_string(&problem.body)
            .unwrap()
            .contains("External service 404"));
    }

    /// `POST /backups/schedules` through the router: a `backup_type` other than
    /// `full` is a 400 problem that says why, before anything is read or
    /// written, and the OpenAPI document advertises `full` as the only value
    /// and the 400.
    mod create_schedule_route {
        use super::*;
        use crate::handlers::test_support::{test_state, RecordingAuditLogger};
        use axum::body::Body;
        use axum::http::{HeaderMap, Request};
        use tower::ServiceExt;
        use utoipa::OpenApi;

        fn admin() -> temps_auth::AuthContext {
            let now = chrono::Utc::now();
            temps_auth::AuthContext::new_persisted_session(
                temps_entities::users::Model {
                    id: 1,
                    name: "Backup admin".to_string(),
                    email: "backup-admin@example.com".to_string(),
                    password_hash: None,
                    email_verified: true,
                    email_verification_token: None,
                    email_verification_expires: None,
                    password_reset_token: None,
                    password_reset_expires: None,
                    must_change_password: false,
                    deleted_at: None,
                    mfa_secret: None,
                    mfa_enabled: false,
                    mfa_recovery_codes: None,
                    oidc_subject: None,
                    oidc_provider_id: None,
                    created_at: now,
                    updated_at: now,
                },
                temps_auth::Role::Admin,
                99,
            )
        }

        fn create(backup_type: &str) -> Request<Body> {
            let body = serde_json::json!({
                "name": "Nightly",
                "backup_type": backup_type,
                "retention_period": 7,
                "schedule_expression": "0 0 3 * * *",
                "enabled": true,
                "tags": [],
            });
            let mut request = Request::builder()
                .method("POST")
                .uri("/backups/schedules")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("request builds");
            request.extensions_mut().insert(RequestMetadata {
                ip_address: "203.0.113.10".to_string(),
                user_agent: "backup-schedule-create-route-test".to_string(),
                headers: HeaderMap::new(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: "http://localhost".to_string(),
                scheme: "http".to_string(),
                host: "localhost".to_string(),
                is_secure: false,
            });
            request.extensions_mut().insert(admin());
            request
        }

        #[tokio::test]
        async fn a_backup_type_other_than_full_is_a_400_problem() {
            for backup_type in ["incremental", "scheduled", "manual"] {
                // No query results: the request must be refused before any.
                let db = Arc::new(
                    sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                        .into_connection(),
                );
                let app = configure_routes().with_state(test_state(
                    db,
                    Arc::new(RecordingAuditLogger::default()),
                    None,
                ));
                let response = app
                    .oneshot(create(backup_type))
                    .await
                    .expect("router answers");
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{backup_type}");
                assert_eq!(
                    response
                        .headers()
                        .get(axum::http::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok()),
                    Some("application/problem+json")
                );
                let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                    .await
                    .expect("body");
                let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");
                let detail = body["detail"].as_str().unwrap_or_default();
                assert!(
                    detail.contains(&format!("{backup_type:?}"))
                        && detail.contains("backup_type must be \"full\""),
                    "{body}"
                );
            }
        }

        #[test]
        fn the_api_document_allows_only_full_and_lists_the_400() {
            let document = serde_json::to_value(BackupApiDoc::openapi()).expect("serializes");
            let request = &document["components"]["schemas"]["CreateBackupScheduleRequest"];
            assert_eq!(
                request["properties"]["backup_type"]["enum"],
                serde_json::json!(["full"]),
                "{request}"
            );
            // A schedule stored with another label still loads.
            let response = &document["components"]["schemas"]["BackupScheduleResponse"];
            assert!(
                response["properties"]["backup_type"].get("enum").is_none(),
                "{response}"
            );
            assert!(
                document["paths"]["/backups/schedules"]["post"]["responses"]
                    .get("400")
                    .is_some(),
                "the create endpoint documents its 400"
            );
        }
    }

    /// `DELETE /backups/{id}` through the router: the integer `id` the list
    /// returns resolves to the backup, and the deletion runs on its UUID (a
    /// running backup is refused with a 409 that names that UUID). An unknown
    /// integer is a 404 problem, and no token is a 401.
    mod delete_backup_route {
        use super::*;
        use crate::handlers::test_support::{test_state, RecordingAuditLogger};
        use axum::body::Body;
        use axum::http::{HeaderMap, Request};
        use sea_orm::{ActiveModelTrait, Set};
        use tower::ServiceExt;

        fn admin() -> temps_auth::AuthContext {
            let now = chrono::Utc::now();
            // A persisted browser session: deleting a backup is a sensitive
            // action, which an API key or an unpersisted session cannot do.
            temps_auth::AuthContext::new_persisted_session(
                temps_entities::users::Model {
                    id: 1,
                    name: "Backup admin".to_string(),
                    email: "backup-admin@example.com".to_string(),
                    password_hash: None,
                    email_verified: true,
                    email_verification_token: None,
                    email_verification_expires: None,
                    password_reset_token: None,
                    password_reset_expires: None,
                    must_change_password: false,
                    deleted_at: None,
                    mfa_secret: None,
                    mfa_enabled: false,
                    mfa_recovery_codes: None,
                    oidc_subject: None,
                    oidc_provider_id: None,
                    created_at: now,
                    updated_at: now,
                },
                temps_auth::Role::Admin,
                99,
            )
        }

        fn delete(path: &str, auth: Option<temps_auth::AuthContext>) -> Request<Body> {
            let mut request = Request::builder()
                .method("DELETE")
                .uri(path)
                .body(Body::empty())
                .expect("request builds");
            request.extensions_mut().insert(RequestMetadata {
                ip_address: "203.0.113.10".to_string(),
                user_agent: "backup-delete-route-test".to_string(),
                headers: HeaderMap::new(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: "http://localhost".to_string(),
                scheme: "http".to_string(),
                host: "localhost".to_string(),
                is_secure: false,
            });
            if let Some(auth) = auth {
                request.extensions_mut().insert(auth);
            }
            request
        }

        async fn send(
            app: axum::Router,
            request: Request<Body>,
        ) -> (StatusCode, serde_json::Value) {
            let response = app.oneshot(request).await.expect("router answers");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("body");
            let body = if bytes.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_slice(&bytes).expect("JSON body")
            };
            (status, body)
        }

        #[tokio::test]
        async fn without_a_token_it_is_401() {
            let db = Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
            );
            let app = configure_routes().with_state(test_state(
                db,
                Arc::new(RecordingAuditLogger::default()),
                None,
            ));
            let (status, _) = send(app, delete("/backups/1", None)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn the_integer_id_resolves_to_the_backup_it_lists() {
            let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
                Ok(test_db) => test_db,
                Err(error) => {
                    println!("TestDatabase unavailable, skipping: {error}");
                    return;
                }
            };
            let audit = Arc::new(RecordingAuditLogger::default());
            let state = test_state(test_db.db.clone(), audit.clone(), None);
            let source = state
                .backup_service
                .persist_verified_s3_source(CreateS3SourceRequest {
                    name: "route-test".to_string(),
                    bucket_name: "backups".to_string(),
                    bucket_path: "route-test".to_string(),
                    access_key_id: SecretString::new("access".to_string()),
                    secret_key: SecretString::new("secret".to_string()),
                    region: "us-east-1".to_string(),
                    endpoint: Some("http://storage.example.test:9000".to_string()),
                    use_tls: None,
                    force_path_style: Some(true),
                    is_default: None,
                    backing_service_id: None,
                    worker_credentials: None,
                })
                .await
                .expect("source is stored");
            let creator = temps_entities::users::ActiveModel {
                name: Set("Backup admin".to_string()),
                email: Set("backup-admin@example.com".to_string()),
                email_verified: Set(true),
                ..Default::default()
            }
            .insert(test_db.db.as_ref())
            .await
            .expect("user is stored");
            let uuid = "0f9e3c4a-6b1d-4c2e-9a7f-5d8b2e1c3a40";
            let backup = temps_entities::backups::ActiveModel {
                name: Set("nightly".to_string()),
                backup_id: Set(uuid.to_string()),
                schedule_id: Set(None),
                backup_type: Set("full".to_string()),
                state: Set("running".to_string()),
                started_at: Set(chrono::Utc::now()),
                finished_at: Set(None),
                size_bytes: Set(None),
                file_count: Set(None),
                s3_source_id: Set(source.id),
                s3_location: Set(format!("s3://backups/route-test/{uuid}")),
                error_message: Set(None),
                metadata: Set("{}".to_string()),
                checksum: Set(None),
                compression_type: Set("gzip".to_string()),
                created_by: Set(creator.id),
                expires_at: Set(None),
                tags: Set("[]".to_string()),
                schedule_run_id: Set(None),
                ..Default::default()
            }
            .insert(test_db.db.as_ref())
            .await
            .expect("backup is stored");
            let app = configure_routes().with_state(state);

            let (status, body) = send(
                app.clone(),
                delete(&format!("/backups/{}", backup.id), Some(admin())),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            let detail = body["detail"].as_str().expect("problem detail");
            assert!(detail.contains(uuid), "{detail}");
            assert!(detail.contains("running"), "{detail}");
            let audited = audit
                .operations
                .lock()
                .expect("audit mutex")
                .iter()
                .map(|(_, record)| record.clone())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(audited.contains(uuid), "audit names the UUID: {audited}");

            let missing = backup.id + 1000;
            let (status, body) =
                send(app, delete(&format!("/backups/{missing}"), Some(admin()))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert!(body["detail"]
                .as_str()
                .expect("problem detail")
                .contains(&missing.to_string()));
        }
    }
}
