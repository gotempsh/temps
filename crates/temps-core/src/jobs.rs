// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct GitPushEventJob {
    pub owner: String,
    pub repo: String,
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub commit: String,
    pub project_id: i32,
    /// True when this event came from an explicit user action (the
    /// "Deploy" button or `trigger_pipeline` API call), false when it
    /// came from a git provider webhook. Manual triggers bypass the
    /// `environments.automatic_deploy` gate — the user already opted in
    /// by clicking; webhook events still honour the opt-out.
    ///
    /// `#[serde(default)]` so in-flight jobs queued by older versions
    /// (no field) deserialize as webhook-driven, which preserves the
    /// pre-existing gate behaviour for them.
    #[serde(default)]
    pub manual_trigger: bool,
    /// Authority established by the producer of a manual trigger. Legacy
    /// messages have no proof of approval, even when marked manual.
    #[serde(default)]
    pub deploy_caller: crate::docker_socket_grant::DeployCaller,
    /// Set to the source deployment's id when this push is a rollback that
    /// rebuilds from source (git projects). The deployment record created by
    /// the pipeline is then marked `is_rollback` / `rolled_back_from_id` so the
    /// UI and history show it as a rollback rather than a normal deploy.
    ///
    /// `None` for ordinary pushes. `#[serde(default)]` keeps older queued jobs
    /// (no field) deserializing as non-rollback.
    #[serde(default)]
    pub rollback_from_deployment_id: Option<i32>,
    /// Explicit deploy target for a *manual* trigger — set when the user (or the
    /// AI, via `trigger_project_pipeline`) picked a specific environment. When
    /// present, the consumer deploys to exactly this environment and SKIPS the
    /// branch → environment matching (which is meant for webhook pushes where the
    /// target is inferred). `None` = infer the target from the branch, the
    /// webhook/default behaviour.
    ///
    /// `#[serde(default)]` so older queued jobs (no field) keep inferring by
    /// branch.
    #[serde(default)]
    pub target_environment_id: Option<i32>,
    /// Source deployment being recovered after its node went offline. The
    /// deployment processor serializes these jobs and verifies that this id is
    /// still the environment's current generation before creating new work.
    /// Manual redeploys and webhook pushes use `None`.
    ///
    /// `#[serde(default)]` keeps jobs queued by older versions compatible and
    /// treats them as ordinary deployments.
    #[serde(default)]
    pub recovery_of_deployment_id: Option<i32>,
    /// The deployment whose running workload this one moves to another node,
    /// after a drain or the loss of its node. Set only by Temps itself; `None`
    /// for a push or a request, and in a job queued before this field existed.
    #[serde(default)]
    pub continues_deployment_id: Option<i32>,
    /// Create nothing once a newer deployment of the environment is under way,
    /// or the one this repeats (`continues_deployment_id`) no longer serves.
    /// Any other deployment cancels the ones under way and takes their place,
    /// which one that only repeats the running version must not do to a push.
    #[serde(default)]
    pub yields_to_newer: bool,
    /// The commits the push carried, newest last, when the provider's webhook
    /// lists them. Error tracking reads their messages for "Fixes SLUG-12".
    /// Empty for manual triggers and for providers that list none.
    ///
    /// `#[serde(default)]` keeps jobs queued by older versions compatible.
    #[serde(default)]
    pub commits: Vec<PushedCommit>,
    /// What the approval gate answered for a deployment asked for by hand
    /// (ADR-136). The consumer confirms it where it creates the deployment:
    /// the environment may be protected, or the project changed, while the
    /// job waits.
    ///
    /// `#[serde(default)]` keeps jobs queued by older versions compatible.
    #[serde(default)]
    pub clearance: crate::QueuedClearance,
}

impl GitPushEventJob {
    /// Provider pushes never represent an authenticated deployment request.
    /// A manual trigger may carry authority, but the flag alone grants none.
    pub fn effective_deploy_caller(&self) -> crate::docker_socket_grant::DeployCaller {
        if self.manual_trigger {
            self.deploy_caller
        } else {
            crate::docker_socket_grant::DeployCaller::ProjectWriter
        }
    }
}

/// One commit of a push, as the provider's webhook lists it.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct PushedCommit {
    pub sha: String,
    pub message: String,
}

/// Why a branch's preview environment is no longer needed.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PreviewBranchCloseReason {
    /// The branch was deleted from the repository.
    BranchDeleted,
    /// A pull/merge request from the branch was closed without merging.
    PullRequestClosed { number: i64 },
    /// A pull/merge request from the branch was merged.
    PullRequestMerged { number: i64 },
}

impl fmt::Display for PreviewBranchCloseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BranchDeleted => write!(f, "branch deleted"),
            Self::PullRequestClosed { number } => write!(f, "pull request #{number} closed"),
            Self::PullRequestMerged { number } => write!(f, "pull request #{number} merged"),
        }
    }
}

