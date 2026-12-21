// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use axum::{
    extract::{Extension, State},
    http::StatusCode,
    routing::{delete, get, patch, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_auth::{deny_deployment_token, permission_guard, RequireAuth};
use temps_core::{
    error_builder::ErrorBuilder, problemdetails::Problem, AuditContext, AuditLogger,
    AuditOperation, CloudTelemetryActivationTrigger, RequestMetadata, TelemetryActivationOutcome,
    TelemetryActivationSkipped,
};
use utoipa::{OpenApi, ToSchema};

use crate::{
    CloudAiCapability, CloudCapability, CloudService, CloudServiceError, CloudStatus, ConsentTrace,
    ConsoleAccessConsent, ManagedBackupOutcome, ManagedBackupSetup, ManagedBackupSetupAction,
    ManagedBackupSetupStatus,
};
use temps_cloud_client::CloudFeatureSwitches;

#[derive(Clone)]
pub struct CloudState {
    service: Arc<CloudService>,
    audit: Arc<dyn AuditLogger>,
    /// ADR-042 P3: starts the Cloud telemetry activation a successful
    /// enrollment just paid for.
    ///
    /// `None` on a build with no OTel plugin, or an instance with no local span
    /// source — in which case enrollment behaves exactly as it did before this
    /// existed, which is the property the ADR's "enroll-path coupling" risk
    /// asks for.
    activation: Option<Arc<dyn CloudTelemetryActivationTrigger>>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct EnrollCloudRequest {
    #[schema(min_length = 1, example = "ABCD-EFGH")]
    pub enrollment_code: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CloudFeatureSwitchesRequest {
    pub telemetry_enabled: Option<bool>,
    pub backups_enabled: Option<bool>,
    pub notifications_enabled: Option<bool>,
    /// Omitted switches retain their current value under the settings row lock.
    pub console_access_enabled: Option<bool>,
}

/// Who performed a Cloud enrollment, for the audit trail.
///
/// Both enrollment paths -- an operator at `POST /cloud/enroll`, and the
/// unattended first-boot path `temps-cli` drives from
/// `TEMPS_CLOUD_ENROLLMENT_CODE` -- persist the same Cloud credential and
/// provision the same managed-backup state, so both must leave the same
/// audit records; see [`record_enrollment_audit`]. `UnattendedBootstrap`
/// follows the actor-less precedent of the Cloud telemetry backfill and
/// external-plugin host-operation audits: no user id, no IP, and a fixed
/// user agent naming the code path.
#[derive(Debug, Clone)]
pub enum CloudEnrollmentActor {
    Operator(AuditContext),
    UnattendedBootstrap,
}

/// User agent recorded on audit rows written by
/// [`CloudEnrollmentActor::UnattendedBootstrap`].
pub const UNATTENDED_ENROLLMENT_USER_AGENT: &str = "temps-serve/unattended-cloud-enrollment";

/// The actor fields every Cloud audit row carries. Field names match
/// `AuditContext` so rows written by an operator serialize exactly as they
/// did before the unattended path existed; only `user_id: null` is new, and
/// only for that path.
#[derive(Debug, Clone, Serialize)]
struct CloudAuditActor {
    user_id: Option<i32>,
    ip_address: Option<String>,
    user_agent: String,
}

impl From<CloudEnrollmentActor> for CloudAuditActor {
    fn from(actor: CloudEnrollmentActor) -> Self {
        match actor {
            CloudEnrollmentActor::Operator(context) => Self {
                user_id: Some(context.user_id),
                ip_address: context.ip_address,
                user_agent: context.user_agent,
            },
            CloudEnrollmentActor::UnattendedBootstrap => Self {
                user_id: None,
                ip_address: None,
                user_agent: UNATTENDED_ENROLLMENT_USER_AGENT.to_string(),
            },
        }
    }
}

#[derive(Debug, Serialize)]
struct CloudLinkAudit {
    context: CloudAuditActor,
    action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_features: Option<CloudFeatureAuditValues>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_features: Option<CloudFeatureAuditValues>,
}

#[derive(Debug, Serialize)]
struct CloudFeatureAuditValues {
    telemetry_enabled: bool,
    backups_enabled: bool,
    notifications_enabled: bool,
    console_access_enabled: bool,
}

impl From<CloudFeatureSwitches> for CloudFeatureAuditValues {
    fn from(value: CloudFeatureSwitches) -> Self {
        Self {
            telemetry_enabled: value.telemetry,
            backups_enabled: value.backups,
            notifications_enabled: value.notifications,
            console_access_enabled: value.console_access,
        }
    }
}

/// `cloud.telemetry_activation.started` — the purchase-triggered activation
/// queued by a successful enrollment (ADR-042 P3).
///
/// A separate event from `CLOUD_LINK_CONNECTED` because it records a *spend*,
/// not a link: what this instance believed the activation would cost, over which
/// projects, before anything was sent. The actuals land on the job row, and a
/// customer disputing an invoice needs both.
///
/// It is written from a background task, after the enroll response has already
/// gone out, because that is where the job id first exists. The alternative —
/// holding the response until every project has been estimated — would make an
/// enrollment on a large instance appear to hang.
#[derive(Debug, Serialize)]
struct CloudTelemetryActivationStartedAudit {
    context: AuditContext,
    /// The job id, so this row and `GET /bulk-jobs/{batch_id}` agree.
    batch_id: String,
    /// Always `purchase` here. The operator path writes its own event.
    trigger: &'static str,
    project_ids: Vec<i32>,
    project_count: usize,
    estimated_spans: i64,
    estimated_bytes: i64,
    window_from: String,
    window_to: String,
}

impl AuditOperation for CloudTelemetryActivationStartedAudit {
    fn operation_type(&self) -> String {
        "cloud.telemetry_activation.started".to_string()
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

impl AuditOperation for CloudLinkAudit {
    fn operation_type(&self) -> String {
        self.action.to_string()
    }
    fn user_id(&self) -> Option<i32> {
        self.context.user_id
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

/// `cloud.telemetry.projects_reverted_to_local`: a disconnect attempt
/// switched Cloud-primary projects back to storing their telemetry on this
/// instance. Written whether the disconnect then completed or stopped at a
/// later step: the persisted mode change happened either way.
#[derive(Debug, Serialize)]
struct CloudProjectsRevertedAudit {
    context: CloudAuditActor,
    /// Switched back by this attempt.
    projects_reverted: usize,
    /// Switched back since the disconnect was first attempted, as the link
    /// counts it: includes attempts that stopped at a later step.
    projects_reverted_since_first_attempt: usize,
    disconnect_completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_step: Option<&'static str>,
}

impl AuditOperation for CloudProjectsRevertedAudit {
    fn operation_type(&self) -> String {
        CLOUD_PROJECTS_REVERTED_TO_LOCAL.to_string()
    }
    fn user_id(&self) -> Option<i32> {
        self.context.user_id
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

const CLOUD_PROJECTS_REVERTED_TO_LOCAL: &str = "cloud.telemetry.projects_reverted_to_local";

/// `cloud.backup_schedules.released`: a disconnect attempt stopped the backup
/// schedules targeting the managed destination (deleted the ones enrollment
/// created, disabled the operator's). Written whether the disconnect then
/// completed or stopped at a later step: the schedules stay changed.
#[derive(Debug, Serialize)]
struct CloudBackupSchedulesReleasedAudit {
    context: CloudAuditActor,
    deleted_schedule_ids: Vec<i32>,
    disabled_schedule_ids: Vec<i32>,
    disconnect_completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_step: Option<&'static str>,
}

const CLOUD_BACKUP_SCHEDULES_RELEASED: &str = "cloud.backup_schedules.released";

impl AuditOperation for CloudBackupSchedulesReleasedAudit {
    fn operation_type(&self) -> String {
        CLOUD_BACKUP_SCHEDULES_RELEASED.to_string()
    }
    fn user_id(&self) -> Option<i32> {
        self.context.user_id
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

fn problem(error: CloudServiceError) -> Problem {
    if let CloudServiceError::DisconnectIncomplete {
        progress,
        failed_step,
        source,
    } = &error
    {
        let status = problem_status(source);
        let cause = if status.is_server_error() {
            tracing::error!(%error, http_status = status.as_u16(), "Cloud disconnect stopped after it had changed something");
            "Check the server logs for details.".to_string()
        } else {
            source.to_string()
        };
        // A continuous archive still writing to the managed destination is
        // the operator's to repoint first. Otherwise, once the credential is
        // forgotten the disconnect happened; a retry would only answer "not
        // linked".
        let pinned = archive_pinned_service_ids(source);
        let action = if !pinned.is_empty() {
            "repoint_continuous_archive"
        } else if progress.link_disconnected {
            "none"
        } else {
            "retry_disconnect"
        };
        return ErrorBuilder::new(status)
            .type_("https://temps.sh/probs/cloud-disconnect-incomplete")
            .title("Disconnect Incomplete")
            .detail(format!(
                "Disconnect stopped while {failed_step}, after {}. {cause}",
                progress.describe()
            ))
            .value("error_code", "CLOUD_DISCONNECT_INCOMPLETE")
            .value("projects_reverted", progress.projects_reverted)
            .value(
                "deleted_backup_schedule_ids",
                progress.released_backup_schedules.deleted.clone(),
            )
            .value(
                "disabled_backup_schedule_ids",
                progress.released_backup_schedules.disabled.clone(),
            )
            .value("link_disconnected", progress.link_disconnected)
            .value("failed_step", failed_step)
            .value("archive_pinned_service_ids", pinned)
            .value("action", action)
            .build();
    }
    if let CloudServiceError::ManagedBackupDestinationArchivePinned {
        s3_source_id,
        service_ids,
    } = &error
    {
        return ErrorBuilder::new(StatusCode::CONFLICT)
            .type_("https://temps.sh/probs/cloud-backup-destination-archive-pinned")
            .title("Repoint Continuous Archives First")
            .detail(error.to_string())
            .value("error_code", "CLOUD_BACKUP_DESTINATION_ARCHIVE_PINNED")
            .value("s3_source_id", s3_source_id)
            .value("archive_pinned_service_ids", service_ids.clone())
            .value("action", "repoint_continuous_archive")
            .build();
    }
    // Linking to another organization while linked is the operator's to fix,
    // and the console needs both organizations and the way out, not prose
    // alone. Never a credential: only the two organization ids.
    if let CloudServiceError::Client(
        temps_cloud_client::CloudError::LinkedToDifferentOrganization {
            linked_tenant_id,
            requested_tenant_id,
        },
    ) = &error
    {
        return ErrorBuilder::new(StatusCode::CONFLICT)
            .type_("https://temps.sh/probs/cloud-link-organization-change")
            .title("Disconnect from Cloud First")
            .detail(error.to_string())
            .value("error_code", "CLOUD_LINKED_TO_DIFFERENT_ORGANIZATION")
            .value("linked_organization_id", linked_tenant_id)
            .value("requested_organization_id", requested_tenant_id)
            .value("action", "disconnect")
            .build();
    }
    let status = problem_status(&error);
    let detail = if status.is_server_error() {
        tracing::error!(%error, http_status = status.as_u16(), "managed control-plane request failed");
        "Managed control-plane operation could not be completed. Check the server logs for details."
            .to_string()
    } else {
        error.to_string()
    };
    ErrorBuilder::new(status)
        .type_("https://temps.sh/probs/cloud-link")
        .title("Managed control plane error")
        .detail(detail)
        .build()
}

/// The services whose continuous archive kept the disconnect from removing
/// the managed backup destination, if that is why it stopped.
fn archive_pinned_service_ids(error: &CloudServiceError) -> Vec<i32> {
    match error {
        CloudServiceError::ManagedBackupDestinationArchivePinned { service_ids, .. } => {
            service_ids.clone()
        }
        _ => Vec::new(),
    }
}

fn problem_status(error: &CloudServiceError) -> StatusCode {
    match error {
        // Answered with its own metadata in `problem`; the status is the
        // failed step's.
        CloudServiceError::DisconnectIncomplete { source, .. } => problem_status(source),
        CloudServiceError::Client(temps_cloud_client::CloudError::EnrollmentRefused { .. }) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        // Answered above with its own metadata; kept here so the match stays
        // exhaustive and a new variant cannot fall through unmapped.
        CloudServiceError::Client(
            temps_cloud_client::CloudError::LinkedToDifferentOrganization { .. },
        ) => StatusCode::CONFLICT,
        // A disconnect stopped because the local database could not switch
        // Cloud-primary projects back; nothing was revoked, and it can be
        // retried.
        CloudServiceError::Client(
            temps_cloud_client::CloudError::Unreachable { .. }
            | temps_cloud_client::CloudError::BackupUploadIdleTimeout { .. }
            | temps_cloud_client::CloudError::TelemetryFallbackFailed { .. },
        ) => StatusCode::SERVICE_UNAVAILABLE,
        CloudServiceError::Client(temps_cloud_client::CloudError::CredentialRejected) => {
            StatusCode::UNAUTHORIZED
        }
        CloudServiceError::Client(
            temps_cloud_client::CloudError::NotEnrolled
            | temps_cloud_client::CloudError::LinkStateUnreadable { .. }
            | temps_cloud_client::CloudError::ConfigurationBlocked { .. },
        ) => StatusCode::CONFLICT,
        CloudServiceError::Client(temps_cloud_client::CloudError::FeatureDisabled { .. }) => {
            StatusCode::CONFLICT
        }
        // The operator repoints the archive, then retries.
        CloudServiceError::ManagedBackupDestinationArchivePinned { .. } => StatusCode::CONFLICT,
        // The reason is the operator's to act on ("Cloud did not answer the
        // plan's retention", "backup plugin not enabled"), so it is returned
        // rather than hidden behind a 500.
        CloudServiceError::ManagedBackupSchedule(
            temps_core::ManagedBackupScheduleError::Lookup { .. }
            | temps_core::ManagedBackupScheduleError::Create { .. }
            | temps_core::ManagedBackupScheduleError::Release { .. },
        ) => StatusCode::CONFLICT,
        CloudServiceError::ManagedBackupAdminRequired
        | CloudServiceError::ManagedBackupSchedule(
            temps_core::ManagedBackupScheduleError::NotAuthorized { .. },
        ) => StatusCode::FORBIDDEN,
        CloudServiceError::Client(
            temps_cloud_client::CloudError::Rejected { .. }
            | temps_cloud_client::CloudError::RouteUnavailable { .. }
            | temps_cloud_client::CloudError::InvalidAcknowledgement { .. }
            | temps_cloud_client::CloudError::InvalidBackupTarget { .. },
        ) => StatusCode::BAD_GATEWAY,
        CloudServiceError::Configuration(_)
        | CloudServiceError::InvalidBackend { .. }
        | CloudServiceError::State(_)
        | CloudServiceError::Database(_)
        | CloudServiceError::ManagedBackupCredential(_)
        | CloudServiceError::ConsoleOidcProvisioning(_)
        | CloudServiceError::ConsoleOidcUnavailable
        | CloudServiceError::Client(
            temps_cloud_client::CloudError::InvalidBackendUrl { .. }
            | temps_cloud_client::CloudError::ClientConfiguration { .. },
        ) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[utoipa::path(get, path = "/cloud/capability", tag = "Cloud", responses((status = 200, body = CloudCapability)), security(("bearer_auth" = [])))]
async fn get_cloud_capability(
    RequireAuth(auth): RequireAuth,
    State(state): State<CloudState>,
) -> Result<Json<CloudCapability>, Problem> {
    permission_guard!(auth, SettingsRead);
    Ok(Json(state.service.capability().await))
}

#[utoipa::path(get, path = "/cloud/status", tag = "Cloud", responses((status = 200, body = CloudStatus)), security(("bearer_auth" = [])))]
async fn get_cloud_status(
    RequireAuth(auth): RequireAuth,
    State(state): State<CloudState>,
) -> Result<Json<CloudStatus>, Problem> {
    permission_guard!(auth, SettingsRead);
    state.service.status().await.map(Json).map_err(problem)
}

#[utoipa::path(get, path = "/cloud/ai/capability", tag = "Cloud", responses((status = 200, body = CloudAiCapability)), security(("bearer_auth" = [])))]
async fn get_cloud_ai_capability(
    RequireAuth(auth): RequireAuth,
    State(state): State<CloudState>,
) -> Result<Json<CloudAiCapability>, Problem> {
    permission_guard!(auth, SettingsRead);
    state
        .service
        .ai_capability()
        .await
        .map(Json)
        .map_err(problem)
}

#[utoipa::path(patch, path = "/cloud/features", tag = "Cloud", request_body = CloudFeatureSwitchesRequest, responses((status = 200, body = CloudStatus)), security(("bearer_auth" = [])))]
async fn update_cloud_features(
    RequireAuth(auth): RequireAuth,
    State(state): State<CloudState>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CloudFeatureSwitchesRequest>,
) -> Result<Json<CloudStatus>, Problem> {
    permission_guard!(auth, SettingsWrite);
    if let Some(enabled) = request.backups_enabled {
        permission_guard!(auth, BackupsWrite);
        if enabled {
            permission_guard!(auth, BackupsCreate);
        }
        require_managed_schedule_admin(&auth)?;
    }
    if request.notifications_enabled == Some(true) {
        permission_guard!(auth, NotificationProvidersWrite);
        permission_guard!(auth, NotificationProvidersCreate);
    }
    let previous = state.service.feature_switches();
    let result = state
        .service
        .patch_feature_switches(
            request.telemetry_enabled,
            request.backups_enabled,
            request.notifications_enabled,
            request.console_access_enabled,
            temps_core::BackupScheduleAuthority::from_instance_admin(auth.is_instance_admin()),
        )
        .await
        .map_err(problem)?;
    let switches = state.service.feature_switches();
    audit(
        &state,
        &auth,
        &metadata,
        "CLOUD_FEATURES_UPDATED",
        Some(previous),
        Some(switches),
    )
    .await;
    Ok(Json(result))
}

#[utoipa::path(post, path = "/cloud/enroll", tag = "Cloud", request_body = EnrollCloudRequest, responses((status = 200, body = CloudStatus)), security(("bearer_auth" = [])))]
async fn enroll_cloud(
    RequireAuth(auth): RequireAuth,
    State(state): State<CloudState>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<EnrollCloudRequest>,
) -> Result<Json<CloudStatus>, Problem> {
    permission_guard!(auth, SettingsWrite);
    if request.enrollment_code.trim().is_empty() {
        return Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .detail("Enrollment code cannot be empty")
            .build());
    }
    let (result, backup_outcome, enrollment) = state
        .service
        .enroll(&request.enrollment_code, enrollment_backup_authority(&auth))
        .await
        .map_err(problem)?;
    record_enrollment_audit(
        state.audit.as_ref(),
        CloudEnrollmentActor::Operator(audit_context(&auth, &metadata)),
        &backup_outcome,
    )
    .await;

    // ADR-042 P3: the telemetry activation the customer just paid for, started
    // here for the same reason the managed backup source above is provisioned
    // here — enrollment already has automatic side effects, and this is one of
    // them (ADR-042, Finding 4).
    //
    // The handle is dropped, not awaited: dropping it detaches the task rather
    // than cancelling it, which is exactly the fire-and-forget semantics the ADR
    // requires. It is returned at all so a test can join it deterministically.
    let _activation = if may_start_activation(&auth, enrollment.kind) {
        start_telemetry_activation(
            state.activation.clone(),
            enrollment.credential_issued_at,
            state.audit.clone(),
            AuditContext {
                user_id: auth.user_id(),
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
        )
    } else {
        None
    };

    Ok(Json(result))
}

/// Enrollment can create a destination and a global schedule, or update an
/// existing one. An administrator using a restricted key still needs both
/// grants. The service allows a settings-only enrollment without backups.
fn enrollment_backup_authority(
    auth: &temps_auth::AuthContext,
) -> temps_core::BackupScheduleAuthority {
    use temps_auth::Permission;
    temps_core::BackupScheduleAuthority::from_instance_admin(
        auth.is_instance_admin()
            && auth.has_permission(&Permission::BackupsWrite)
            && auth.has_permission(&Permission::BackupsCreate),
    )
}

/// Whether *this* enrollment, by *this* principal, may auto-start a spend.
///
/// Two independent gates, and both are on the side effect rather than on
/// `POST /cloud/enroll` itself. Enrollment predates the activation and has
/// callers with nothing to do with telemetry — tightening the endpoint's
/// contract would break them to fix a problem that lives entirely in the thing
/// enrollment now triggers.
///
/// # 1. Only an enrollment that establishes a link
///
/// `CloudLink::enroll` deliberately overwrites the credential on an
/// already-linked instance, because that is how an operator recovers from
/// `CredentialRejected`. Firing an activation on every successful enroll
/// therefore means a routine re-authentication silently re-activates every
/// project the operator left in `local` mode after the first activation —
/// undoing a deliberate decision, at the operator's expense, with nothing on
/// screen saying it happened. A re-enrollment to the same tenant is not a
/// purchase.
///
/// # 2. Only a principal who runs the instance
///
/// The operator path to the same engine requires `OtelWrite` **and**
/// [`is_instance_admin`](temps_auth::AuthContext::is_instance_admin), because
/// switching every project's telemetry to Cloud and shipping its history is
/// instance-wide by construction. A `SettingsWrite` holder reaching the same
/// spend through the enroll endpoint would make the confirmed path's bar
/// decorative. The backup authorization check is separate. A qualified
/// administrator can start telemetry activation from the status card.
fn may_start_activation(
    auth: &temps_auth::AuthContext,
    enrollment: temps_cloud_client::EnrollmentKind,
) -> bool {
    if !enrollment.establishes_new_link() {
        tracing::info!(
            enrollment = enrollment.as_str(),
            "Temps Cloud enrollment re-authenticated an existing link to the same tenant; no \
             telemetry activation was queued, because the projects this instance keeps storing \
             locally were a deliberate choice made after the first activation. Activate more \
             projects from Settings -> Temps Cloud."
        );
        return false;
    }
    if !auth.is_instance_admin() {
        tracing::info!(
            enrollment = enrollment.as_str(),
            user_role = %auth.effective_role,
            "Temps Cloud enrollment succeeded but no telemetry activation was queued: starting \
             one switches every local project's spans to Temps Cloud and ships their history at \
             this instance's expense, which is restricted to an instance administrator. An \
             administrator can start it from Settings -> Temps Cloud."
        );
        return false;
    }
    true
}

/// Kick off the purchase-triggered activation without holding the response.
///
/// # Why this is spawned and not awaited
///
/// ADR-042 names the risk directly: *"a bug in job creation could fail an
/// enrollment. Job creation must be fire-and-forget with respect to enroll's
/// response."* Two things follow, and both need the spawn:
///
/// 1. **No error may escape.** Every outcome — a refused job, a database
///    failure, an audit write that fails — is logged here and goes no further.
///    By the time this runs, the enrollment has already succeeded; failing it
///    retroactively would leave a customer who has paid for Temps Cloud looking
///    at an error, with the link nevertheless established.
/// 2. **No latency may escape either.** The work estimates every local project
///    in turn — an exact `count_spans_window` plus a 1,000-span projection each.
///    Awaiting that on an instance with forty projects would make `POST
///    /cloud/enroll` appear to hang at the exact moment a customer is watching
///    it most closely.
///
/// The job's own state is not lost by being detached: it is a row in
/// `cloud_telemetry_bulk_jobs` the moment it is created, the worker picks it up
/// from there, and the activation status card renders it. If this task dies
/// before creating one, nothing was queued and the card offers the operator
/// path's button — which is the honest state, not a silent one.
fn start_telemetry_activation(
    activation: Option<Arc<dyn CloudTelemetryActivationTrigger>>,
    authorized_credential_issued_at: chrono::DateTime<chrono::Utc>,
    audit_logger: Arc<dyn AuditLogger>,
    context: AuditContext,
) -> Option<tokio::task::JoinHandle<()>> {
    let Some(activation) = activation else {
        // No OTel plugin, or no local span source: there is no history to ship
        // and nothing to switch. Debug rather than warn — this is a valid build,
        // not a misconfiguration.
        tracing::debug!(
            "no Cloud telemetry activation trigger is registered; enrollment linked the \
             instance without queueing an activation"
        );
        return None;
    };

    Some(tokio::spawn(async move {
        let outcome = match activation
            .start_purchase_activation(authorized_credential_issued_at)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                // The enrollment stands. The activation's failure surfaces on
                // the Cloud telemetry status card, which shows no running job
                // and offers the operator-path button — so the customer can
                // start it themselves rather than being stuck.
                tracing::error!(
                    %error,
                    "Temps Cloud enrollment succeeded but the telemetry activation could not be \
                     queued. Projects were not switched and no history was shipped; start the \
                     activation from Settings -> Temps Cloud."
                );
                return;
            }
        };

        let started = match outcome {
            TelemetryActivationOutcome::Started(started) => started,
            TelemetryActivationOutcome::Skipped(TelemetryActivationSkipped::NoLocalProjects) => {
                tracing::info!(
                    "Temps Cloud enrollment queued no telemetry activation: every project on \
                     this instance already writes its spans to Temps Cloud, or there are no \
                     projects yet. New projects can be activated from Settings -> Temps Cloud."
                );
                return;
            }
            TelemetryActivationOutcome::Skipped(TelemetryActivationSkipped::NotConfigured {
                reason,
                setup_path,
            }) => {
                tracing::info!(
                    setup_path = setup_path.as_deref().unwrap_or("-"),
                    "Temps Cloud enrollment queued no telemetry activation: {reason}"
                );
                return;
            }
            TelemetryActivationOutcome::Skipped(TelemetryActivationSkipped::AlreadyActive {
                batch_id,
            }) => {
                tracing::info!(
                    %batch_id,
                    "Temps Cloud enrollment queued no telemetry activation: one is already \
                     running. This instance may have exactly one Cloud submission in flight."
                );
                return;
            }
        };

        tracing::info!(
            batch_id = %started.batch_id,
            projects = started.project_count(),
            estimated_spans = started.estimated_spans,
            estimated_bytes = started.estimated_bytes,
            "Temps Cloud enrollment queued a telemetry activation for every project still \
             storing spans on this instance"
        );

        let event = CloudTelemetryActivationStartedAudit {
            context,
            batch_id: started.batch_id.clone(),
            trigger: "purchase",
            project_count: started.project_count(),
            project_ids: started.project_ids,
            estimated_spans: started.estimated_spans,
            estimated_bytes: started.estimated_bytes,
            window_from: started.window_from,
            window_to: started.window_to,
        };
        // Audit failures never fail the operation they describe — and here the
        // operation is already queued and about to spend money, so failing it
        // is not even available.
        if let Err(error) = audit_logger.create_audit_log(&event).await {
            tracing::error!(
                %error,
                batch_id = %started.batch_id,
                "failed to record the cloud.telemetry_activation.started audit event; the \
                 activation is running and its spend is still recorded on the job row"
            );
        }
    }))
}

#[utoipa::path(
    post,
    path = "/cloud/backups/source/reconcile",
    tag = "Cloud",
    responses((status = 200, body = ManagedBackupSetup)),
    security(("bearer_auth" = []))
)]
async fn reconcile_cloud_backup_source(
    RequireAuth(auth): RequireAuth,
    State(state): State<CloudState>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<Json<ManagedBackupSetup>, Problem> {
    permission_guard!(auth, SettingsWrite);
    permission_guard!(auth, BackupsWrite);
    permission_guard!(auth, BackupsCreate);
    require_managed_schedule_admin(&auth)?;
    let result = state
        .service
        .reconcile_managed_backup_source(temps_core::BackupScheduleAuthority::from_instance_admin(
            auth.is_instance_admin(),
        ))
        .await
        .map_err(problem)?;
    audit(
        &state,
        &auth,
        &metadata,
        "CLOUD_BACKUP_SOURCE_RECONCILED",
        None,
        None,
    )
    .await;
    Ok(Json(result))
}

/// The managed schedule backs up every database and the control plane, so
/// `settings:write` + `backups:write` is not enough on its own: a
/// `Role::Custom` user or API key holding both could otherwise provision it
/// (NV1). Deployment tokens are refused outright. The service re-checks.
fn require_managed_schedule_admin(auth: &temps_auth::AuthContext) -> Result<(), Problem> {
    deny_deployment_token!(auth);
    if auth.is_instance_admin() {
        return Ok(());
    }
    tracing::error!(
        user_id = auth.user_id(),
        user_role = %auth.effective_role,
        "non-admin caller denied managing Temps Cloud backups"
    );
    Err(ErrorBuilder::new(StatusCode::FORBIDDEN)
        .title("Instance Administrator Required")
        .detail(
            "Only an instance administrator may manage Temps Cloud backups for all \
             databases and the control plane",
        )
        .value("user_role", auth.effective_role.to_string())
        .build())
}

/// Create the nightly schedule for the Temps Cloud destination unless one
/// already targets it (ADR-044). Answers the same shape as the reconcile so
/// the console can swap it into the status it already holds.
#[utoipa::path(
    post,
    path = "/cloud/backups/schedule/ensure",
    tag = "Cloud",
    responses(
        (status = 200, description = "The managed destination's setup with the schedule that targets it, created when none did", body = ManagedBackupSetup),
        (status = 401, description = "Authentication required", body = temps_core::ProblemDetails),
        (status = 403, description = "Insufficient permissions, a deployment token, or a caller that is not an instance administrator: the schedule backs up every database and the control plane", body = temps_core::ProblemDetails),
        (status = 409, description = "No schedule could be set up; the detail says why (Cloud did not answer the plan's retention, the backup plugin is not enabled)", body = temps_core::ProblemDetails),
        (status = 500, description = "Database or link state failure", body = temps_core::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
async fn ensure_cloud_backup_schedule(
    RequireAuth(auth): RequireAuth,
    State(state): State<CloudState>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<Json<ManagedBackupSetup>, Problem> {
    permission_guard!(auth, SettingsWrite);
    permission_guard!(auth, BackupsWrite);
    permission_guard!(auth, BackupsCreate);
    require_managed_schedule_admin(&auth)?;
    let result = state
        .service
        .ensure_managed_backup_schedule(temps_core::BackupScheduleAuthority::from_instance_admin(
            auth.is_instance_admin(),
        ))
        .await
        .map_err(problem)?;
    audit(
        &state,
        &auth,
        &metadata,
        "CLOUD_BACKUP_SCHEDULE_ENSURED",
        None,
        None,
    )
    .await;
    Ok(Json(result))
}

#[utoipa::path(delete, path = "/cloud", tag = "Cloud", responses((status = 200, body = CloudStatus), (status = 409, description = "Not linked, or a service's continuous archive still writes to the managed backup destination: repoint it (`archive_pinned_service_ids`), then retry", body = temps_core::ProblemDetails)), security(("bearer_auth" = [])))]
async fn disconnect_cloud(
    RequireAuth(auth): RequireAuth,
    State(state): State<CloudState>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<Json<CloudStatus>, Problem> {
    permission_guard!(auth, SettingsWrite);
    // Disconnect disables operator schedules and deletes managed schedules.
    permission_guard!(auth, BackupsWrite);
    permission_guard!(auth, BackupsDelete);
    require_managed_schedule_admin(&auth)?;
    // On a task of its own, awaited here: a client that disconnects (or a
    // proxy that times out) drops this handler's future, and a disconnect
    // cut short there would keep the changes it had already committed (the
    // projects moved to local storage, the schedules released, the console
    // provider revoked) without auditing them.
    let task = tokio::spawn(disconnect_and_audit(state, auth, metadata));
    match task.await {
        Ok(result) => result.map(Json).map_err(problem),
        Err(join_error) => {
            tracing::error!(%join_error, "Cloud disconnect task did not complete");
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .type_("https://temps.sh/probs/cloud-disconnect-incomplete")
                .title("Disconnect Did Not Complete")
                .detail(format!(
                    "The Cloud disconnect did not complete: {join_error}. Check the Cloud \
                     status and retry the disconnect."
                ))
                .value("error_code", "CLOUD_DISCONNECT_INCOMPLETE")
                .build())
        }
    }
}

/// Disconnect and audit everything it changed, whether it completed or
/// stopped partway. Runs to the end even when nobody waits for it, so it logs
/// its own failure.
async fn disconnect_and_audit(
    state: CloudState,
    auth: temps_auth::AuthContext,
    metadata: RequestMetadata,
) -> Result<CloudStatus, CloudServiceError> {
    let disconnected = match state
        .service
        .disconnect(temps_core::BackupScheduleAuthority::from_instance_admin(
            auth.is_instance_admin(),
        ))
        .await
    {
        Ok(disconnected) => disconnected,
        Err(error) => {
            tracing::warn!(%error, "Cloud disconnect failed");
            // Stopped after changing something: what it changed persisted,
            // so it is audited although the request failed.
            if let CloudServiceError::DisconnectIncomplete {
                progress,
                failed_step,
                ..
            } = &error
            {
                audit_disconnect_progress(&state, &auth, &metadata, progress, Some(*failed_step))
                    .await;
            }
            return Err(error);
        }
    };
    audit_projects_reverted(
        &state,
        &auth,
        &metadata,
        disconnected.reverted_by_this_attempt,
        disconnected.projects_reverted,
        true,
        None,
    )
    .await;
    audit_released_schedules(
        &state,
        &auth,
        &metadata,
        &disconnected.released_backup_schedules,
        true,
        None,
    )
    .await;
    let crate::Disconnected {
        status: result,
        backup_credential_revoked,
        console_oidc_revoked,
        ..
    } = disconnected;
    audit(
        &state,
        &auth,
        &metadata,
        "CLOUD_LINK_DISCONNECTED",
        None,
        None,
    )
    .await;
    if backup_credential_revoked {
        audit(
            &state,
            &auth,
            &metadata,
            "cloud.backup_credential.revoked",
            None,
            None,
        )
        .await;
    }
    if console_oidc_revoked {
        audit(
            &state,
            &auth,
            &metadata,
            "cloud.console_oidc_provider.revoked",
            None,
            None,
        )
        .await;
    }
    Ok(result)
}

/// Audit what a disconnect that stopped partway had already changed: the
/// projects it switched back to local storage, the console provider it
/// revoked, and the disconnect itself when only cleanup after it failed.
async fn audit_disconnect_progress(
    state: &CloudState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
    progress: &crate::DisconnectProgress,
    failed_step: Option<&'static str>,
) {
    audit_projects_reverted(
        state,
        auth,
        metadata,
        progress.reverted_by_this_attempt,
        progress.projects_reverted,
        progress.link_disconnected,
        failed_step,
    )
    .await;
    audit_released_schedules(
        state,
        auth,
        metadata,
        &progress.released_backup_schedules,
        progress.link_disconnected,
        failed_step,
    )
    .await;
    if progress.link_disconnected {
        audit(state, auth, metadata, "CLOUD_LINK_DISCONNECTED", None, None).await;
    }
    if progress.console_oidc_revoked {
        audit(
            state,
            auth,
            metadata,
            "cloud.console_oidc_provider.revoked",
            None,
            None,
        )
        .await;
    }
}

/// Audit the projects a disconnect attempt switched back to local storage,
/// with the link's count since the first attempt. Nothing for a stopped
/// attempt that switched none (an earlier attempt switched and audited
/// them); a completed disconnect records the total whenever there is one.
async fn audit_projects_reverted(
    state: &CloudState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
    projects_reverted: usize,
    projects_reverted_since_first_attempt: usize,
    disconnect_completed: bool,
    failed_step: Option<&'static str>,
) {
    if projects_reverted == 0
        && !(disconnect_completed && projects_reverted_since_first_attempt > 0)
    {
        return;
    }
    let event = CloudProjectsRevertedAudit {
        context: CloudEnrollmentActor::Operator(audit_context(auth, metadata)).into(),
        projects_reverted,
        projects_reverted_since_first_attempt,
        disconnect_completed,
        failed_step,
    };
    if let Err(error) = state.audit.create_audit_log(&event).await {
        tracing::error!(
            %error,
            action = CLOUD_PROJECTS_REVERTED_TO_LOCAL,
            "failed to record managed control-plane audit event"
        );
    }
}

/// Audit the backup schedules a disconnect attempt deleted or disabled;
/// nothing when it released none.
async fn audit_released_schedules(
    state: &CloudState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
    released: &temps_core::ReleasedManagedBackupSchedules,
    disconnect_completed: bool,
    failed_step: Option<&'static str>,
) {
    if released.deleted.is_empty() && released.disabled.is_empty() {
        return;
    }
    let event = CloudBackupSchedulesReleasedAudit {
        context: CloudEnrollmentActor::Operator(audit_context(auth, metadata)).into(),
        deleted_schedule_ids: released.deleted.clone(),
        disabled_schedule_ids: released.disabled.clone(),
        disconnect_completed,
        failed_step,
    };
    if let Err(error) = state.audit.create_audit_log(&event).await {
        tracing::error!(
            %error,
            action = CLOUD_BACKUP_SCHEDULES_RELEASED,
            "failed to record managed control-plane audit event"
        );
    }
}

fn audit_context(auth: &temps_auth::AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

async fn audit(
    state: &CloudState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
    action: &'static str,
    previous_features: Option<CloudFeatureSwitches>,
    new_features: Option<CloudFeatureSwitches>,
) {
    write_cloud_link_audit(
        state.audit.as_ref(),
        CloudEnrollmentActor::Operator(audit_context(auth, metadata)),
        action,
        previous_features,
        new_features,
    )
    .await;
}

async fn write_cloud_link_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    action: &'static str,
    previous_features: Option<CloudFeatureSwitches>,
    new_features: Option<CloudFeatureSwitches>,
) {
    let event = CloudLinkAudit {
        context: actor.into(),
        action,
        previous_features: previous_features.map(Into::into),
        new_features: new_features.map(Into::into),
    };
    if let Err(error) = audit.create_audit_log(&event).await {
        tracing::error!(%error, action, "failed to record managed control-plane audit event");
    }
}

/// The audit records a successful [`CloudService::enroll`] must leave behind,
/// whoever triggered it: `CLOUD_LINK_CONNECTED` for the persisted Cloud
/// credential, plus one of the `cloud.backup_credential.*` events when the
/// enrollment also provisioned managed-backup state.
///
/// Lives here rather than inline in `enroll_cloud` so the unattended
/// first-boot path in `temps-cli` (`TEMPS_CLOUD_ENROLLMENT_CODE`) records
/// exactly the same trail as an operator does -- an enrollment that persists
/// a credential without an audit row is not an acceptable outcome on either
/// path. Failures to write the audit row are logged, never propagated: the
/// enrollment itself has already succeeded.
pub async fn record_enrollment_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    backup_outcome: &ManagedBackupOutcome,
) {
    record_link_connected_audit(audit, actor.clone()).await;
    record_backup_outcome_audit(audit, actor, backup_outcome).await;
}

/// The `CLOUD_LINK_CONNECTED` half of [`record_enrollment_audit`]: write it
/// the moment [`CloudService::enroll_link`] returns, before any further
/// network round-trip, so a persisted credential is never left without its
/// audit row.
pub async fn record_link_connected_audit(audit: &dyn AuditLogger, actor: CloudEnrollmentActor) {
    write_cloud_link_audit(audit, actor, "CLOUD_LINK_CONNECTED", None, None).await;
}

/// `CLOUD_BACKEND_URL_BOOTSTRAPPED` — written when the `TEMPS_CLOUD_BACKEND_URL`
/// one-shot bootstrap input persists a non-default `cloud.backend_url` before
/// the unattended enrollment it enables runs. A distinct event from
/// `CLOUD_LINK_CONNECTED`: this one records a *configuration* change (which
/// Cloud tenant this instance will ever talk to), separately from the
/// credential the enrollment that follows may or may not establish. Only ever
/// written with [`CloudEnrollmentActor::UnattendedBootstrap`] today -- there
/// is no operator-facing way to set this field yet -- but takes the actor
/// like every other Cloud audit event so that changes if one is added.
#[derive(Debug, Serialize)]
struct CloudBackendUrlBootstrappedAudit {
    context: CloudAuditActor,
    backend_url: String,
}

impl AuditOperation for CloudBackendUrlBootstrappedAudit {
    fn operation_type(&self) -> String {
        "CLOUD_BACKEND_URL_BOOTSTRAPPED".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        self.context.user_id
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

pub async fn record_backend_url_bootstrapped_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    backend_url: &str,
) {
    let event = CloudBackendUrlBootstrappedAudit {
        context: actor.into(),
        backend_url: backend_url.to_string(),
    };
    if let Err(error) = audit.create_audit_log(&event).await {
        tracing::error!(
            %error,
            backend_url,
            "failed to record CLOUD_BACKEND_URL_BOOTSTRAPPED audit event"
        );
    }
}

/// The managed-backup half of [`record_enrollment_audit`]: one of the
/// `cloud.backup_credential.*` events when
/// [`CloudService::provision_managed_backups_after_enrollment`] changed
/// persistent state, nothing otherwise.
pub async fn record_backup_outcome_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    backup_outcome: &ManagedBackupOutcome,
) {
    match backup_outcome {
        ManagedBackupOutcome::Provisioned => {
            write_cloud_link_audit(audit, actor, "cloud.backup_credential.issued", None, None)
                .await;
        }
        // A distinct, loud action name: this should never happen under a
        // correct backend tenant->bucket contract (see the doc comment on
        // this variant). Full detail (both bucket names) is already in the
        // server log via the `tracing::error!` in `provision_managed_backup_source`;
        // the audit trail just needs to make clear this run differs from a
        // routine rotation, since it means backups may have been orphaned.
        ManagedBackupOutcome::ProvisionedBucketChanged { .. } => {
            write_cloud_link_audit(
                audit,
                actor,
                "cloud.backup_credential.bucket_changed",
                None,
                None,
            )
            .await;
        }
        ManagedBackupOutcome::NotConfigured { .. } | ManagedBackupOutcome::Unavailable(_) => {}
    }
}

/// Audit action recorded when the `<TEMPS_DATA_DIR>/cloud-oidc.json`
/// first-boot bootstrap file (ADR-045 §4) is consumed: the sibling of
/// `CLOUD_LINK_CONNECTED` for the managed console-access OIDC provider.
pub const CLOUD_CONSOLE_OIDC_BOOTSTRAPPED: &str = "CLOUD_CONSOLE_OIDC_BOOTSTRAPPED";

/// Audit action recorded when consuming `cloud-oidc.json` turned
/// `cloud.console_access_enabled` on (ADR-045 Amendment 1). It carries the
/// full before/after feature switches, like `CLOUD_FEATURES_UPDATED`, so the
/// consent change is attributable to the bootstrap and not to an operator.
pub const CLOUD_CONSOLE_ACCESS_ENABLED_BY_BOOTSTRAP: &str =
    "CLOUD_CONSOLE_ACCESS_ENABLED_BY_BOOTSTRAP";

/// Audit action recorded when consuming `cloud-oidc.json` turned
/// `cloud.telemetry_enabled` on: the file Temps Cloud drops on a hosted plane
/// asks for telemetry export, and its presence is the operator's consent (see
/// [`crate::TelemetryConsent`]). Carries the before/after feature switches.
pub const CLOUD_TELEMETRY_ENABLED_BY_BOOTSTRAP: &str = "CLOUD_TELEMETRY_ENABLED_BY_BOOTSTRAP";

/// Audit action recorded when consuming `cloud-oidc.json` *failed after
/// attempting to turn console access on*. The bootstrap as a whole failed, but
/// the settings row may have been written and the compensating write may have
/// failed too, so the attempt -- and whether it was undone -- is on record.
pub const CLOUD_CONSOLE_ACCESS_BOOTSTRAP_FAILED: &str = "CLOUD_CONSOLE_ACCESS_BOOTSTRAP_FAILED";

#[derive(Debug, Serialize)]
struct CloudConsoleAccessBootstrapFailedAudit {
    context: CloudAuditActor,
    action: &'static str,
    previous_features: CloudFeatureAuditValues,
    /// `false` = the settings row may still say console access is on.
    consent_restored: bool,
    /// `false` = the managed OIDC provider may still exist.
    provider_revoked: bool,
    reason: String,
}

impl AuditOperation for CloudConsoleAccessBootstrapFailedAudit {
    fn operation_type(&self) -> String {
        self.action.to_string()
    }
    fn user_id(&self) -> Option<i32> {
        self.context.user_id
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

/// Record a bootstrap that failed after it tried to switch console access on.
/// A no-op for [`ConsentTrace::Untouched`]: a failure that never reached the
/// consent write changed no consent, so there is nothing to audit beyond the
/// error log. Audit write failures are logged, never propagated.
pub async fn record_console_oidc_bootstrap_failure_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    consent: &ConsentTrace,
    reason: &str,
) {
    let ConsentTrace::WriteFailed {
        previous,
        restored,
        provider_revoked,
    } = consent
    else {
        return;
    };
    let event = CloudConsoleAccessBootstrapFailedAudit {
        context: actor.into(),
        action: CLOUD_CONSOLE_ACCESS_BOOTSTRAP_FAILED,
        previous_features: (*previous).into(),
        consent_restored: *restored,
        provider_revoked: *provider_revoked,
        reason: reason.to_string(),
    };
    if let Err(error) = audit.create_audit_log(&event).await {
        tracing::error!(
            %error,
            action = CLOUD_CONSOLE_ACCESS_BOOTSTRAP_FAILED,
            "failed to record console-access bootstrap failure audit event"
        );
    }
}

/// The `cloud-oidc.json` bootstrap file's audit shape. A dedicated struct
/// rather than reusing [`CloudLinkAudit`] because this event carries the
/// issuer and client id it provisioned -- context an operator needs to
/// confirm the right IdP was applied -- and, unlike every other Cloud audit
/// event here, never a `previous_features`/`new_features` pair. The client
/// secret is never included.
#[derive(Debug, Serialize)]
struct CloudConsoleOidcBootstrapAudit {
    context: CloudAuditActor,
    action: &'static str,
    issuer: String,
    client_id: String,
    /// Whether applying the file also turned remote-console consent on.
    console_access_enabled_by_bootstrap: bool,
}

impl AuditOperation for CloudConsoleOidcBootstrapAudit {
    fn operation_type(&self) -> String {
        self.action.to_string()
    }
    fn user_id(&self) -> Option<i32> {
        self.context.user_id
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

/// Record that this boot consumed the `cloud-oidc.json` bootstrap file and
/// applied the managed console-access OIDC provider it described, plus -- when
/// applying it turned remote-console consent on -- a second
/// [`CLOUD_CONSOLE_ACCESS_ENABLED_BY_BOOTSTRAP`] record with the before/after
/// feature switches. Called exactly once per successful application, from
/// `temps-cli`'s startup sequence (mirroring [`record_link_connected_audit`]
/// for `TEMPS_CLOUD_ENROLLMENT_CODE`). `issuer` and `client_id` are recorded so
/// an operator can confirm which IdP was applied; the client secret never
/// is. Failures to write an audit row are logged, never propagated: the
/// provider and the consent have already been persisted.
pub async fn record_console_oidc_bootstrap_outcome_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    issuer: &str,
    client_id: &str,
    consent: &ConsoleAccessConsent,
) {
    let actor_fields: CloudAuditActor = actor.clone().into();
    let event = CloudConsoleOidcBootstrapAudit {
        context: actor_fields,
        action: CLOUD_CONSOLE_OIDC_BOOTSTRAPPED,
        issuer: issuer.to_string(),
        client_id: client_id.to_string(),
        console_access_enabled_by_bootstrap: consent.was_granted(),
    };
    if let Err(error) = audit.create_audit_log(&event).await {
        tracing::error!(
            %error,
            action = CLOUD_CONSOLE_OIDC_BOOTSTRAPPED,
            "failed to record managed console-access OIDC bootstrap audit event"
        );
    }
    if let ConsoleAccessConsent::GrantedByBootstrap { previous, new } = consent {
        write_cloud_link_audit(
            audit,
            actor,
            CLOUD_CONSOLE_ACCESS_ENABLED_BY_BOOTSTRAP,
            Some(*previous),
            Some(*new),
        )
        .await;
    }
}

/// Record that the bootstrap file turned telemetry export on. Nothing is
/// written for the other [`crate::TelemetryConsent`] outcomes: they changed no
/// setting (a failed write is logged by the caller, and the settings
/// transaction it attempted either committed -- and the link then blocks
/// outbound -- or rolled back).
pub async fn record_telemetry_bootstrap_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    telemetry: &crate::TelemetryConsent,
) {
    if let crate::TelemetryConsent::GrantedByBootstrap { previous, new } = telemetry {
        write_cloud_link_audit(
            audit,
            actor,
            CLOUD_TELEMETRY_ENABLED_BY_BOOTSTRAP,
            Some(*previous),
            Some(*new),
        )
        .await;
    }
}

/// Audit action recorded when the address in the bootstrap file becomes
/// `external_url` (ADR-045 Amendment 3).
pub const CLOUD_EXTERNAL_URL_SUPPLIED: &str = "CLOUD_EXTERNAL_URL_SUPPLIED";

#[derive(Debug, Serialize)]
struct CloudExternalUrlSuppliedAudit {
    context: CloudAuditActor,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_url: Option<String>,
    new_url: String,
}

impl AuditOperation for CloudExternalUrlSuppliedAudit {
    fn operation_type(&self) -> String {
        CLOUD_EXTERNAL_URL_SUPPLIED.to_string()
    }
    fn user_id(&self) -> Option<i32> {
        self.context.user_id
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

/// Record that `external_url` became the address in the bootstrap file. Nothing
/// is written for the other outcomes: they changed no setting. A failure to
/// write the row is logged: the setting is already saved.
pub async fn record_external_url_bootstrap_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    external_url: &crate::SuppliedExternalUrl,
) {
    let crate::SuppliedExternalUrl::Applied { previous, url } = external_url else {
        return;
    };
    let event = CloudExternalUrlSuppliedAudit {
        context: actor.into(),
        previous_url: previous.clone(),
        new_url: url.clone(),
    };
    if let Err(error) = audit.create_audit_log(&event).await {
        tracing::error!(
            %error,
            new_url = %url,
            "failed to record CLOUD_EXTERNAL_URL_SUPPLIED audit event"
        );
    }
}

/// The Cloud routes.
///
/// `activation` is optional and has **no route of its own** — it is reachable
/// only from `POST /cloud/enroll`, which is the whole of ADR-042 §9's statement
/// that "the purchase-triggered job is created internally by the enroll path; it
/// has no public POST, because there is no caller for it other than enrollment
/// itself". Everything scoped and operator-initiated goes through
/// `POST /otel/cloud-telemetry/bulk-jobs` and its `plan_token`.
pub fn cloud_routes(
    service: Arc<CloudService>,
    audit: Arc<dyn AuditLogger>,
    activation: Option<Arc<dyn CloudTelemetryActivationTrigger>>,
) -> Router {
    Router::new()
        .route("/cloud/capability", get(get_cloud_capability))
        .route("/cloud/status", get(get_cloud_status))
        .route("/cloud/ai/capability", get(get_cloud_ai_capability))
        .route("/cloud/features", patch(update_cloud_features))
        .route(
            "/cloud/backups/source/reconcile",
            post(reconcile_cloud_backup_source),
        )
        .route(
            "/cloud/backups/schedule/ensure",
            post(ensure_cloud_backup_schedule),
        )
        .route("/cloud/enroll", post(enroll_cloud))
        .route("/cloud", delete(disconnect_cloud))
        .with_state(CloudState {
            service,
            audit,
            activation,
        })
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_cloud_capability,
        get_cloud_status,
        get_cloud_ai_capability,
        update_cloud_features,
        reconcile_cloud_backup_source,
        ensure_cloud_backup_schedule,
        enroll_cloud,
        disconnect_cloud
    ),
    components(schemas(
        CloudAiCapability,
        CloudCapability,
        CloudStatus,
        ManagedBackupSetup,
        temps_core::ManagedBackupSchedule,
        temps_core::ManagedBackupArchiveConflict,
        ManagedBackupSetupAction,
        ManagedBackupSetupStatus,
        CloudFeatureSwitchesRequest,
        EnrollCloudRequest
    ))
)]
pub struct CloudApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use temps_core::StartedTelemetryActivation;

    // ── ADR-042 P3: the enroll path's fire-and-forget activation ─────────

    /// Records every audit operation type it is handed, and can be told to fail.
    struct RecordingAudit {
        recorded: Mutex<Vec<String>>,
        fail: bool,
    }

    impl RecordingAudit {
        fn new(fail: bool) -> Arc<Self> {
            Arc::new(Self {
                recorded: Mutex::new(Vec::new()),
                fail,
            })
        }

        fn recorded(&self) -> Vec<String> {
            self.recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    #[temps_core::async_trait::async_trait]
    impl AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(operation.operation_type());
            if self.fail {
                return Err(temps_core::AuditError::write(
                    operation.operation_type(),
                    "audit store is unavailable",
                ));
            }
            Ok(())
        }
    }

    struct StubTrigger(Result<TelemetryActivationOutcome, &'static str>);

    #[temps_core::async_trait::async_trait]
    impl CloudTelemetryActivationTrigger for StubTrigger {
        async fn start_purchase_activation(
            &self,
            _authorized_credential_issued_at: chrono::DateTime<chrono::Utc>,
        ) -> Result<TelemetryActivationOutcome, Box<dyn std::error::Error + Send + Sync>> {
            match &self.0 {
                Ok(outcome) => Ok(outcome.clone()),
                Err(message) => Err(Box::<dyn std::error::Error + Send + Sync>::from(
                    message.to_string(),
                )),
            }
        }
    }

    fn context() -> AuditContext {
        AuditContext {
            user_id: 42,
            ip_address: Some("127.0.0.1".to_string()),
            user_agent: "test".to_string(),
        }
    }

    fn started() -> TelemetryActivationOutcome {
        TelemetryActivationOutcome::Started(StartedTelemetryActivation {
            batch_id: "6b1f9b6a-0000-4000-8000-000000000000".to_string(),
            project_ids: vec![4, 9],
            estimated_spans: 30_000,
            estimated_bytes: 7_500_000,
            window_from: "2026-06-04T00:00:00Z".to_string(),
            window_to: "2026-09-01T00:00:00Z".to_string(),
        })
    }

    #[tokio::test]
    async fn a_queued_activation_is_audited_with_the_job_id_and_what_it_will_cost() {
        let audit = RecordingAudit::new(false);
        let handle = start_telemetry_activation(
            Some(Arc::new(StubTrigger(Ok(started())))),
            chrono::Utc::now(),
            audit.clone(),
            context(),
        )
        .expect("a registered trigger must spawn");
        handle.await.expect("the activation task must not panic");

        assert_eq!(audit.recorded(), vec!["cloud.telemetry_activation.started"]);
    }

    #[tokio::test]
    async fn a_job_creation_failure_never_escapes_the_enrollment() {
        // ADR-042's stated risk, in one assertion: "a bug in job creation could
        // fail an enrollment". By the time this runs the enrollment has already
        // succeeded and its response has gone out, so an error here has nowhere
        // to go and must not try — it is logged and nothing is audited, because
        // nothing was queued.
        let audit = RecordingAudit::new(false);
        let handle = start_telemetry_activation(
            Some(Arc::new(StubTrigger(Err("the job store is unreachable")))),
            chrono::Utc::now(),
            audit.clone(),
            context(),
        )
        .expect("a registered trigger must spawn");

        handle
            .await
            .expect("a failed activation must not panic the task");
        assert!(
            audit.recorded().is_empty(),
            "nothing was queued, so nothing may claim an activation started"
        );
    }

    #[tokio::test]
    async fn an_audit_write_failure_does_not_stop_the_activation_that_is_already_running() {
        // CLAUDE.md's resilience rule, applied where it matters most: by this
        // point the job row exists and the worker is about to spend money.
        // Failing here could not undo that even if it tried.
        let audit = RecordingAudit::new(true);
        let handle = start_telemetry_activation(
            Some(Arc::new(StubTrigger(Ok(started())))),
            chrono::Utc::now(),
            audit.clone(),
            context(),
        )
        .expect("a registered trigger must spawn");

        handle
            .await
            .expect("an audit failure must not panic the task");
        assert_eq!(audit.recorded(), vec!["cloud.telemetry_activation.started"]);
    }

    #[tokio::test]
    async fn a_skipped_activation_audits_nothing_because_no_spend_was_authorized() {
        // Every skip is a state, not an event: no job exists, nothing will be
        // billed, and an audit row claiming an activation started would be false.
        for skipped in [
            TelemetryActivationSkipped::NoLocalProjects,
            TelemetryActivationSkipped::NotConfigured {
                reason: "telemetry export is switched off".to_string(),
                setup_path: Some("/settings/cloud".to_string()),
            },
            TelemetryActivationSkipped::AlreadyActive {
                batch_id: "6b1f9b6a-0000-4000-8000-000000000000".to_string(),
            },
        ] {
            let audit = RecordingAudit::new(false);
            let handle = start_telemetry_activation(
                Some(Arc::new(StubTrigger(Ok(
                    TelemetryActivationOutcome::Skipped(skipped.clone()),
                )))),
                chrono::Utc::now(),
                audit.clone(),
                context(),
            )
            .expect("a registered trigger must spawn");
            handle.await.expect("the task must not panic");

            assert!(
                audit.recorded().is_empty(),
                "{skipped:?} must audit nothing"
            );
        }
    }

    #[tokio::test]
    async fn an_instance_with_no_activation_trigger_enrolls_exactly_as_before() {
        // The regression guard for the coupling this phase adds: a build with no
        // OTel plugin, or an instance with no local span source, must reach the
        // end of enroll having done nothing extra at all.
        let audit = RecordingAudit::new(false);
        assert!(
            start_telemetry_activation(None, chrono::Utc::now(), audit.clone(), context())
                .is_none(),
            "no trigger means no task"
        );
        assert!(audit.recorded().is_empty());
    }

    // ── The two gates on the auto-spend (ADR-042 review, Findings 3 & 4) ──

    fn test_user() -> temps_entities::users::Model {
        let now = chrono::Utc::now();
        temps_entities::users::Model {
            id: 42,
            name: "Operator".to_string(),
            email: "operator@example.com".to_string(),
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
        }
    }

    fn principal(role: temps_auth::Role) -> temps_auth::AuthContext {
        temps_auth::AuthContext::new_session(test_user(), role)
    }

    fn first_enrollment() -> temps_cloud_client::EnrollmentKind {
        temps_cloud_client::EnrollmentKind::First
    }

    fn re_enrollment() -> temps_cloud_client::EnrollmentKind {
        temps_cloud_client::EnrollmentKind::ReEnrolled {
            tenant_id: uuid::Uuid::new_v4(),
        }
    }

    fn reconnected() -> temps_cloud_client::EnrollmentKind {
        temps_cloud_client::EnrollmentKind::Reconnected {
            instance_id: uuid::Uuid::new_v4(),
        }
    }

    #[test]
    fn a_fresh_enrollment_by_an_instance_admin_still_queues_the_activation() {
        // The behaviour ADR-042 P3 shipped, and the one both gates must leave
        // intact: a customer who has just paid gets their history shipped
        // without having to find a second button.
        for role in [temps_auth::Role::Admin, temps_auth::Role::PlatformAdmin] {
            assert!(
                may_start_activation(&principal(role.clone()), first_enrollment()),
                "{role} enrolling a fresh instance must queue an activation"
            );
        }
    }

    #[test]
    fn re_enrolling_the_same_tenant_does_not_re_trigger_an_activation() {
        // Finding 3. `CloudLink::enroll` overwrites the credential on an
        // already-linked instance on purpose — that is credential recovery after
        // `CredentialRejected`. Treating it as a purchase would silently
        // re-activate every project the operator deliberately kept local after
        // the first activation, spending their money to undo their own decision.
        assert!(
            !may_start_activation(&principal(temps_auth::Role::Admin), re_enrollment()),
            "a credential recovery is not a purchase"
        );
    }

    #[test]
    fn reconnecting_historical_identity_does_not_trigger_purchase_activation() {
        assert!(
            !may_start_activation(&principal(temps_auth::Role::Admin), reconnected()),
            "a replacement installation reconnecting historical identity must not repeat purchase activation"
        );
    }

    #[test]
    fn a_settings_write_only_principal_enrolls_without_queueing_a_spend() {
        // Finding 4. The operator path to the same engine requires `OtelWrite`
        // *and* instance admin; reaching the identical spend through
        // `POST /cloud/enroll` with only `SettingsWrite` would make that bar
        // decorative. This predicate governs only telemetry activation.
        for role in [
            temps_auth::Role::User,
            temps_auth::Role::Reader,
            temps_auth::Role::Custom,
        ] {
            assert!(
                !may_start_activation(&principal(role.clone()), first_enrollment()),
                "{role} must not be able to auto-start an instance-wide spend"
            );
        }

        // A project-scoped machine credential least of all.
        let token = temps_auth::AuthContext::new_deployment_token(
            7,
            None,
            None,
            1,
            "deploy-token".to_string(),
            Vec::new(),
        );
        assert!(!may_start_activation(&token, first_enrollment()));
    }

    #[test]
    fn enrollment_requires_backup_permissions_even_for_a_restricted_admin_key() {
        use temps_auth::{Permission, Role};
        for grant in [Permission::BackupsWrite, Permission::BackupsCreate] {
            let key = temps_auth::AuthContext::new_api_key(
                test_user(),
                Some(Role::Admin),
                Some(vec![Permission::SettingsWrite, grant]),
                "cloud-operator".to_string(),
                9,
            );
            assert!(!enrollment_backup_authority(&key).is_instance_admin());
        }
        assert!(enrollment_backup_authority(&principal(Role::Admin)).is_instance_admin());
        assert!(enrollment_backup_authority(&principal(Role::PlatformAdmin)).is_instance_admin());
        assert!(!enrollment_backup_authority(&principal(Role::User)).is_instance_admin());
        assert_eq!(
            problem_status(CloudServiceError::ManagedBackupAdminRequired),
            StatusCode::FORBIDDEN
        );
    }

    /// NV1: a custom grant holding exactly the two permissions the ensure
    /// endpoint checks is still refused the managed schedule, because that
    /// schedule backs up every database and the control plane.
    #[test]
    fn a_custom_settings_and_backups_writer_is_denied_the_managed_schedule() {
        let key = temps_auth::AuthContext::new_api_key(
            test_user(),
            None,
            Some(vec![
                temps_auth::Permission::SettingsWrite,
                temps_auth::Permission::BackupsWrite,
            ]),
            "ops-automation".to_string(),
            7,
        );
        assert!(key.has_permission(&temps_auth::Permission::SettingsWrite));
        assert!(key.has_permission(&temps_auth::Permission::BackupsWrite));
        let denied = require_managed_schedule_admin(&key)
            .expect_err("a non-admin custom key must not provision the managed schedule");
        assert_eq!(denied.status_code, StatusCode::FORBIDDEN);

        for role in [temps_auth::Role::Custom, temps_auth::Role::User] {
            let denied = require_managed_schedule_admin(&principal(role.clone()))
                .expect_err("only an instance administrator may provision it");
            assert_eq!(denied.status_code, StatusCode::FORBIDDEN, "{role}");
        }
    }

    #[test]
    fn an_instance_admin_may_provision_the_managed_schedule() {
        for role in [temps_auth::Role::Admin, temps_auth::Role::PlatformAdmin] {
            assert!(
                require_managed_schedule_admin(&principal(role.clone())).is_ok(),
                "{role} must be allowed"
            );
        }
    }

    #[test]
    fn a_deployment_token_is_denied_the_managed_schedule() {
        let token = temps_auth::AuthContext::new_deployment_token(
            7,
            None,
            None,
            1,
            "deploy-token".to_string(),
            Vec::new(),
        );
        let denied = require_managed_schedule_admin(&token).expect_err("tokens are refused");
        assert_eq!(denied.status_code, StatusCode::FORBIDDEN);
        let body = serde_json::to_value(&denied.body).expect("problem serialises");
        assert_eq!(
            body["type"],
            "https://temps.sh/probs/deployment-token-not-allowed"
        );
    }

    /// The service refuses a scoped caller even if a future handler forgets
    /// the check, and the refusal maps to 403 rather than the 409 the other
    /// schedule errors use.
    #[test]
    fn a_refused_managed_schedule_is_a_403() {
        let problem = problem(CloudServiceError::ManagedBackupSchedule(
            temps_core::ManagedBackupScheduleError::NotAuthorized { s3_source_id: 3 },
        ));
        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
        let still_conflict = problem_status(CloudServiceError::ManagedBackupSchedule(
            temps_core::ManagedBackupScheduleError::Create {
                s3_source_id: 3,
                reason: "the backup plugin is not enabled on this instance".to_string(),
            },
        ));
        assert_eq!(still_conflict, StatusCode::CONFLICT);
    }

    fn problem_status(error: CloudServiceError) -> StatusCode {
        problem(error).status_code
    }

    /// A continuous archive still writing to the managed destination stops
    /// the disconnect with the services to repoint, whether nothing had
    /// changed yet or the credential was already forgotten.
    #[test]
    fn a_disconnect_kept_for_a_continuous_archive_names_the_services_to_repoint() {
        let pinned = || CloudServiceError::ManagedBackupDestinationArchivePinned {
            s3_source_id: 4,
            service_ids: vec![11, 12],
        };
        let refused = problem(pinned());
        assert_eq!(refused.status_code, StatusCode::CONFLICT);
        let body = serde_json::to_value(&refused.body).expect("problem serialises");
        assert_eq!(
            body["archive_pinned_service_ids"],
            serde_json::json!([11, 12])
        );
        assert_eq!(body["action"], "repoint_continuous_archive");
        assert_eq!(
            body["error_code"],
            "CLOUD_BACKUP_DESTINATION_ARCHIVE_PINNED"
        );

        let incomplete = problem(CloudServiceError::DisconnectIncomplete {
            progress: crate::service::DisconnectProgress {
                link_disconnected: true,
                ..Default::default()
            },
            failed_step: "removing the managed backup destination",
            source: Box::new(pinned()),
        });
        assert_eq!(incomplete.status_code, StatusCode::CONFLICT);
        let body = serde_json::to_value(&incomplete.body).expect("problem serialises");
        assert_eq!(
            body["archive_pinned_service_ids"],
            serde_json::json!([11, 12])
        );
        assert_eq!(body["action"], "repoint_continuous_archive");
    }

    #[test]
    fn the_started_audit_records_the_spend_and_names_the_purchase_trigger() {
        let event = CloudTelemetryActivationStartedAudit {
            context: context(),
            batch_id: "6b1f9b6a-0000-4000-8000-000000000000".to_string(),
            trigger: "purchase",
            project_ids: vec![4, 9],
            project_count: 2,
            estimated_spans: 30_000,
            estimated_bytes: 7_500_000,
            window_from: "2026-06-04T00:00:00Z".to_string(),
            window_to: "2026-09-01T00:00:00Z".to_string(),
        };

        assert_eq!(
            AuditOperation::operation_type(&event),
            "cloud.telemetry_activation.started",
            "the dotted action name ADR-042 P3 names, matching \
             cloud.backup_credential.issued on the same handler"
        );
        let serialized = AuditOperation::serialize(&event).expect("must serialize");
        // A customer disputing an invoice needs the pre-send estimate and the
        // exact project set on the record, not just the fact that it happened.
        assert!(
            serialized.contains("\"trigger\":\"purchase\""),
            "{serialized}"
        );
        assert!(
            serialized.contains("\"estimated_bytes\":7500000"),
            "{serialized}"
        );
        assert!(serialized.contains("\"project_ids\":[4,9]"), "{serialized}");
        assert!(
            serialized.contains("6b1f9b6a-0000-4000-8000-000000000000"),
            "{serialized}"
        );
    }

    #[test]
    fn feature_audit_contains_before_and_after_consent() {
        let audit = CloudLinkAudit {
            context: CloudEnrollmentActor::Operator(context()).into(),
            action: "CLOUD_FEATURES_UPDATED",
            previous_features: Some(
                CloudFeatureSwitches {
                    telemetry: false,
                    backups: false,
                    notifications: false,
                    console_access: false,
                }
                .into(),
            ),
            new_features: Some(
                CloudFeatureSwitches {
                    telemetry: true,
                    backups: true,
                    notifications: false,
                    console_access: false,
                }
                .into(),
            ),
        };
        let serialized = AuditOperation::serialize(&audit).unwrap();
        assert!(serialized.contains("\"previous_features\""));
        assert!(serialized.contains("\"new_features\""));
        assert!(serialized.contains("\"backups_enabled\":true"));
    }

    #[test]
    fn test_cloud_internal_failure_problem_hides_configuration_details() {
        let secret = "postgres://operator:do-not-leak@internal.example.invalid/cloud";

        let response = problem(CloudServiceError::InvalidBackend {
            reason: format!("could not connect to {secret}"),
        });

        assert_eq!(response.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let detail = response
            .body
            .get("detail")
            .and_then(serde_json::Value::as_str)
            .expect("problem detail");
        assert!(!detail.contains(secret));
        assert!(!detail.contains("do-not-leak"));
        assert!(detail.contains("server logs"));
    }

    #[test]
    fn an_enrollment_for_another_organization_is_a_409_that_names_both_and_points_to_disconnect() {
        let linked = uuid::Uuid::from_u128(0x0a);
        let requested = uuid::Uuid::from_u128(0x0b);

        let response = problem(CloudServiceError::Client(
            temps_cloud_client::CloudError::LinkedToDifferentOrganization {
                linked_tenant_id: Some(linked),
                requested_tenant_id: requested,
            },
        ));

        assert_eq!(response.status_code, StatusCode::CONFLICT);
        let field = |key: &str| {
            response
                .body
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        assert_eq!(
            field("title").as_deref(),
            Some("Disconnect from Cloud First")
        );
        assert_eq!(
            field("error_code").as_deref(),
            Some("CLOUD_LINKED_TO_DIFFERENT_ORGANIZATION")
        );
        assert_eq!(field("linked_organization_id"), Some(linked.to_string()));
        assert_eq!(
            field("requested_organization_id"),
            Some(requested.to_string())
        );
        assert_eq!(field("action").as_deref(), Some("disconnect"));
        let detail = field("detail").expect("problem detail");
        assert!(
            detail.contains("Disconnect from Cloud first, then enroll for the new organization"),
            "{detail}"
        );
        assert!(
            detail.contains("request a new one"),
            "the detail says the code was used: {detail}"
        );
        assert!(
            !detail.contains("inst_"),
            "no credential appears in the body"
        );
    }

    #[test]
    fn test_cloud_upstream_failure_problem_hides_provider_response() {
        let provider_detail = "object storage signature included secret-token";

        let response = problem(CloudServiceError::Client(
            temps_cloud_client::CloudError::Rejected {
                detail: provider_detail.into(),
            },
        ));

        assert_eq!(response.status_code, StatusCode::BAD_GATEWAY);
        let detail = response
            .body
            .get("detail")
            .and_then(serde_json::Value::as_str)
            .expect("problem detail");
        assert!(!detail.contains(provider_detail));
        assert!(!detail.contains("secret-token"));
    }

    #[test]
    fn test_cloud_upload_idle_timeout_is_safe_and_retryable() {
        let error = temps_cloud_client::CloudError::BackupUploadIdleTimeout {
            idle_timeout_ms: 60_000,
            spooled_bytes: 42,
        };
        assert!(error.is_retryable());

        let response = problem(CloudServiceError::Client(error));

        assert_eq!(response.status_code, StatusCode::SERVICE_UNAVAILABLE);
        let detail = response
            .body
            .get("detail")
            .and_then(serde_json::Value::as_str)
            .expect("problem detail");
        assert!(!detail.contains("60000"));
        assert!(!detail.contains("42"));
        assert!(detail.contains("server logs"));
    }

    // ── record_enrollment_audit: one trail, whichever path enrolled ──────

    /// `(operation_type, user_id, ip_address, user_agent)` as an audit row
    /// would record them.
    type RecordedActorRow = (String, Option<i32>, Option<String>, String);

    /// Like `RecordingAudit`, but keeps the actor fields too, since the
    /// point of these tests is who the row says did it.
    struct ActorRecordingAudit {
        recorded: Mutex<Vec<RecordedActorRow>>,
    }

    #[temps_core::async_trait::async_trait]
    impl AuditLogger for ActorRecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((
                    operation.operation_type(),
                    operation.user_id(),
                    operation.ip_address(),
                    operation.user_agent().to_string(),
                ));
            Ok(())
        }
    }

    fn actor_recorder() -> ActorRecordingAudit {
        ActorRecordingAudit {
            recorded: Mutex::new(Vec::new()),
        }
    }

    fn rows(audit: &ActorRecordingAudit) -> Vec<RecordedActorRow> {
        audit
            .recorded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    #[tokio::test]
    async fn unattended_enrollment_records_the_link_with_no_user_actor() {
        let audit = actor_recorder();

        record_enrollment_audit(
            &audit,
            CloudEnrollmentActor::UnattendedBootstrap,
            &ManagedBackupOutcome::NotConfigured { reason: None },
        )
        .await;

        assert_eq!(
            rows(&audit),
            vec![(
                "CLOUD_LINK_CONNECTED".to_string(),
                None,
                None,
                UNATTENDED_ENROLLMENT_USER_AGENT.to_string(),
            )]
        );
    }

    #[tokio::test]
    async fn backend_url_bootstrap_records_the_url_with_no_user_actor() {
        let audit = actor_recorder();

        record_backend_url_bootstrapped_audit(
            &audit,
            CloudEnrollmentActor::UnattendedBootstrap,
            "https://cloud.staging.example",
        )
        .await;

        assert_eq!(
            rows(&audit),
            vec![(
                "CLOUD_BACKEND_URL_BOOTSTRAPPED".to_string(),
                None,
                None,
                UNATTENDED_ENROLLMENT_USER_AGENT.to_string(),
            )]
        );
    }

    #[tokio::test]
    async fn bootstrap_that_granted_consent_audits_both_the_provider_and_the_consent() {
        let audit = RecordingAudit::new(false);
        let consent = ConsoleAccessConsent::GrantedByBootstrap {
            previous: CloudFeatureSwitches::default(),
            new: CloudFeatureSwitches {
                console_access: true,
                ..CloudFeatureSwitches::default()
            },
        };

        record_console_oidc_bootstrap_outcome_audit(
            audit.as_ref(),
            CloudEnrollmentActor::UnattendedBootstrap,
            "https://cloud.example.com",
            "client",
            &consent,
        )
        .await;

        assert_eq!(
            audit.recorded(),
            vec![
                CLOUD_CONSOLE_OIDC_BOOTSTRAPPED.to_string(),
                CLOUD_CONSOLE_ACCESS_ENABLED_BY_BOOTSTRAP.to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn bootstrap_that_left_consent_alone_writes_no_consent_record() {
        let audit = RecordingAudit::new(false);

        record_console_oidc_bootstrap_outcome_audit(
            audit.as_ref(),
            CloudEnrollmentActor::UnattendedBootstrap,
            "https://cloud.example.com",
            "client",
            &ConsoleAccessConsent::AlreadyEnabled,
        )
        .await;

        assert_eq!(
            audit.recorded(),
            vec![CLOUD_CONSOLE_OIDC_BOOTSTRAPPED.to_string()]
        );
    }

    #[tokio::test]
    async fn a_failed_consent_attempt_is_audited_with_what_was_and_was_not_undone() {
        let audit = actor_recorder();
        let consent = ConsentTrace::WriteFailed {
            previous: CloudFeatureSwitches::default(),
            restored: false,
            provider_revoked: true,
        };

        record_console_oidc_bootstrap_failure_audit(
            &audit,
            CloudEnrollmentActor::UnattendedBootstrap,
            &consent,
            "settings store unavailable",
        )
        .await;

        assert_eq!(
            rows(&audit),
            vec![(
                CLOUD_CONSOLE_ACCESS_BOOTSTRAP_FAILED.to_string(),
                None,
                None,
                UNATTENDED_ENROLLMENT_USER_AGENT.to_string(),
            )]
        );
    }

    #[tokio::test]
    async fn a_failure_before_the_consent_write_writes_no_audit_record() {
        let audit = RecordingAudit::new(false);

        record_console_oidc_bootstrap_failure_audit(
            audit.as_ref(),
            CloudEnrollmentActor::UnattendedBootstrap,
            &ConsentTrace::Untouched,
            "provider table unavailable",
        )
        .await;

        assert!(audit.recorded().is_empty());
    }

    #[test]
    fn the_failure_audit_says_whether_consent_and_provider_were_restored() {
        let event = CloudConsoleAccessBootstrapFailedAudit {
            context: CloudEnrollmentActor::UnattendedBootstrap.into(),
            action: CLOUD_CONSOLE_ACCESS_BOOTSTRAP_FAILED,
            previous_features: CloudFeatureSwitches::default().into(),
            consent_restored: false,
            provider_revoked: true,
            reason: "settings store unavailable".to_string(),
        };
        let serialized = AuditOperation::serialize(&event).unwrap();
        assert!(
            serialized.contains("\"consent_restored\":false"),
            "{serialized}"
        );
        assert!(
            serialized.contains("\"provider_revoked\":true"),
            "{serialized}"
        );
        assert!(
            serialized.contains("settings store unavailable"),
            "{serialized}"
        );
    }

    #[tokio::test]
    async fn a_failing_audit_store_does_not_stop_the_consent_record_being_attempted() {
        let audit = RecordingAudit::new(true);
        let consent = ConsoleAccessConsent::GrantedByBootstrap {
            previous: CloudFeatureSwitches::default(),
            new: CloudFeatureSwitches {
                console_access: true,
                ..CloudFeatureSwitches::default()
            },
        };

        record_console_oidc_bootstrap_outcome_audit(
            audit.as_ref(),
            CloudEnrollmentActor::UnattendedBootstrap,
            "https://cloud.example.com",
            "client",
            &consent,
        )
        .await;

        assert_eq!(audit.recorded().len(), 2, "both writes were attempted");
    }

    #[test]
    fn the_consent_audit_shows_before_and_after_and_no_secret() {
        let audit = CloudLinkAudit {
            context: CloudEnrollmentActor::UnattendedBootstrap.into(),
            action: CLOUD_CONSOLE_ACCESS_ENABLED_BY_BOOTSTRAP,
            previous_features: Some(CloudFeatureSwitches::default().into()),
            new_features: Some(
                CloudFeatureSwitches {
                    console_access: true,
                    ..CloudFeatureSwitches::default()
                }
                .into(),
            ),
        };
        let serialized = AuditOperation::serialize(&audit).unwrap();
        assert!(serialized.contains("\"user_id\":null"), "{serialized}");
        assert!(
            serialized.contains("\"console_access_enabled\":false")
                && serialized.contains("\"console_access_enabled\":true"),
            "{serialized}"
        );
    }

    #[tokio::test]
    async fn unattended_enrollment_records_the_backup_credential_it_provisioned() {
        let audit = actor_recorder();

        record_enrollment_audit(
            &audit,
            CloudEnrollmentActor::UnattendedBootstrap,
            &ManagedBackupOutcome::Provisioned,
        )
        .await;

        let recorded = rows(&audit);
        let actions: Vec<&str> = recorded.iter().map(|row| row.0.as_str()).collect();
        assert_eq!(
            actions,
            vec!["CLOUD_LINK_CONNECTED", "cloud.backup_credential.issued"]
        );
        assert!(
            recorded.iter().all(|row| row.1.is_none()),
            "no row from the unattended path may claim a user actor"
        );
    }

    #[tokio::test]
    async fn operator_enrollment_records_the_same_trail_under_their_identity() {
        let audit = actor_recorder();

        record_enrollment_audit(
            &audit,
            CloudEnrollmentActor::Operator(context()),
            &ManagedBackupOutcome::ProvisionedBucketChanged {
                previous_bucket_name: "old".to_string(),
                new_bucket_name: "new".to_string(),
            },
        )
        .await;

        let recorded = rows(&audit);
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].0, "CLOUD_LINK_CONNECTED");
        assert_eq!(recorded[1].0, "cloud.backup_credential.bucket_changed");
        for row in &recorded {
            assert_eq!(row.1, Some(42));
            assert_eq!(row.2.as_deref(), Some("127.0.0.1"));
            assert_eq!(row.3, "test");
        }
    }

    /// The backup guards on `PATCH /cloud/features` and `DELETE /cloud`,
    /// through the real router: a refused request is a 403 problem and is
    /// never audited, and a qualified administrator gets past every guard.
    mod backup_guard_routes {
        use super::*;
        use axum::body::Body;
        use axum::http::{header, HeaderMap, Method, Request};
        use temps_auth::{Permission, Role};
        use tower::ServiceExt;

        fn cloud_service() -> (tempfile::TempDir, Arc<CloudService>) {
            let temp = tempfile::tempdir().expect("cloud-link state dir");
            let db = Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
            );
            let link = Arc::new(
                temps_cloud_client::CloudLink::load_for_loopback_development(
                    temp.path().to_path_buf(),
                    "test-agent",
                ),
            );
            let config = Arc::new(temps_config::ConfigService::new(
                Arc::new(
                    temps_config::ServerConfig::new(
                        "127.0.0.1:3000".to_string(),
                        "postgresql://test".to_string(),
                        None,
                        Some("127.0.0.1:8000".to_string()),
                    )
                    .expect("ServerConfig::new"),
                ),
                db.clone(),
            ));
            let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
                "cloud-handler-test",
            ));
            let service = Arc::new(CloudService::new(link, config, db, encryption, true));
            (temp, service)
        }

        fn key(grants: &[Permission]) -> temps_auth::AuthContext {
            temps_auth::AuthContext::new_api_key(
                test_user(),
                Some(Role::Admin),
                Some(grants.to_vec()),
                "cloud-operator".to_string(),
                9,
            )
        }

        async fn send(
            method: Method,
            uri: &str,
            body: Option<serde_json::Value>,
            auth: Option<temps_auth::AuthContext>,
        ) -> (StatusCode, Option<String>, serde_json::Value, Vec<String>) {
            let (_temp, service) = cloud_service();
            let audit = RecordingAudit::new(false);
            let app = cloud_routes(service, audit.clone(), None);
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(
                    body.map(|body| Body::from(body.to_string()))
                        .unwrap_or_else(Body::empty),
                )
                .expect("request builds");
            request.extensions_mut().insert(RequestMetadata {
                ip_address: "203.0.113.10".to_string(),
                user_agent: "cloud-guard-route-test".to_string(),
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
            let response = app.oneshot(request).await.expect("router answers");
            let status = response.status();
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("body");
            let body = if bytes.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_slice(&bytes).expect("JSON body")
            };
            (status, content_type, body, audit.recorded())
        }

        async fn assert_refused(
            method: Method,
            uri: &str,
            body: Option<serde_json::Value>,
            auth: temps_auth::AuthContext,
            why: &str,
        ) {
            let (status, content_type, body, audited) = send(method, uri, body, Some(auth)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{why}: {body}");
            assert_eq!(
                content_type.as_deref(),
                Some("application/problem+json"),
                "{why}"
            );
            assert!(body["title"].is_string(), "{why}: {body}");
            assert!(audited.is_empty(), "{why}: a refused request was audited");
        }

        #[tokio::test]
        async fn without_a_token_both_routes_are_401() {
            let disable = Some(serde_json::json!({ "backups_enabled": false }));
            let (status, ..) = send(Method::PATCH, "/cloud/features", disable, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            let (status, ..) = send(Method::DELETE, "/cloud", None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn switching_cloud_backups_needs_backup_grants_and_an_administrator() {
            let disable = serde_json::json!({ "backups_enabled": false });
            let enable = serde_json::json!({ "backups_enabled": true });
            assert_refused(
                Method::PATCH,
                "/cloud/features",
                Some(disable.clone()),
                key(&[Permission::SettingsWrite]),
                "disabling backups with settings:write alone",
            )
            .await;
            assert_refused(
                Method::PATCH,
                "/cloud/features",
                Some(enable),
                key(&[Permission::SettingsWrite, Permission::BackupsWrite]),
                "enabling backups without backups:create",
            )
            .await;
            assert_refused(
                Method::PATCH,
                "/cloud/features",
                Some(disable.clone()),
                principal(Role::User),
                "a non-administrator holding the grants",
            )
            .await;

            // An administrator passes every guard; the empty mock database
            // then fails the write, which is never a 401 or 403.
            let (status, _, body, _) = send(
                Method::PATCH,
                "/cloud/features",
                Some(disable),
                Some(principal(Role::Admin)),
            )
            .await;
            assert!(
                status != StatusCode::FORBIDDEN && status != StatusCode::UNAUTHORIZED,
                "an administrator was refused: {status} {body}"
            );
        }

        #[tokio::test]
        async fn a_settings_only_key_still_switches_features_other_than_backups() {
            let (status, _, body, _) = send(
                Method::PATCH,
                "/cloud/features",
                Some(serde_json::json!({ "telemetry_enabled": false })),
                Some(key(&[Permission::SettingsWrite])),
            )
            .await;
            assert!(
                status != StatusCode::FORBIDDEN && status != StatusCode::UNAUTHORIZED,
                "a telemetry-only switch was refused: {status} {body}"
            );
        }

        /// A disconnect that completes after an earlier attempt switched the
        /// projects back records the link's total, although this attempt
        /// switched none; a stopped retry that switched none adds no row.
        #[tokio::test]
        async fn a_completed_disconnect_audits_the_projects_reverted_since_its_first_attempt() {
            let (_temp, service) = cloud_service();
            let audit = RecordingAudit::new(false);
            let state = CloudState {
                service,
                audit: audit.clone(),
                activation: None,
            };
            let metadata = RequestMetadata {
                ip_address: "203.0.113.10".to_string(),
                user_agent: "cloud-disconnect-test".to_string(),
                headers: HeaderMap::new(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: "http://localhost".to_string(),
                scheme: "http".to_string(),
                host: "localhost".to_string(),
                is_secure: false,
            };
            let auth = principal(Role::Admin);

            audit_projects_reverted(&state, &auth, &metadata, 0, 3, false, Some("a step")).await;
            assert!(audit.recorded().is_empty(), "{:?}", audit.recorded());

            audit_projects_reverted(&state, &auth, &metadata, 0, 3, true, None).await;
            assert_eq!(
                audit.recorded(),
                vec![CLOUD_PROJECTS_REVERTED_TO_LOCAL.to_string()]
            );
        }

        /// A disconnect whose credential was forgotten and whose cleanup
        /// failed happened: the disconnect, the console-provider revocation
        /// and the projects moved to local storage are each audited, though
        /// the request failed.
        #[tokio::test]
        async fn a_disconnect_that_failed_only_in_cleanup_audits_everything_it_did() {
            use axum::response::IntoResponse;
            let (_temp, service) = cloud_service();
            let audit = RecordingAudit::new(false);
            let state = CloudState {
                service,
                audit: audit.clone(),
                activation: None,
            };
            let metadata = RequestMetadata {
                ip_address: "203.0.113.10".to_string(),
                user_agent: "cloud-disconnect-test".to_string(),
                headers: HeaderMap::new(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: "http://localhost".to_string(),
                scheme: "http".to_string(),
                host: "localhost".to_string(),
                is_secure: false,
            };
            let progress = crate::DisconnectProgress {
                projects_reverted: 2,
                reverted_by_this_attempt: 2,
                console_oidc_revoked: true,
                link_disconnected: true,
                ..Default::default()
            };

            audit_disconnect_progress(
                &state,
                &principal(Role::Admin),
                &metadata,
                &progress,
                Some("removing the managed backup destination"),
            )
            .await;

            assert_eq!(
                audit.recorded(),
                vec![
                    CLOUD_PROJECTS_REVERTED_TO_LOCAL.to_string(),
                    "CLOUD_LINK_DISCONNECTED".to_string(),
                    "cloud.console_oidc_provider.revoked".to_string(),
                ]
            );

            // And the problem says the link is gone, with nothing to retry.
            let problem = problem(CloudServiceError::DisconnectIncomplete {
                progress,
                failed_step: "removing the managed backup destination",
                source: Box::new(CloudServiceError::Database(sea_orm::DbErr::Custom(
                    "connection reset".to_string(),
                ))),
            });
            let response = problem.into_response();
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("body");
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");
            assert_eq!(body["link_disconnected"], true, "{body}");
            assert_eq!(body["action"], "none", "{body}");
            assert!(
                body["detail"]
                    .as_str()
                    .is_some_and(|detail| !detail.contains("still active")),
                "{body}"
            );
        }

        struct RevertsTwoProjects;

        #[async_trait::async_trait]
        impl temps_cloud_client::CloudTelemetryFallback for RevertsTwoProjects {
            async fn revert_to_local(
                &self,
                _reason: temps_cloud_client::CloudFallbackReason,
            ) -> Result<usize, temps_cloud_client::CloudFallbackFailed> {
                Ok(2)
            }
        }

        /// A linked service whose disconnect fails when it revokes the
        /// managed console provider. `db` answers the service's own queries
        /// (the managed-backup lookup first).
        fn disconnect_failing_at_console_revocation(
            db: Arc<sea_orm::DatabaseConnection>,
            fallback: Option<Arc<dyn temps_cloud_client::CloudTelemetryFallback>>,
            provisioner: Option<Arc<dyn temps_core::ManagedBackupScheduleProvisioner>>,
        ) -> (tempfile::TempDir, Arc<CloudService>) {
            let temp = tempfile::tempdir().expect("cloud-link state dir");
            let state_dir = temp.path().join("cloud-link");
            std::fs::create_dir_all(&state_dir).expect("state dir");
            std::fs::write(
                state_dir.join("state.json"),
                serde_json::json!({
                    "instance_id": uuid::Uuid::new_v4(),
                    "base_url": "http://127.0.0.1:9/",
                    "allow_loopback_development": true,
                    "token": "test-link-token",
                    "tenant_id": serde_json::Value::Null,
                    "account_email": serde_json::Value::Null,
                })
                .to_string(),
            )
            .expect("state file");
            let link = Arc::new(
                temps_cloud_client::CloudLink::load_for_loopback_development(
                    temp.path().to_path_buf(),
                    "test-agent",
                ),
            );
            if let Some(fallback) = fallback {
                link.set_telemetry_fallback(fallback);
            }
            let config = Arc::new(temps_config::ConfigService::new(
                Arc::new(
                    temps_config::ServerConfig::new(
                        "127.0.0.1:3000".to_string(),
                        "postgresql://test".to_string(),
                        None,
                        Some("127.0.0.1:8000".to_string()),
                    )
                    .expect("ServerConfig::new"),
                ),
                db.clone(),
            ));
            let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
                "cloud-handler-test",
            ));
            let service = Arc::new(CloudService::new(link, config, db, encryption, true));
            if let Some(provisioner) = provisioner {
                service.set_schedule_provisioner(provisioner);
            }
            // Revoking the console provider fails at its first query.
            let oidc_db = Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_errors(vec![sea_orm::DbErr::Custom(
                        "connection reset while revoking the managed provider".to_string(),
                    )])
                    .into_connection(),
            );
            service.set_oidc_service(Arc::new(temps_auth::oidc_service::OidcService::new(
                oidc_db.clone(),
                Arc::new(temps_core::EncryptionService::new_from_password(
                    "oidc-revocation-test",
                )),
                Arc::new(temps_auth::UserService::new(
                    oidc_db,
                    Arc::new(
                        temps_core::EncryptionService::new(&"7a".repeat(32))
                            .expect("fixed test key must be valid"),
                    ),
                )),
            )));
            (temp, service)
        }

        /// The managed-backup lookup finds nothing to release.
        fn no_managed_destination() -> Arc<sea_orm::DatabaseConnection> {
            Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results(vec![Vec::<
                        std::collections::BTreeMap<String, sea_orm::Value>,
                    >::new()])
                    .append_query_results(vec![Vec::<temps_entities::s3_sources::Model>::new()])
                    .into_connection(),
            )
        }

        fn disconnect_request() -> Request<Body> {
            let mut request = Request::builder()
                .method(Method::DELETE)
                .uri("/cloud")
                .body(Body::empty())
                .expect("request builds");
            request.extensions_mut().insert(RequestMetadata {
                ip_address: "203.0.113.10".to_string(),
                user_agent: "cloud-disconnect-test".to_string(),
                headers: HeaderMap::new(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: "http://localhost".to_string(),
                scheme: "http".to_string(),
                host: "localhost".to_string(),
                is_secure: false,
            });
            request.extensions_mut().insert(principal(Role::Admin));
            request
        }

        /// A disconnect that switched projects back to local storage and then
        /// failed to revoke the console provider: the mode change persisted,
        /// so it is audited, and the problem names the count and the step.
        #[tokio::test]
        async fn a_disconnect_stopped_after_its_fallback_audits_the_projects_it_moved() {
            let (_temp, service) = disconnect_failing_at_console_revocation(
                no_managed_destination(),
                Some(Arc::new(RevertsTwoProjects)),
                None,
            );
            let audit = RecordingAudit::new(false);
            let app = cloud_routes(service, audit.clone(), None);
            let request = disconnect_request();

            let response = app.oneshot(request).await.expect("router answers");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("body");
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");

            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            assert_eq!(body["error_code"], "CLOUD_DISCONNECT_INCOMPLETE", "{body}");
            assert_eq!(body["projects_reverted"], 2, "{body}");
            assert_eq!(
                body["failed_step"], "revoking the managed console-access provider",
                "{body}"
            );
            assert!(
                body["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("2 project(s)")),
                "{body}"
            );
            assert_eq!(
                audit.recorded(),
                vec![CLOUD_PROJECTS_REVERTED_TO_LOCAL.to_string()],
                "the persisted mode change is audited, the failed disconnect is not"
            );
        }

        /// Releases one schedule enrollment created and disables one the
        /// operator set up.
        struct ReleasesTwoSchedules;

        #[temps_core::async_trait::async_trait]
        impl temps_core::ManagedBackupScheduleProvisioner for ReleasesTwoSchedules {
            async fn schedule_for_source(
                &self,
                _s3_source_id: i32,
            ) -> Result<
                Option<temps_core::ManagedBackupSchedule>,
                temps_core::ManagedBackupScheduleError,
            > {
                Ok(None)
            }

            async fn ensure_schedule_for_source(
                &self,
                s3_source_id: i32,
                _retention_days: u16,
                _authority: temps_core::BackupScheduleAuthority,
            ) -> Result<temps_core::ManagedBackupSchedule, temps_core::ManagedBackupScheduleError>
            {
                Err(temps_core::ManagedBackupScheduleError::Create {
                    s3_source_id,
                    reason: "not used by this test".to_string(),
                })
            }

            async fn archive_conflicts_for_source(
                &self,
                _s3_source_id: i32,
            ) -> Result<
                Vec<temps_core::ManagedBackupArchiveConflict>,
                temps_core::ManagedBackupScheduleError,
            > {
                Ok(Vec::new())
            }

            async fn release_schedules_for_source(
                &self,
                _s3_source_id: i32,
            ) -> Result<
                temps_core::ReleasedManagedBackupSchedules,
                temps_core::ManagedBackupScheduleError,
            > {
                Ok(temps_core::ReleasedManagedBackupSchedules {
                    deleted: vec![11],
                    disabled: vec![12],
                })
            }
        }

        fn managed_destination(id: i32) -> temps_entities::s3_sources::Model {
            temps_entities::s3_sources::Model {
                id,
                backing_service_id: None,
                name: "Temps Cloud".to_string(),
                bucket_name: "tenant-bucket".to_string(),
                bucket_path: "tenant".to_string(),
                access_key_id: "AKIA-test".to_string(),
                secret_key: "secret".to_string(),
                session_token: None,
                credentials_expire_at: None,
                region: "auto".to_string(),
                endpoint: Some("https://storage.example.test".to_string()),
                force_path_style: Some(false),
                is_default: true,
                managed_by_cloud: true,
                lifecycle_reconcile_failed_at: None,
                lifecycle_reconcile_generation: 0,
                worker_credentials: "scoped".to_string(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }
        }

        /// No Cloud-primary project, so releasing the schedules is the only
        /// change before the console revocation fails. It used to be dropped:
        /// the bare revocation error said nothing of the deleted and disabled
        /// schedules, and nothing audited them.
        #[tokio::test]
        async fn a_disconnect_stopped_after_releasing_schedules_reports_and_audits_them() {
            let db = Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results(vec![Vec::<
                        std::collections::BTreeMap<String, sea_orm::Value>,
                    >::new()])
                    .append_query_results(vec![vec![managed_destination(5)]])
                    .into_connection(),
            );
            let (_temp, service) = disconnect_failing_at_console_revocation(
                db,
                None,
                Some(Arc::new(ReleasesTwoSchedules)),
            );
            let audit = RecordingAudit::new(false);
            let app = cloud_routes(service, audit.clone(), None);

            let response = app
                .oneshot(disconnect_request())
                .await
                .expect("router answers");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("body");
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");

            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            assert_eq!(body["error_code"], "CLOUD_DISCONNECT_INCOMPLETE", "{body}");
            assert_eq!(
                body["deleted_backup_schedule_ids"],
                serde_json::json!([11]),
                "{body}"
            );
            assert_eq!(
                body["disabled_backup_schedule_ids"],
                serde_json::json!([12]),
                "{body}"
            );
            assert_eq!(body["projects_reverted"], 0, "{body}");
            assert_eq!(body["action"], "retry_disconnect", "{body}");
            assert!(
                body["detail"].as_str().is_some_and(|detail| {
                    detail.contains("[11]")
                        && detail.contains("[12]")
                        && detail.contains("disabled")
                }),
                "{body}"
            );
            assert_eq!(
                audit.recorded(),
                vec![CLOUD_BACKUP_SCHEDULES_RELEASED.to_string()]
            );
        }

        /// Switches two projects back once released, as a fallback that runs
        /// longer than the client waits.
        struct RevertsTwoProjectsWhenReleased {
            released: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        }

        #[async_trait::async_trait]
        impl temps_cloud_client::CloudTelemetryFallback for RevertsTwoProjectsWhenReleased {
            async fn revert_to_local(
                &self,
                _reason: temps_cloud_client::CloudFallbackReason,
            ) -> Result<usize, temps_cloud_client::CloudFallbackFailed> {
                if let Some(released) = self.released.lock().await.take() {
                    let _ = released.await;
                }
                Ok(2)
            }
        }

        /// A client that gives up (its request future is dropped) while the
        /// disconnect is moving projects back to local storage must not cut
        /// it short: the disconnect runs on and audits what it changed.
        #[tokio::test]
        async fn a_disconnect_whose_client_left_still_audits_what_it_changed() {
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            let (_temp, service) = disconnect_failing_at_console_revocation(
                no_managed_destination(),
                Some(Arc::new(RevertsTwoProjectsWhenReleased {
                    released: tokio::sync::Mutex::new(Some(released)),
                })),
                None,
            );
            let audit = RecordingAudit::new(false);
            let app = cloud_routes(service, audit.clone(), None);

            let request = tokio::time::timeout(
                std::time::Duration::from_millis(50),
                app.oneshot(disconnect_request()),
            )
            .await;
            assert!(request.is_err(), "the client gives up first");

            release.send(()).expect("the fallback still waits");
            let recorded = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let recorded = audit.recorded();
                    if !recorded.is_empty() {
                        return recorded;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the disconnect finishes and audits without its client");
            assert_eq!(recorded, vec![CLOUD_PROJECTS_REVERTED_TO_LOCAL.to_string()]);
        }

        #[tokio::test]
        async fn disconnecting_needs_backup_write_and_delete_and_an_administrator() {
            for (grants, why) in [
                (
                    vec![Permission::SettingsWrite],
                    "disconnecting with settings:write alone",
                ),
                (
                    vec![Permission::SettingsWrite, Permission::BackupsWrite],
                    "disconnecting without backups:delete",
                ),
                (
                    vec![Permission::SettingsWrite, Permission::BackupsDelete],
                    "disconnecting without backups:write",
                ),
            ] {
                assert_refused(Method::DELETE, "/cloud", None, key(&grants), why).await;
            }
            assert_refused(
                Method::DELETE,
                "/cloud",
                None,
                principal(Role::User),
                "a non-administrator holding the grants",
            )
            .await;

            // An administrator reaches the service, which reports that this
            // instance is not linked.
            let (status, _, body, audited) =
                send(Method::DELETE, "/cloud", None, Some(principal(Role::Admin))).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert!(audited.is_empty(), "a failed disconnect was audited");
        }
    }
}