/// A webhook reported that `branch` of `project_id`'s repository is done
/// with (deleted, or its pull request closed). The consumer tears down the
/// project's preview environment for that branch, if it has one.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PreviewBranchClosedJob {
    pub project_id: i32,
    pub branch: String,
    pub reason: PreviewBranchCloseReason,
}

/// What an image-source scan resolved (ADR-140), carried on the deployment
/// it queued so the deployment records why it exists.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct ImageAutomationTrigger {
    /// `environment_image_sources.id` of the source that was scanned.
    pub source_id: i32,
    /// The tag the source's policy selected.
    pub tag: String,
    /// The manifest digest that tag resolved to (`sha256:...`).
    pub digest: String,
    /// Which attempt of the source this is
    /// (`environment_image_sources.last_attempt_seq` when it was recorded).
    /// The consumer creates the deployment only while this is still the
    /// source's latest attempt: a request delivered late, after a newer scan
    /// attempted another digest or the operator changed what is followed,
    /// creates nothing.
    pub attempt: i64,
}

/// Request to deploy a prebuilt Docker image to a project (no build step).
///
/// Project-scoped like `GitPushEventJob` — the consumer resolves the target
/// environment(s) and creates a `source_type: docker_image` deployment that
/// pulls and runs `image_ref`. Fired by the template one-click flow when a
/// template carries a prebuilt `image`.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct DeployImageRequestedJob {
    pub project_id: i32,
    /// Restrict the deployment to one environment. `None` preserves the
    /// project-wide template/import behavior for older queued jobs.
    #[serde(default)]
    pub target_environment_id: Option<i32>,
    /// Docker image reference to pull and run (e.g. "ghcr.io/org/app:latest").
    pub image_ref: String,
    /// Optional HTTP health-check path probed after the container starts.
    /// Must start with '/'. Defaults to "/" when absent.
    #[serde(default)]
    pub health_check_path: Option<String>,
    /// Optional command passed to the image entrypoint.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Source deployment being recovered after its node went offline.
    /// See [`GitPushEventJob::recovery_of_deployment_id`].
    #[serde(default)]
    pub recovery_of_deployment_id: Option<i32>,
    /// The deployment whose running workload this one moves to another node,
    /// after a drain or the loss of its node. The consumer deploys the exact
    /// image that deployment recorded, not what the tag names by now.
    /// `None` for a request to deploy an image, and in a job queued before
    /// this field existed.
    #[serde(default)]
    pub continues_deployment_id: Option<i32>,
    /// See [`GitPushEventJob::yields_to_newer`].
    #[serde(default)]
    pub yields_to_newer: bool,
    /// Whether the principal that asked for this deployment was allowed to
    /// deploy a project holding host Docker access (ADR 045).
    ///
    /// The consumer plans the deployment long after the request is gone, so
    /// it cannot re-derive the answer. `#[serde(default)]` is `false`: a job
    /// queued before this field existed, or one that lost it in transit, is
    /// planned as an ordinary project writer and refused for a declared
    /// project rather than allowed by omission.
    #[serde(default)]
    pub docker_socket_authorized: bool,
    /// Set when an image-source scan queued this deployment (ADR-140).
    /// `None` for every other caller and for jobs queued before the field
    /// existed.
    #[serde(default)]
    pub image_automation: Option<ImageAutomationTrigger>,
}

/// Rebuild and redeploy an uploaded-source deployment from the source bundle
/// it was built from. The uploaded-source counterpart of
/// [`DeployImageRequestedJob`] for node drain and failover: such a project
/// has no repository to re-fetch, so the only lineage is the retained ZIP
/// archive recorded in the source deployment's metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedeploySourceBundleRequestedJob {
    pub project_id: i32,
    pub environment_id: i32,
    /// Deployment whose `source_bundle_path` is rebuilt. Its bundle
    /// metadata is copied onto the new deployment.
    pub source_deployment_id: i32,
    /// Source deployment being recovered after its node went offline.
    /// See [`GitPushEventJob::recovery_of_deployment_id`].
    #[serde(default)]
    pub recovery_of_deployment_id: Option<i32>,
    /// See [`GitPushEventJob::yields_to_newer`]; the one it repeats is
    /// `source_deployment_id`.
    #[serde(default)]
    pub yields_to_newer: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct UpdateRepoFrameworkJob {
    pub repo_id: i32,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ProvisionCertificateJob {
    pub domain: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct RenewCertificateJob {
    pub domain: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct GenerateCustomCertificateJob {
    pub domain_id: i32,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CalculateRepositoryPresetJob {
    pub repository_id: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronInvocationErrorData {
    pub project_id: i32,
    pub environment_id: i32,
    pub cron_job_id: i32,
    pub cron_job_name: String,
    pub error_message: String,
    pub timestamp: UtcDateTime,
    pub schedule: String,
    pub last_successful_run: Option<UtcDateTime>,
}

/// Job for when a project is created
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectCreatedJob {
    pub project_id: i32,
    pub project_name: String,
}

/// Job for when a project is updated
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectUpdatedJob {
    pub project_id: i32,
    pub project_name: String,
}

/// Job for when a project is deleted
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectDeletedJob {
    pub project_id: i32,
    pub project_name: String,
}

/// Job for when an environment is created
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentCreatedJob {
    pub environment_id: i32,
    pub environment_name: String,
    pub project_id: i32,
    pub subdomain: String,
}

/// Job for when an environment is deleted
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentDeletedJob {
    pub environment_id: i32,
    pub environment_name: String,
    pub project_id: i32,
}

/// Job for when a monitor is created
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorCreatedJob {
    pub monitor_id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub monitor_name: String,
}

/// Job for when a deployment is created
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentCreatedJob {
    pub deployment_id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub environment_name: String,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
}

/// Job for when a deployment succeeds
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentSucceededJob {
    pub deployment_id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub environment_name: String,
    pub commit_sha: Option<String>,
    pub url: Option<String>,
    /// Health check path from .temps.yaml, used to update the monitor's check_path
    #[serde(default)]
    pub health_check_path: Option<String>,
}

/// Job for when a deployment fails
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentFailedJob {
    pub deployment_id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub environment_name: String,
    pub error_message: Option<String>,
}

/// Job for when a deployment is cancelled
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentCancelledJob {
    pub deployment_id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub environment_name: String,
}

/// Job for when a deployment is ready (container is running and healthy)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentReadyJob {
    pub deployment_id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub environment_name: String,
    pub url: Option<String>,
}

/// Job for when a domain is created
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainCreatedJob {
    pub domain_id: i32,
    pub project_id: i32,
    pub domain_name: String,
}

/// Job for when a domain certificate is provisioned
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainProvisionedJob {
    pub domain_id: i32,
    pub project_id: i32,
    pub domain_name: String,
}

/// Job for when a vulnerability scan is completed
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VulnerabilityScanCompletedJob {
    pub scan_id: i32,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub total_vulnerabilities: i32,
    pub critical_count: i32,
    pub high_count: i32,
    pub medium_count: i32,
    pub low_count: i32,
    pub status: String,
}

/// A saved `status_checks` row: its place in the monitor's history.
///
/// It carries the time as well as the id because `status_checks` is
/// partitioned by `checked_at`: a read by id alone searches every partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedStatusCheck {
    pub id: i32,
    /// `status_checks.checked_at` as stored.
    pub checked_at: UtcDateTime,
}

/// Job for when a status check is completed (for outage detection)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusCheckCompletedJob {
    pub monitor_id: i32,
    pub status: String,
    pub error_message: Option<String>,
    /// The saved check this completion reports, so outage detection reads
    /// the monitor's history up to that check and not past it. `None` when
    /// no check row was saved for it (a retired monitor), and for a job
    /// queued by a version without the field.
    #[serde(default)]
    pub check: Option<SavedStatusCheck>,
}

/// Job for when an alarm is fired (container restart, outage, high resource usage, etc.)
///
/// `environment_id` and `deployment_id` are `Option` because service-scoped
/// (database) alarms have no environment or deployment context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlarmFiredJob {
    pub alarm_id: i32,
    /// `None` for host/control-plane-wide alarms with no associated project.
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub alarm_type: String,
    pub severity: String,
    pub title: String,
}

/// Job for triggering an autopilot run (AI-powered error fix)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutopilotTriggerJob {
    pub project_id: i32,
    pub trigger_type: String,
    pub trigger_source_id: Option<i32>,
    pub trigger_source_type: Option<String>,
    pub error_group_id: Option<i32>,
}

/// An error group just became something to fix: it was seen for the first
/// time, or a resolved/ignored group came back (ADR-054). Emitted by error
/// ingest whether or not an alert rule matches; autofix decides per project
/// whether to act on it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorGroupOpenedJob {
    pub project_id: i32,
    pub error_group_id: i32,
    pub environment_id: Option<i32>,
    /// `true` when a resolved or ignored group regressed.
    pub regression: bool,
}

/// A received email was stored for a project (`temps-email-inbound`). The
/// webhook listener turns it into an `email.received` delivery. The body is
/// not carried: consumers fetch it from `message_path`, which keeps mail
/// content out of the job queue and webhook delivery logs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailReceivedJob {
    pub project_id: i32,
    /// UUID of the stored message.
    pub message_id: String,
    pub inbound_domain_id: i32,
    pub address_id: Option<i32>,
    /// The address this copy was delivered to.
    pub recipient: String,
    /// `tag` of `local+tag@domain`, if any.
    pub plus_tag: Option<String>,
    pub from_address: String,
    pub from_name: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: Option<String>,
    pub spam_verdict: Option<String>,
    pub virus_verdict: Option<String>,
    pub spf_verdict: Option<String>,
    pub dkim_verdict: Option<String>,
    pub dmarc_verdict: Option<String>,
    pub attachments: Vec<EmailReceivedAttachment>,
    /// API path of the full message, relative to the instance URL.
    pub message_path: String,
    pub received_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailReceivedAttachment {
    pub filename: Option<String>,
    pub content_type: String,
    pub size_bytes: i64,
}

/// Job for when an alarm is resolved
///
/// `environment_id` and `deployment_id` are `Option` because service-scoped
/// (database) alarms have no environment or deployment context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlarmResolvedJob {
    pub alarm_id: i32,
    /// `None` for host/control-plane-wide alarms with no associated project.
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub alarm_type: String,
    pub title: String,
}

/// Job emitted by route table listeners after successfully reloading routes.
/// Used by the deployment pipeline to confirm the proxy has picked up the new
/// routing configuration before marking a deployment as completed and tearing
/// down previous containers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteTableUpdatedJob {
    /// The environment whose `current_deployment_id` change triggered this reload
    pub environment_id: Option<i32>,
    /// The deployment that the environment now points to
    pub deployment_id: Option<i32>,
    /// Total number of routes loaded in this reload
    pub route_count: usize,
    /// The [`ForceRouteReloadJob::request_id`] of the request this reload
    /// answered; `None` for a reload nobody asked for by token.
    #[serde(default)]
    pub request_id: Option<uuid::Uuid>,
}

/// In-process request to reload the proxy's route table.
///
/// This is the *request* counterpart to [`RouteTableUpdatedJob`] (the
/// confirmation). It is published on the shared broadcast queue by the
/// deployment pipeline immediately after writing `environments.current_deployment_id`,
/// and consumed in-process by the route-reload subscriber, which calls
/// `load_routes()` and then publishes `RouteTableUpdated`.
///
/// Unlike the PostgreSQL `LISTEN/NOTIFY` path (which is the only route-reload
/// trigger for *remote* worker nodes and can silently drop a notification if
/// its long-lived listener connection dies), this in-process path cannot lose
/// the signal between deployments: it rides the same tokio broadcast channel
/// the deploy job already uses, with no database connection in the critical
/// path. The NOTIFY path is retained for cross-node propagation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForceRouteReloadJob {
    /// The environment whose route changed (used to match the confirmation).
    pub environment_id: Option<i32>,
    /// The deployment the environment now points to (used to match the confirmation).
    pub deployment_id: Option<i32>,
    /// Echoed in the [`RouteTableUpdatedJob`] this request produces, so a
    /// caller can tell its own reload from one that read the table before
    /// its change.
    #[serde(default)]
    pub request_id: Option<uuid::Uuid>,
}

/// Trigger event for a backup. Published by the HTTP handler or the cron
/// scheduler immediately after inserting the `backups` row. The backup
/// processor consumes this event and runs the engine in a one-shot
/// container.
///
/// The processor reads everything it needs from the `backups` row + the
/// engine-specific JSON params; this struct only carries the routing
/// info needed to dispatch to the right engine and apply the right
/// wall-clock limit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupRequestedJob {
    /// FK to `backups.id`. The processor uses this as the dedup key
    /// (one in-flight task per backup_id) and as the audit log key.
    pub backup_id: i32,
    /// Engine key (`"control_plane"`, `"postgres_pgdump"`, `"redis"`,
    /// `"mongodb"`, `"s3_mirror"`, `"postgres_walg"`, `"postgres_cluster"`).
    /// Must match a registered `BackupEngine::engine()` in the processor.
    pub engine: String,
    /// Engine-specific parameters (e.g. `{"service_id": 28, "s3_source_id": 2}`).
    pub params: serde_json::Value,
    /// Wall-clock timeout for this backup. The processor wraps the
    /// container's exit in `tokio::time::timeout` with this duration.
    pub max_runtime_secs: i64,
}

/// Result event published by the backup processor when a backup transitions
/// to `running`, before the engine actually executes. Lets a listener (e.g.
/// Cloud's lifecycle notifier) learn a backup is in flight without waiting
/// for it to finish — the sole purpose is a fast "this is happening" signal,
/// not a durable record; `BackupCompleted`/`BackupFailed` remain the source
/// of truth for outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupStartedJob {
    pub backup_id: i32,
    pub engine: String,
}

/// Result event published by the backup processor after a successful run.
/// The schedule_runs aggregator listens for this to update the parent
/// `schedule_runs.finished_at` once every sibling reaches a terminal state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupCompletedJob {
    pub backup_id: i32,
    pub engine: String,
    /// S3 URL or object key where the backup data lives.
    pub s3_location: String,
    pub size_bytes: Option<i64>,
}

/// Result event published by the backup processor after a failed run.
/// Carries the captured stderr tail so notification handlers can include
/// it in alerts without re-querying the DB.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupFailedJob {
    pub backup_id: i32,
    pub engine: String,
    pub error_message: String,
}

/// Published by the backup service once a backup's remote objects and its
/// row are gone (a manual delete or schedule retention). Lets anything that
/// catalogs the instance's backups elsewhere (the Cloud mirror) stop
/// offering it, instead of discovering the loss at the next failed restore.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupDeletedJob {
    /// The local `backups.id`; already gone from the table when this fires.
    pub backup_id: i32,
    /// The backup's stable `backups.backup_id` UUID string, the identity
    /// remote catalogs key on.
    pub backup_uuid: String,
    pub engine: String,
    pub s3_location: String,
}

/// Ask the deployment job processor to re-run its [`DeploymentGate`] check for
/// a deployment that a previous check left sitting in `Pending`.
///
/// Generic, gate-agnostic: this job type carries no knowledge of *why* the
/// deployment was blocked (a manual approval workflow, or any future gate)
/// — it just says "conditions may have changed, please re-evaluate."
/// Whatever registered a [`DeploymentGate`] implementation is responsible
/// for enqueuing this once its own state changes (e.g. an approval request
/// reaching its required approval count).
///
/// [`DeploymentGate`]: crate::DeploymentGate
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentGateRecheckJob {
    pub deployment_id: i32,
}

/// Cancel request from the HTTP cancel handler. The processor looks the
/// `backup_id` up in its in-memory cancel-token map and fires the token,
/// which signals the in-flight container to stop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupCancelRequestedJob {
    pub backup_id: i32,
}

/// Core job enum containing all possible job types
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Job {
    UpdateRepoFramework(UpdateRepoFrameworkJob),
    RenewCertificate(RenewCertificateJob),
    GenerateCustomCertificate(GenerateCustomCertificateJob),
    CustomDomainAdded(String),
    CustomDomainRemoved(String),
    CustomRouteAdded(String),
    CustomRouteRemoved(String),
    ProvisionCertificate(ProvisionCertificateJob),
    CalculateRepositoryPreset(CalculateRepositoryPresetJob),
    GitPushEvent(GitPushEventJob),
    /// Tear down a branch's preview environment (see [`PreviewBranchClosedJob`]).
    PreviewBranchClosed(PreviewBranchClosedJob),
    /// Deploy a prebuilt Docker image to a project (no build) — fired by the
    /// template one-click flow when a template carries a prebuilt image.
    DeployImageRequested(DeployImageRequestedJob),
    /// Rebuild an uploaded-source deployment from its retained bundle (node
    /// drain / failover). See [`RedeploySourceBundleRequestedJob`].
    RedeploySourceBundleRequested(RedeploySourceBundleRequestedJob),
    CronInvocationError(CronInvocationErrorData),
    ProjectCreated(ProjectCreatedJob),
    ProjectUpdated(ProjectUpdatedJob),
    ProjectDeleted(ProjectDeletedJob),
    EnvironmentCreated(EnvironmentCreatedJob),
    EnvironmentDeleted(EnvironmentDeletedJob),
    MonitorCreated(MonitorCreatedJob),
    // Deployment events
    DeploymentCreated(DeploymentCreatedJob),
    DeploymentSucceeded(DeploymentSucceededJob),
    DeploymentFailed(DeploymentFailedJob),
    DeploymentCancelled(DeploymentCancelledJob),
    DeploymentReady(DeploymentReadyJob),
    // Domain events
    DomainCreated(DomainCreatedJob),
    DomainProvisioned(DomainProvisionedJob),
    // Vulnerability scan events
    VulnerabilityScanCompleted(VulnerabilityScanCompletedJob),
    // Status check events
    StatusCheckCompleted(StatusCheckCompletedJob),
    // Route table events
    RouteTableUpdated(RouteTableUpdatedJob),
    /// In-process request to reload the proxy route table (see [`ForceRouteReloadJob`]).
    ForceRouteReload(ForceRouteReloadJob),
    // Alarm events
    AlarmFired(AlarmFiredJob),
    AlarmResolved(AlarmResolvedJob),
    // Autopilot events
    AutopilotTrigger(AutopilotTriggerJob),
    /// A new or regressed error group (ADR-054).
    ErrorGroupOpened(ErrorGroupOpenedJob),
    /// A received email was stored (see [`EmailReceivedJob`]).
    EmailReceived(Box<EmailReceivedJob>),
    // Backup events — the trigger flows through the same JobQueue as
    // deployments: the HTTP handler / cron tick publishes BackupRequested,
    // the `BackupJobProcessor` consumes it and runs the engine in a
    // one-shot container, then publishes BackupCompleted or BackupFailed.
    BackupRequested(BackupRequestedJob),
    BackupStarted(BackupStartedJob),
    BackupCompleted(BackupCompletedJob),
    BackupFailed(BackupFailedJob),
    BackupDeleted(BackupDeletedJob),
    BackupCancelRequested(BackupCancelRequestedJob),
    /// Scheduled hourly to prune raw service_metrics rows older than the
    /// configured `retention_raw_days` window. Continuous aggregates
    /// (hourly/daily rollups) have their own TimescaleDB retention policies
    /// and do not need to be pruned here.
    PruneMetrics,
    /// Re-evaluate the [`DeploymentGate`](crate::DeploymentGate) for a
    /// deployment that a previous check left sitting pre-`Running`. See
    /// [`DeploymentGateRecheckJob`].
    DeploymentGateRecheck(DeploymentGateRecheckJob),
}

impl fmt::Display for Job {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Job::UpdateRepoFramework(job) => write!(
                f,
                "UpdateRepoFramework(repo_id: {})",
                job.repo_id
            ),
            Job::RenewCertificate(job) => {
                write!(f, "RenewCertificate(domain_id: {})", job.domain)
            }
            Job::GenerateCustomCertificate(job) => {
                write!(f, "GenerateCustomCertificate(domain_id: {})", job.domain_id)
            }
            Job::CustomDomainAdded(domain) => write!(f, "CustomDomainAdded({})", domain),
            Job::CustomDomainRemoved(domain) => write!(f, "CustomDomainRemoved({})", domain),
            Job::CustomRouteAdded(domain) => write!(f, "CustomRouteAdded({})", domain),
            Job::CustomRouteRemoved(domain) => write!(f, "CustomRouteRemoved({})", domain),
            Job::ProvisionCertificate(job) => write!(f, "ProvisionCertificate({})", job.domain),
            Job::CalculateRepositoryPreset(job) => write!(f, "CalculateRepositoryPreset(repository_id: {})", job.repository_id),
            Job::GitPushEvent(job) => write!(f, "GitPushEvent(project_id: {}, owner: {}, repo: {}, branch: {:?}, tag: {:?}, commit: {})", job.project_id, job.owner, job.repo, job.branch, job.tag, job.commit),
            Job::PreviewBranchClosed(job) => write!(f, "PreviewBranchClosed(project_id: {}, branch: {}, reason: {})", job.project_id, job.branch, job.reason),
            Job::DeployImageRequested(job) => write!(f, "DeployImageRequested(project_id: {}, image_ref: {})", job.project_id, job.image_ref),
            Job::RedeploySourceBundleRequested(job) => write!(f, "RedeploySourceBundleRequested(project_id: {}, environment_id: {}, source_deployment_id: {})", job.project_id, job.environment_id, job.source_deployment_id),
            Job::CronInvocationError(job) => write!(f, "CronInvocationError(cron_id: {}, env: {}, error: {})", job.cron_job_id, job.environment_id, job.error_message),
            Job::ProjectCreated(job) => write!(f, "ProjectCreated(id: {}, name: {})", job.project_id, job.project_name),
            Job::ProjectUpdated(job) => write!(f, "ProjectUpdated(id: {}, name: {})", job.project_id, job.project_name),
            Job::ProjectDeleted(job) => write!(f, "ProjectDeleted(id: {}, name: {})", job.project_id, job.project_name),
            Job::EnvironmentCreated(job) => write!(f, "EnvironmentCreated(id: {}, name: {}, project: {})", job.environment_id, job.environment_name, job.project_id),
            Job::EnvironmentDeleted(job) => write!(f, "EnvironmentDeleted(id: {}, name: {}, project: {})", job.environment_id, job.environment_name, job.project_id),
            Job::MonitorCreated(job) => write!(f, "MonitorCreated(id: {}, name: {}, env: {}, project: {})", job.monitor_id, job.monitor_name, job.environment_id, job.project_id),
            Job::DeploymentCreated(job) => write!(f, "DeploymentCreated(id: {}, env: {}, project: {})", job.deployment_id, job.environment_id, job.project_id),
            Job::DeploymentSucceeded(job) => write!(f, "DeploymentSucceeded(id: {}, env: {}, project: {})", job.deployment_id, job.environment_id, job.project_id),
            Job::DeploymentFailed(job) => write!(f, "DeploymentFailed(id: {}, env: {}, project: {}, error: {:?})", job.deployment_id, job.environment_id, job.project_id, job.error_message),
            Job::DeploymentCancelled(job) => write!(f, "DeploymentCancelled(id: {}, env: {}, project: {})", job.deployment_id, job.environment_id, job.project_id),
            Job::DeploymentReady(job) => write!(f, "DeploymentReady(id: {}, env: {}, project: {}, url: {:?})", job.deployment_id, job.environment_id, job.project_id, job.url),
            Job::DomainCreated(job) => write!(f, "DomainCreated(id: {}, name: {}, project: {})", job.domain_id, job.domain_name, job.project_id),
            Job::DomainProvisioned(job) => write!(f, "DomainProvisioned(id: {}, name: {}, project: {})", job.domain_id, job.domain_name, job.project_id),
            Job::VulnerabilityScanCompleted(job) => write!(f, "VulnerabilityScanCompleted(id: {}, project: {}, env: {:?}, total: {}, critical: {}, high: {})", job.scan_id, job.project_id, job.environment_id, job.total_vulnerabilities, job.critical_count, job.high_count),
            Job::StatusCheckCompleted(job) => write!(f, "StatusCheckCompleted(monitor: {}, status: {})", job.monitor_id, job.status),
            Job::RouteTableUpdated(job) => write!(f, "RouteTableUpdated(env: {:?}, deployment: {:?}, routes: {})", job.environment_id, job.deployment_id, job.route_count),
            Job::ForceRouteReload(job) => write!(f, "ForceRouteReload(env: {:?}, deployment: {:?})", job.environment_id, job.deployment_id),
            Job::AlarmFired(job) => write!(f, "AlarmFired(id: {}, project: {:?}, type: {}, severity: {})", job.alarm_id, job.project_id, job.alarm_type, job.severity),
            Job::AlarmResolved(job) => write!(f, "AlarmResolved(id: {}, project: {:?}, type: {})", job.alarm_id, job.project_id, job.alarm_type),
            Job::AutopilotTrigger(job) => write!(f, "AutopilotTrigger(project: {}, type: {}, source: {:?})", job.project_id, job.trigger_type, job.trigger_source_id),
            Job::EmailReceived(job) => write!(
                f,
                "EmailReceived(project: {}, message: {})",
                job.project_id, job.message_id
            ),
            Job::ErrorGroupOpened(job) => write!(f, "ErrorGroupOpened(project: {}, group: {}, regression: {})", job.project_id, job.error_group_id, job.regression),
            Job::BackupRequested(job) => write!(f, "BackupRequested(backup: {}, engine: {})", job.backup_id, job.engine),
            Job::BackupStarted(job) => write!(f, "BackupStarted(backup: {}, engine: {})", job.backup_id, job.engine),
            Job::BackupCompleted(job) => write!(f, "BackupCompleted(backup: {}, engine: {}, size: {:?})", job.backup_id, job.engine, job.size_bytes),
            Job::BackupFailed(job) => write!(f, "BackupFailed(backup: {}, engine: {})", job.backup_id, job.engine),
            Job::BackupDeleted(job) => write!(f, "BackupDeleted(backup: {}, engine: {})", job.backup_id, job.engine),
            Job::BackupCancelRequested(job) => write!(f, "BackupCancelRequested(backup: {})", job.backup_id),
            Job::PruneMetrics => write!(f, "PruneMetrics"),
            Job::DeploymentGateRecheck(job) => {
                write!(f, "DeploymentGateRecheck(deployment: {})", job.deployment_id)
            }
        }
    }
}

// Core queue abstraction - temps-queue implements this
use async_trait::async_trait;
use thiserror::Error;

use crate::UtcDateTime;

#[derive(Error, Debug)]
pub enum QueueError {
    #[error("Failed to send job: {0}")]
    SendError(String),
    #[error("Failed to receive job: {0}")]
    ReceiveError(String),
    #[error("Queue channel closed")]
    ChannelClosed,
    #[error("Invalid job data: {0}")]
    InvalidData(String),
    #[error("Failed to persist job {job_type}: {details}")]
    Persistence { job_type: String, details: String },
    #[error("Durable queue is full ({pending}/{limit} pending jobs); rejected {job_type}")]
    Saturated {
        job_type: String,
        pending: u64,
        limit: u64,
    },
    #[error("Job {job_type} is unsupported in stateless mode: {guidance}")]
    UnsupportedInStateless { job_type: String, guidance: String },
}

/// Identifies one consumer's durable copy of a broadcast job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobReceipt {
    pub job_id: uuid::Uuid,
    pub consumer: String,
}

/// A queue delivery. Ephemeral broadcast deliveries have no receipt.
#[derive(Debug, Clone)]
pub struct JobDelivery {
    pub job: Job,
    pub receipt: Option<JobReceipt>,
}

/// Core trait for job queue operations
#[async_trait]
pub trait JobQueue: Send + Sync {
    /// Send a job to the queue
    async fn send(&self, job: Job) -> Result<(), QueueError>;

    /// Create a new receiver for jobs
    fn subscribe(&self) -> Box<dyn JobReceiver>;

    /// Subscribe with a stable consumer identity. Durable queue implementations
    /// use this identity to maintain independent acknowledgements per consumer.
    fn subscribe_durable(&self, _consumer: &'static str) -> Box<dyn JobReceiver> {
        self.subscribe()
    }

    /// Acknowledge a durable delivery after its side effect has completed.
    async fn acknowledge(&self, _receipt: JobReceipt) -> Result<(), QueueError> {
        Ok(())
    }

    /// Record a failed durable delivery. Durable implementations release
    /// transient failures for retry and persist a terminal failure after a
    /// bounded number of attempts. Ephemeral queues have nothing to release.
    async fn fail(&self, _receipt: JobReceipt, _details: String) -> Result<(), QueueError> {
        Ok(())
    }
}

/// Core trait for receiving jobs
#[async_trait]
pub trait JobReceiver: Send {
    /// Receive the next job
    async fn recv(&mut self) -> Result<Job, QueueError>;

    async fn recv_delivery(&mut self) -> Result<JobDelivery, QueueError> {
        self.recv()
            .await
            .map(|job| JobDelivery { job, receipt: None })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DeployImageRequestedJob, GitPushEventJob, ImageAutomationTrigger, SavedStatusCheck,
        StatusCheckCompletedJob,
    };

    #[test]
    fn a_status_check_job_queued_without_its_saved_check_is_still_read() {
        let job: StatusCheckCompletedJob = serde_json::from_value(serde_json::json!({
            "monitor_id": 7,
            "status": "down",
            "error_message": "refused"
        }))
        .expect("a job queued before the field existed");
        assert_eq!(job.check, None);
    }

    #[test]
    fn a_status_check_job_keeps_the_exact_time_of_its_saved_check() {
        let check = SavedStatusCheck {
            id: 3,
            checked_at: chrono::DateTime::from_timestamp_micros(1_760_000_000_123_457)
                .expect("a valid time"),
        };
        let job = StatusCheckCompletedJob {
            monitor_id: 7,
            status: "down".into(),
            error_message: None,
            check: Some(check),
        };
        let queued = serde_json::to_string(&job).expect("job serializes");
        let read: StatusCheckCompletedJob =
            serde_json::from_str(&queued).expect("job deserializes");
        assert_eq!(read.check, Some(check));
    }

    #[test]
    fn an_image_job_queued_before_image_sources_existed_still_deserializes() {
        // The durable queue can hold jobs written by the previous release.
        let job: DeployImageRequestedJob = serde_json::from_value(serde_json::json!({
            "project_id": 42,
            "target_environment_id": 7,
            "image_ref": "ghcr.io/org/app:v1"
        }))
        .expect("a payload without image_automation must remain deserializable");

        assert_eq!(job.image_automation, None);
    }

    #[test]
    fn an_image_job_carries_what_the_scan_resolved() {
        let trigger = ImageAutomationTrigger {
            source_id: 3,
            tag: "v1.4.0".to_string(),
            digest: "sha256:abc".to_string(),
            attempt: 12,
        };
        let job: DeployImageRequestedJob = serde_json::from_value(serde_json::json!({
            "project_id": 42,
            "image_ref": "ghcr.io/org/app@sha256:abc",
            "image_automation": {
                "source_id": 3, "tag": "v1.4.0", "digest": "sha256:abc", "attempt": 12
            }
        }))
        .expect("payload");

        assert_eq!(job.image_automation, Some(trigger));
        let written = serde_json::to_value(&job).expect("json");
        assert_eq!(written["image_automation"]["source_id"], 3);
        assert_eq!(written["image_automation"]["attempt"], 12);
    }

    #[test]
    fn test_git_push_event_job_missing_recovery_source_defaults_to_none() {
        // Arrange: this is the JSON shape emitted before failover recovery was
        // added to the queue payload.
        let legacy_payload = serde_json::json!({
            "owner": "temps-sh",
            "repo": "temps",
            "branch": "main",
            "tag": null,
            "commit": "abc123",
            "project_id": 42,
            "manual_trigger": true,
            "rollback_from_deployment_id": null,
            "target_environment_id": 7
        });

        // Act
        let job: GitPushEventJob = serde_json::from_value(legacy_payload)
            .expect("legacy GitPushEventJob payload must remain deserializable");

        // Assert
        assert_eq!(job.recovery_of_deployment_id, None);
        assert!(!job.effective_deploy_caller().may_deploy_granted_project());
    }

    #[test]
    fn queued_git_authority_is_explicit_and_only_applies_to_manual_triggers() {
        use crate::docker_socket_grant::{
            deploy_requires_instance_admin, DeployCaller, DockerSocketGrant,
        };
        let grant = DockerSocketGrant::parse(Some("infra-service"));
        for caller in [
            DeployCaller::InstanceAdmin,
            DeployCaller::Platform,
            DeployCaller::ProjectWriter,
        ] {
            for manual in [true, false] {
                let job: GitPushEventJob = serde_json::from_value(serde_json::json!({
                    "owner": "example", "repo": "demo", "commit": "abc123", "project_id": 7,
                    "manual_trigger": manual, "deploy_caller": caller
                }))
                .unwrap();
                let authority = job.effective_deploy_caller();
                assert_eq!(
                    deploy_requires_instance_admin(&grant, "infra-service", authority),
                    !manual || caller == DeployCaller::ProjectWriter
                );
                assert!(!deploy_requires_instance_admin(
                    &grant, "ordinary", authority
                ));
            }
        }
    }

    #[test]
    fn test_deploy_image_requested_job_missing_recovery_source_defaults_to_none() {
        // Arrange: this is the JSON shape emitted before failover recovery was
        // added to the queue payload.
        let legacy_payload = serde_json::json!({
            "project_id": 42,
            "target_environment_id": 7,
            "image_ref": "ghcr.io/temps-sh/example:latest",
            "health_check_path": "/healthz",
            "command": ["serve"]
        });

        // Act
        let job: DeployImageRequestedJob = serde_json::from_value(legacy_payload)
            .expect("legacy DeployImageRequestedJob payload must remain deserializable");

        // Assert
        assert_eq!(job.recovery_of_deployment_id, None);
    }
}
