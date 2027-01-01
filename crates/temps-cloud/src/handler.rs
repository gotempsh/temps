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
use temps_auth::{
    deny_deployment_token, permission_guard, ApprovalGate, ApprovalSubmission, HeldJson,
    RequireAuth,
};
use temps_core::{
    error_builder::ErrorBuilder,
    problemdetails::Problem,
    security_events::{
        CloudSecurityDestination, CLOUD_CONNECTED_OPERATION, CLOUD_CONSOLE_OIDC_REVOKED_OPERATION,
        CLOUD_DISCONNECTED_OPERATION, CLOUD_FEATURES_OPERATION,
    },
    ApprovalDetail, ApprovedChange, AuditContext, AuditLogger, AuditOperation,
    CloudTelemetryActivationTrigger, RequestMetadata, SensitiveAction, TelemetryActivationOutcome,
    TelemetryActivationSkipped,
};
use utoipa::{OpenApi, ToSchema};

use crate::{
    CloudAiCapability, CloudCapability, CloudSecurityRecipient, CloudService, CloudServiceError,
    CloudStatus, ConsentTrace, ConsoleAccessConsent, LinkedOrganization, ManagedBackupOutcome,
    ManagedBackupSetup, ManagedBackupSetupAction, ManagedBackupSetupStatus,
};
use temps_cloud_client::CloudFeatureSwitches;

#[derive(Clone)]
pub struct CloudState {
    service: Arc<CloudService>,
    audit: Arc<dyn AuditLogger>,
    /// Holds a switch that lets other people sign in as administrators
    /// (ADR-136).
    gate: ApprovalGate,
    /// Temps Cloud as a destination of security notifications: told before a
    /// change takes them away from it.
    security_recipient: CloudSecurityRecipient,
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
    /// Temps Cloud asked for it over the link; no user of this instance did.
    TempsCloud,
}

/// User agent recorded on audit rows written by
/// [`CloudEnrollmentActor::TempsCloud`].
pub const TEMPS_CLOUD_REQUEST_USER_AGENT: &str = "temps-cloud/link-request";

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
    /// Who asked, when it was no user of this instance. A security
    /// notification shows it, having no account to name.
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_by: Option<&'static str>,
}

impl From<CloudEnrollmentActor> for CloudAuditActor {
    fn from(actor: CloudEnrollmentActor) -> Self {
        match actor {
            CloudEnrollmentActor::Operator(context) => Self {
                user_id: Some(context.user_id),
                ip_address: context.ip_address,
                user_agent: context.user_agent,
                requested_by: None,
            },
            CloudEnrollmentActor::UnattendedBootstrap => Self {
                user_id: None,
                ip_address: None,
                user_agent: UNATTENDED_ENROLLMENT_USER_AGENT.to_string(),
                requested_by: None,
            },
            CloudEnrollmentActor::TempsCloud => Self {
                user_id: None,
                ip_address: None,
                user_agent: TEMPS_CLOUD_REQUEST_USER_AGENT.to_string(),
                requested_by: Some("Temps Cloud"),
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
    /// Whether this changes where approved security notifications go; read by
    /// `temps_core::security_events`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    receives_security_events: bool,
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

fn problem(error: CloudServiceError) -> Problem {
    if let CloudServiceError::Clearance(refused) = error {
        return Problem::from(refused);
    }
    if let CloudServiceError::Configuration(source) = &error {
        if let Some(refused) = source.refusal_problem() {
            return refused;
        }
    }
    let status = match &error {
        CloudServiceError::Client(temps_cloud_client::CloudError::EnrollmentRefused { .. }) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        CloudServiceError::Client(
            temps_cloud_client::CloudError::Unreachable { .. }
            | temps_cloud_client::CloudError::BackupUploadIdleTimeout { .. },
        ) => StatusCode::SERVICE_UNAVAILABLE,
        CloudServiceError::Client(temps_cloud_client::CloudError::CredentialRejected) => {
            StatusCode::UNAUTHORIZED
        }
        CloudServiceError::Client(
            temps_cloud_client::CloudError::NotEnrolled
            | temps_cloud_client::CloudError::LinkReplaced
            | temps_cloud_client::CloudError::LinkStateUnreadable { .. }
            | temps_cloud_client::CloudError::ConfigurationBlocked { .. },
        ) => StatusCode::CONFLICT,
        CloudServiceError::Client(temps_cloud_client::CloudError::FeatureDisabled { .. }) => {
            StatusCode::CONFLICT
        }
        // The reason is the operator's to act on ("Cloud did not answer the
        // plan's retention", "backup plugin not enabled"), so it is returned
        // rather than hidden behind a 500.
        CloudServiceError::ManagedBackupSchedule(
            temps_core::ManagedBackupScheduleError::Lookup { .. }
            | temps_core::ManagedBackupScheduleError::Create { .. }
            | temps_core::ManagedBackupScheduleError::RenewArchiveKeys { .. }
            | temps_core::ManagedBackupScheduleError::Release { .. },
        ) => StatusCode::CONFLICT,
        CloudServiceError::ConsoleAccessTurnedOn | CloudServiceError::ConsoleAccessTurnedOff => {
            StatusCode::CONFLICT
        }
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
        CloudServiceError::Clearance(_)
        | CloudServiceError::Configuration(_)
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
    };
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

#[utoipa::path(patch, path = "/cloud/features", tag = "Cloud", request_body = CloudFeatureSwitchesRequest, responses(
    (status = 200, body = CloudStatus),
    (status = 401, description = "Not authenticated"),
    (status = 403, description = "Missing permission, or `APPROVAL_REQUIRED`: turning console access on lets the administrators of the linked Cloud organization sign in here, and now waits for a second person's approval"),
    (status = 409, description = "An approved request was held against another link (`error_code` `APPROVED_CHANGE_STALE`), approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`), or console access was turned off meanwhile; nothing was changed")
), security(("bearer_auth" = [])))]
async fn update_cloud_features(
    RequireAuth(auth): RequireAuth,
    State(state): State<CloudState>,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<ApprovedChange>>,
    HeldJson {
        value: request,
        request: held,
    }: HeldJson<CloudFeatureSwitchesRequest>,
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
    let approved = approved.as_deref();
    // Held until the switch is written, so the organization the gate looks
    // at is the one that is let in.
    let _link = match approved.is_some() || request.console_access_enabled == Some(true) {
        true => Some(state.service.pin_link().await),
        false => None,
    };
    let previous = state.service.feature_switches();
    let clearance = if approved.is_some()
        || (request.console_access_enabled == Some(true) && !previous.console_access)
    {
        let clearance = state
            .gate
            .require(
                &auth,
                &metadata,
                approved,
                SensitiveAction::EnableCloudConsoleAccess,
                || {
                    let organization = state.service.linked_organization();
                    ApprovalSubmission {
                        project_id: None,
                        environment_id: None,
                        required_permission: temps_auth::Permission::SettingsWrite,
                        summary:
                            "Letting the linked Temps Cloud organization sign in to this console"
                                .to_string(),
                        details: console_access_details(organization.as_ref()),
                        // Linking another organization is not gated while
                        // console access is off, so the approval is for the
                        // one that was linked when it was asked for.
                        precondition: Some(temps_core::state_fingerprint(&organization)),
                        request: held,
                    }
                },
            )
            .await?;
        Some(clearance)
    } else {
        // On already: the service refuses if it is off by the time it saves.
        None
    };
    let change = state
        .service
        .change_feature_switches(
            request.telemetry_enabled,
            request.backups_enabled,
            request.notifications_enabled,
            request.console_access_enabled,
            temps_core::BackupScheduleAuthority::from_instance_admin(auth.is_instance_admin()),
            clearance.as_ref(),
            tell_cloud_before_leaving(&state, &auth, &metadata, CLOUD_FEATURES_OPERATION),
        )
        .await
        .map_err(problem)?;
    audit(
        &state,
        &auth,
        &metadata,
        CLOUD_FEATURES_OPERATION,
        Some(change.previous),
        Some(change.current),
        state
            .security_recipient
            .is_decided_by(change.previous, change.current)
            .await,
    )
    .await;
    // The switch above says only that console access is off. The sign-in
    // provider that went with it is a deletion of its own, recorded when one
    // really was deleted, as disconnecting records it.
    if change.console_oidc_revoked {
        audit_console_oidc_revoked(&state, &auth, &metadata).await;
    }
    change.status.map(Json).map_err(problem)
}

/// Who console access lets in, as the approver reads it.
fn console_access_details(organization: Option<&LinkedOrganization>) -> Vec<ApprovalDetail> {
    let mut details = vec![ApprovalDetail::new(
        "Who gets in",
        "The administrators of the linked Temps Cloud organization, as administrators of this \
         installation",
    )];
    let Some(organization) = organization else {
        details.push(ApprovalDetail::new(
            "Linked organization",
            "None: this installation is not linked to Temps Cloud",
        ));
        return details;
    };
    let not_reported = || "not reported by Temps Cloud".to_string();
    details.push(ApprovalDetail::new(
        "Linked by the account",
        organization
            .account_email
            .clone()
            .unwrap_or_else(not_reported),
    ));
    details.push(ApprovalDetail::new(
        "Organization ID",
        organization
            .tenant_id
            .map_or_else(not_reported, |tenant_id| tenant_id.to_string()),
    ));
    if let Some(address) = &organization.address {
        details.push(ApprovalDetail::new("Temps Cloud address", address.clone()));
    }
    details
}

#[utoipa::path(post, path = "/cloud/enroll", tag = "Cloud", request_body = EnrollCloudRequest, responses(
    (status = 200, body = CloudStatus),
    (status = 400, description = "The enrollment code is empty"),
    (status = 401, description = "Not authenticated"),
    (status = 403, description = "Missing permission, or `APPROVAL_NOT_AVAILABLE`: Cloud console access is on and approvals are on, so linking another organization would let its administrators in without a second person's approval"),
    (status = 409, description = "Cloud console access was turned on while this installation was being linked, or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again; the link was left as it was")
), security(("bearer_auth" = [])))]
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
    // Whoever the instance is linked to can sign in while console access is
    // on, so linking it anew decides who those people are. The code works
    // once and expires, so the request cannot wait for an approval.
    let console_access = if state.service.feature_switches().console_access {
        let clearance = state
            .gate
            .require_unheld(
                &auth,
                SensitiveAction::EnableCloudConsoleAccess,
                "Turn Cloud console access off, link the installation, then ask to turn console \
                 access on again with PATCH /cloud/features, which can wait for an approval",
            )
            .await?;
        Some(clearance)
    } else {
        None
    };
    let (result, backup_outcome, enrollment) = state
        .service
        .enroll(
            &request.enrollment_code,
            enrollment_backup_authority(&auth),
            console_access.as_ref(),
            // The code may link another account in place of the one linked now.
            tell_cloud_before_leaving(&state, &auth, &metadata, CLOUD_CONNECTED_OPERATION),
        )
        .await
        .map_err(problem)?;
    let receives_security_events = state
        .security_recipient
        .receives(state.service.feature_switches())
        .await;
    record_enrollment_audit(
        state.audit.as_ref(),
        CloudEnrollmentActor::Operator(audit_context(&auth, &metadata)),
        &backup_outcome,
        receives_security_events,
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
    let _activation = if may_start_activation(&auth, enrollment) {
        start_telemetry_activation(
            state.activation.clone(),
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
        let outcome = match activation.start_purchase_activation().await {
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
        false,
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
        false,
    )
    .await;
    Ok(Json(result))
}

#[utoipa::path(delete, path = "/cloud", tag = "Cloud", responses((status = 200, body = CloudStatus)), security(("bearer_auth" = [])))]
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
    let disconnection = state
        .service
        .disconnect(
            temps_core::BackupScheduleAuthority::from_instance_admin(auth.is_instance_admin()),
            tell_cloud_before_leaving(&state, &auth, &metadata, CLOUD_DISCONNECTED_OPERATION),
        )
        .await;
    let disconnection = match disconnection {
        Ok(disconnection) => disconnection,
        // Still linked, but perhaps without its sign-in provider.
        Err(failure) => {
            if failure.console_oidc_revoked {
                audit_console_oidc_revoked(&state, &auth, &metadata).await;
            }
            return Err(problem(failure.error));
        }
    };
    audit(
        &state,
        &auth,
        &metadata,
        CLOUD_DISCONNECTED_OPERATION,
        None,
        None,
        state
            .security_recipient
            .receives(disconnection.previous)
            .await,
    )
    .await;
    if disconnection.backup_credential_revoked {
        audit(
            &state,
            &auth,
            &metadata,
            "cloud.backup_credential.revoked",
            None,
            None,
            false,
        )
        .await;
    }
    if disconnection.console_oidc_revoked {
        audit_console_oidc_revoked(&state, &auth, &metadata).await;
    }
    disconnection.status.map(Json).map_err(problem)
}

/// Record that what this request asked for deleted the managed OIDC provider.
async fn audit_console_oidc_revoked(
    state: &CloudState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
) {
    audit(
        state,
        auth,
        metadata,
        CLOUD_CONSOLE_OIDC_REVOKED_OPERATION,
        None,
        None,
        false,
    )
    .await;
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
    receives_security_events: bool,
) {
    write_cloud_link_audit(
        state.audit.as_ref(),
        CloudEnrollmentActor::Operator(audit_context(auth, metadata)),
        action,
        previous_features,
        new_features,
        receives_security_events,
    )
    .await;
}

/// The last notice to Temps Cloud, for the service to run before `operation`.
async fn tell_cloud_before_leaving(
    state: &CloudState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
    operation: &'static str,
) {
    let account = auth
        .user
        .as_ref()
        .map(|user| (user.name.as_str(), user.email.as_str()));
    state
        .security_recipient
        .tell_before_leaving(operation, auth.user_id(), account, &metadata.ip_address)
        .await;
}

async fn write_cloud_link_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    action: &'static str,
    previous_features: Option<CloudFeatureSwitches>,
    new_features: Option<CloudFeatureSwitches>,
    receives_security_events: bool,
) {
    let event = CloudLinkAudit {
        context: actor.into(),
        action,
        previous_features: previous_features.map(Into::into),
        new_features: new_features.map(Into::into),
        receives_security_events,
    };
    if let Err(error) = audit.create_audit_log(&event).await {
        tracing::error!(%error, action, "failed to record managed control-plane audit event");
    }
}

/// [`CLOUD_CONSOLE_OIDC_REVOKED_OPERATION`] for a deletion Temps Cloud asked
/// for over the link. No request of an operator records that one, and it
/// ends sessions like any other.
pub(crate) async fn record_console_oidc_revoked_by_cloud(audit: &dyn AuditLogger) {
    write_cloud_link_audit(
        audit,
        CloudEnrollmentActor::TempsCloud,
        CLOUD_CONSOLE_OIDC_REVOKED_OPERATION,
        None,
        None,
        false,
    )
    .await;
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
    receives_security_events: bool,
) {
    record_link_connected_audit(audit, actor.clone(), receives_security_events).await;
    record_backup_outcome_audit(audit, actor, backup_outcome).await;
}

/// The `CLOUD_LINK_CONNECTED` half of [`record_enrollment_audit`]: write it
/// the moment [`CloudService::enroll_link`] returns, before any further
/// network round-trip, so a persisted credential is never left without its
/// audit row. `receives_security_events` says whether the account linked now
/// receives security notifications.
pub async fn record_link_connected_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    receives_security_events: bool,
) {
    write_cloud_link_audit(
        audit,
        actor,
        CLOUD_CONNECTED_OPERATION,
        None,
        None,
        receives_security_events,
    )
    .await;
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
            write_cloud_link_audit(
                audit,
                actor,
                "cloud.backup_credential.issued",
                None,
                None,
                false,
            )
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
                false,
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
            false,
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
            false,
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

/// Audit action recorded when the domain in the bootstrap file becomes
/// `preview_domain` (ADR-045 Amendment 4).
pub const CLOUD_APP_DOMAIN_SUPPLIED: &str = "CLOUD_APP_DOMAIN_SUPPLIED";

#[derive(Debug, Serialize)]
struct CloudAppDomainSuppliedAudit {
    context: CloudAuditActor,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_domain: Option<String>,
    new_domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    certificate_contact: Option<String>,
}

impl AuditOperation for CloudAppDomainSuppliedAudit {
    fn operation_type(&self) -> String {
        CLOUD_APP_DOMAIN_SUPPLIED.to_string()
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

/// Record that `preview_domain` became the domain in the bootstrap file, under
/// the same rules as [`record_external_url_bootstrap_audit`].
pub async fn record_app_domain_bootstrap_audit(
    audit: &dyn AuditLogger,
    actor: CloudEnrollmentActor,
    app_domain: &crate::SuppliedAppDomain,
) {
    let crate::SuppliedAppDomain::Applied {
        previous,
        domain,
        certificate_contact,
    } = app_domain
    else {
        return;
    };
    let event = CloudAppDomainSuppliedAudit {
        context: actor.into(),
        previous_domain: previous.clone(),
        new_domain: domain.clone(),
        certificate_contact: certificate_contact.clone(),
    };
    if let Err(error) = audit.create_audit_log(&event).await {
        tracing::error!(
            %error,
            new_domain = %domain,
            "failed to record CLOUD_APP_DOMAIN_SUPPLIED audit event"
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
    gate: ApprovalGate,
    security_destination: Arc<dyn CloudSecurityDestination>,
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
        // A link or a feature that changed is always audited.
        .layer(axum::middleware::from_fn(
            temps_core::completed_writes::run_writes_to_completion,
        ))
        .with_state(CloudState {
            service,
            audit,
            gate,
            security_recipient: CloudSecurityRecipient::new(security_destination),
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

    #[test]
    fn a_refused_settings_change_is_a_conflict_with_its_reason() {
        let refusal = temps_core::settings_refusal::SettingsWriteRefusal::Refused {
            reason: "Not on this instance.".to_string(),
        };
        let problem = problem(CloudServiceError::Configuration(refusal.into()));
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["detail"], "Not on this instance.");
    }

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
            start_telemetry_activation(None, audit.clone(), context()).is_none(),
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
    fn enrolling_a_different_tenant_is_a_new_link_and_does_trigger_one() {
        // The other half of Finding 3: a stale credential from a previous owner
        // must not deny a genuinely new customer the activation they paid for.
        let rebound = temps_cloud_client::EnrollmentKind::ReboundToNewTenant {
            previous_tenant_id: Some(uuid::Uuid::new_v4()),
        };
        assert!(may_start_activation(
            &principal(temps_auth::Role::Admin),
            rebound
        ));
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
            receives_security_events: false,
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
            false,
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
            receives_security_events: false,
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
            false,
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
            false,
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
            cloud_service_on(sea_orm::MockDatabase::new(
                sea_orm::DatabaseBackend::Postgres,
            ))
        }

        fn cloud_service_on(db: sea_orm::MockDatabase) -> (tempfile::TempDir, Arc<CloudService>) {
            cloud_service_linked_to(None, db)
        }

        /// Linked to the Cloud at `backend`, or not linked.
        fn cloud_service_linked_to(
            backend: Option<&str>,
            db: sea_orm::MockDatabase,
        ) -> (tempfile::TempDir, Arc<CloudService>) {
            let temp = tempfile::tempdir().expect("cloud-link state dir");
            if let Some(backend) = backend {
                let state_dir = temp.path().join("cloud-link");
                std::fs::create_dir_all(&state_dir).expect("state dir");
                let state = serde_json::json!({
                    "instance_id": uuid::Uuid::new_v4(),
                    "base_url": backend,
                    "allow_loopback_development": true,
                    "token": "test-link-token",
                    "tenant_id": null,
                    "account_email": null,
                });
                std::fs::write(state_dir.join("state.json"), state.to_string())
                    .expect("state file");
            }
            cloud_service_in(temp, db)
        }

        /// The service over the state kept in `temp`.
        fn cloud_service_in(
            temp: tempfile::TempDir,
            db: sea_orm::MockDatabase,
        ) -> (tempfile::TempDir, Arc<CloudService>) {
            let db = Arc::new(db.into_connection());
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

        /// A policy with one answer for every action.
        struct Policy(temps_core::SensitiveActionDecision);

        #[async_trait::async_trait]
        impl temps_core::SensitiveActionAuthorizer for Policy {
            async fn authorize(
                &self,
                action: &SensitiveAction,
                _principal: &temps_core::SensitiveActionPrincipal,
            ) -> Result<
                temps_core::SensitiveActionDecision,
                temps_core::SensitiveActionAuthorizationError,
            > {
                assert_eq!(*action, SensitiveAction::EnableCloudConsoleAccess);
                Ok(self.0.clone())
            }
        }

        struct Records;

        #[async_trait::async_trait]
        impl temps_core::ChangeApprovals for Records {
            async fn request_approval(
                &self,
                request: temps_core::NewChangeRequest,
            ) -> Result<temps_core::ChangeRequestTicket, temps_core::ChangeApprovalError>
            {
                Ok(temps_core::ChangeRequestTicket {
                    id: 6,
                    action: request.action.to_string(),
                    summary: request.summary,
                    expires_at: chrono::Utc::now(),
                })
            }
        }

        fn gate(decision: temps_core::SensitiveActionDecision) -> ApprovalGate {
            ApprovalGate::new(
                Arc::new(Policy(decision)),
                Arc::new(Records),
                Arc::new(temps_core::NoopAuditLogger),
            )
        }

        async fn send(
            method: Method,
            uri: &str,
            body: Option<serde_json::Value>,
            auth: Option<temps_auth::AuthContext>,
        ) -> (StatusCode, Option<String>, serde_json::Value, Vec<String>) {
            let (_temp, service) = cloud_service();
            let gate = gate(temps_core::SensitiveActionDecision::Allow);
            send_to(service, gate, method, uri, body, auth).await
        }

        async fn send_to(
            service: Arc<CloudService>,
            gate: ApprovalGate,
            method: Method,
            uri: &str,
            body: Option<serde_json::Value>,
            auth: Option<temps_auth::AuthContext>,
        ) -> (StatusCode, Option<String>, serde_json::Value, Vec<String>) {
            send_approved(service, gate, method, uri, body, auth, None).await
        }

        async fn send_approved(
            service: Arc<CloudService>,
            gate: ApprovalGate,
            method: Method,
            uri: &str,
            body: Option<serde_json::Value>,
            auth: Option<temps_auth::AuthContext>,
            approved: Option<ApprovedChange>,
        ) -> (StatusCode, Option<String>, serde_json::Value, Vec<String>) {
            let audit = RecordingAudit::new(false);
            let destination = SecurityDestination::new(&service, false);
            let app = cloud_routes(service, audit.clone(), gate, destination, None);
            let (status, content_type, body) =
                call_approved(app, method, uri, body, auth, approved).await;
            (status, content_type, body, audit.recorded())
        }

        /// Records what it was told and whether Cloud notifications were
        /// still on at that moment.
        struct SecurityDestination {
            service: Arc<CloudService>,
            approved: bool,
            told: Mutex<Vec<(&'static str, String, bool)>>,
        }

        impl SecurityDestination {
            fn new(service: &Arc<CloudService>, approved: bool) -> Arc<Self> {
                Arc::new(Self {
                    service: service.clone(),
                    approved,
                    told: Mutex::new(Vec::new()),
                })
            }

            fn told(&self) -> Vec<(&'static str, String, bool)> {
                self.told.lock().expect("not poisoned").clone()
            }
        }

        #[temps_core::async_trait::async_trait]
        impl CloudSecurityDestination for SecurityDestination {
            async fn is_approved(&self) -> bool {
                self.approved
            }

            async fn tell_before_leaving(
                &self,
                operation: &'static str,
                actor: &str,
                _ip_address: Option<&str>,
            ) {
                let on = self.service.feature_switches().notifications;
                self.told
                    .lock()
                    .expect("not poisoned")
                    .push((operation, actor.to_string(), on));
            }
        }

        /// Keeps each audit payload.
        #[derive(Default)]
        struct PayloadAudit(Mutex<Vec<(String, serde_json::Value)>>);

        #[temps_core::async_trait::async_trait]
        impl AuditLogger for PayloadAudit {
            async fn create_audit_log(
                &self,
                operation: &dyn AuditOperation,
            ) -> temps_core::AuditResult<()> {
                let payload = serde_json::from_str(&operation.serialize()?)
                    .expect("an audit payload is JSON");
                self.0
                    .lock()
                    .expect("not poisoned")
                    .push((operation.operation_type(), payload));
                Ok(())
            }
        }

        async fn call(
            app: Router,
            method: Method,
            uri: &str,
            body: Option<serde_json::Value>,
            auth: Option<temps_auth::AuthContext>,
        ) -> (StatusCode, Option<String>, serde_json::Value) {
            call_approved(app, method, uri, body, auth, None).await
        }

        async fn call_approved(
            app: Router,
            method: Method,
            uri: &str,
            body: Option<serde_json::Value>,
            auth: Option<temps_auth::AuthContext>,
            approved: Option<ApprovedChange>,
        ) -> (StatusCode, Option<String>, serde_json::Value) {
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
            if let Some(approved) = approved {
                request.extensions_mut().insert(approved);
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
            (status, content_type, body)
        }

        fn settings_row() -> temps_entities::settings::Model {
            let now = chrono::Utc::now();
            temps_entities::settings::Model {
                id: 1,
                data: serde_json::json!({ "cloud": { "notifications_enabled": true } }),
                created_at: now,
                updated_at: now,
            }
        }

        /// Turn Cloud notifications off, or change another feature, while
        /// they are on; answers what Cloud was told and the audit payload.
        async fn patch_with_notifications_on(
            approved: bool,
            body: serde_json::Value,
        ) -> (Vec<(&'static str, String, bool)>, serde_json::Value) {
            // Read the settings row, update it, then the status lookups.
            let (_temp, service) = cloud_service_on(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results([vec![settings_row()], vec![settings_row()]])
                    .append_query_results(vec![Vec::<temps_entities::settings::Model>::new(); 6]),
            );
            service
                .set_feature_switches(CloudFeatureSwitches {
                    notifications: true,
                    ..CloudFeatureSwitches::default()
                })
                .expect("switches are stored");
            let audit = Arc::new(PayloadAudit::default());
            let destination = SecurityDestination::new(&service, approved);
            let app = cloud_routes(
                service,
                audit.clone(),
                gate(temps_core::SensitiveActionDecision::Allow),
                destination.clone(),
                None,
            );
            let (status, _, answer) = call(
                app,
                Method::PATCH,
                "/cloud/features",
                Some(body),
                Some(principal(Role::Admin)),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let recorded = audit.0.lock().expect("not poisoned").clone();
            assert_eq!(recorded.len(), 1, "{recorded:?}");
            assert_eq!(recorded[0].0, "CLOUD_FEATURES_UPDATED");
            (destination.told(), recorded[0].1.clone())
        }

        mod managed_sign_in_provider;

        #[tokio::test]
        async fn cloud_is_told_before_its_notifications_are_switched_off() {
            let off = serde_json::json!({ "notifications_enabled": false });
            let (told, payload) = patch_with_notifications_on(true, off.clone()).await;
            assert_eq!(told.len(), 1, "{told:?}");
            assert_eq!(told[0].0, "CLOUD_FEATURES_UPDATED");
            assert!(told[0].2, "Cloud was told after it was switched off");
            assert_eq!(payload["receives_security_events"], true, "{payload}");

            // Cloud was never approved: no alert about it.
            let (_, payload) = patch_with_notifications_on(false, off).await;
            assert_ne!(payload["receives_security_events"], true, "{payload}");
        }

        /// Single sign-on settings whose database refuses every query.
        fn failing_oidc() -> Arc<temps_auth::oidc_service::OidcService> {
            let db = Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
                    .into_connection(),
            );
            let encryption = || {
                Arc::new(temps_core::EncryptionService::new_from_password(
                    "failing-oidc-test",
                ))
            };
            Arc::new(temps_auth::oidc_service::OidcService::new(
                db.clone(),
                encryption(),
                Arc::new(temps_auth::UserService::new(db, encryption())),
            ))
        }

        /// Notifications and console access are switched off together and
        /// saved; revoking the console sign-in then fails. The request
        /// fails, and the change is still audited, which is what tells the
        /// other destinations.
        #[tokio::test]
        async fn a_saved_feature_change_is_audited_when_a_later_step_fails() {
            let (_temp, service) = cloud_service_on(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results([vec![settings_row()], vec![settings_row()]])
                    .append_query_results(vec![Vec::<temps_entities::settings::Model>::new(); 6]),
            );
            service
                .set_feature_switches(CloudFeatureSwitches {
                    notifications: true,
                    ..CloudFeatureSwitches::default()
                })
                .expect("switches are stored");
            service.set_oidc_service(failing_oidc());
            let audit = Arc::new(PayloadAudit::default());
            let destination = SecurityDestination::new(&service, true);
            let (status, _, answer) = call(
                cloud_routes(
                    service.clone(),
                    audit.clone(),
                    gate(temps_core::SensitiveActionDecision::Allow),
                    destination,
                    None,
                ),
                Method::PATCH,
                "/cloud/features",
                Some(serde_json::json!({
                    "notifications_enabled": false,
                    "console_access_enabled": false,
                })),
                Some(principal(Role::Admin)),
            )
            .await;

            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
            assert!(!service.feature_switches().notifications);
            let recorded = audit.0.lock().expect("not poisoned").clone();
            assert_eq!(recorded.len(), 1, "{recorded:?}");
            assert_eq!(recorded[0].0, "CLOUD_FEATURES_UPDATED");
            assert_eq!(recorded[0].1["receives_security_events"], true);
        }

        /// Cloud revoked the link; removing the managed backup source then
        /// fails. The request fails, and the disconnect is still audited.
        #[tokio::test]
        async fn a_disconnect_is_audited_when_a_later_step_fails() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("a local port");
            let backend = format!("http://{}/", listener.local_addr().expect("its address"));
            let cloud = Router::new().route("/v1/revoke", post(|| async { StatusCode::OK }));
            tokio::spawn(async move { axum::serve(listener, cloud).await });
            // No managed schedule to release; then the database goes away.
            let (_temp, service) = cloud_service_linked_to(
                Some(&backend),
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results([Vec::<temps_entities::s3_sources::Model>::new()])
                    .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())]),
            );
            service
                .set_feature_switches(CloudFeatureSwitches {
                    notifications: true,
                    ..CloudFeatureSwitches::default()
                })
                .expect("switches are stored");
            let audit = Arc::new(PayloadAudit::default());
            let destination = SecurityDestination::new(&service, true);
            let (status, _, answer) = call(
                cloud_routes(
                    service,
                    audit.clone(),
                    gate(temps_core::SensitiveActionDecision::Allow),
                    destination,
                    None,
                ),
                Method::DELETE,
                "/cloud",
                None,
                Some(principal(Role::Admin)),
            )
            .await;

            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
            let recorded = audit.0.lock().expect("not poisoned").clone();
            assert_eq!(recorded.len(), 1, "{recorded:?}");
            assert_eq!(recorded[0].0, "CLOUD_LINK_DISCONNECTED");
            assert_eq!(recorded[0].1["receives_security_events"], true);
        }

        #[tokio::test]
        async fn another_cloud_feature_is_not_a_change_to_who_is_told() {
            let (told, payload) = patch_with_notifications_on(
                true,
                serde_json::json!({ "telemetry_enabled": false }),
            )
            .await;
            assert!(told.is_empty(), "{told:?}");
            assert_ne!(payload["receives_security_events"], true, "{payload}");
        }

        #[tokio::test]
        async fn cloud_is_told_before_the_instance_is_disconnected() {
            let (_temp, service) = cloud_service();
            service
                .set_feature_switches(CloudFeatureSwitches {
                    notifications: true,
                    ..CloudFeatureSwitches::default()
                })
                .expect("switches are stored");
            let destination = SecurityDestination::new(&service, true);
            let app = cloud_routes(
                service,
                RecordingAudit::new(false),
                gate(temps_core::SensitiveActionDecision::Allow),
                destination.clone(),
                None,
            );
            call(
                app,
                Method::DELETE,
                "/cloud",
                None,
                Some(principal(Role::Admin)),
            )
            .await;
            let told = destination.told();
            assert_eq!(told.len(), 1, "{told:?}");
            assert_eq!(told[0].0, "CLOUD_LINK_DISCONNECTED");
            assert!(told[0].2, "Cloud was told after it was disconnected");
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

        /// Console access makes administrators of the linked organization
        /// administrators here: one administrator alone could otherwise let
        /// a second account of their own in.
        #[tokio::test]
        async fn console_access_waits_for_a_second_person_while_approvals_are_on() {
            let held = temps_core::SensitiveActionDecision::RequireApproval;
            let enable = serde_json::json!({ "console_access_enabled": true });
            for auth in [principal(Role::Admin), key(&[Permission::SettingsWrite])] {
                let (_temp, service) = cloud_service();
                let (status, _, body, audited) = send_to(
                    service.clone(),
                    gate(held.clone()),
                    Method::PATCH,
                    "/cloud/features",
                    Some(enable.clone()),
                    Some(auth),
                )
                .await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
                assert_eq!(body["error_code"], "APPROVAL_REQUIRED");
                assert_eq!(body["action"], "enable_cloud_console_access");
                assert!(audited.is_empty(), "a held switch changes nothing");
                assert!(!service.feature_switches().console_access);
            }

            // Turning it off takes access away: never held.
            let (_temp, service) = cloud_service();
            let (status, _, body, _) = send_to(
                service,
                gate(held),
                Method::PATCH,
                "/cloud/features",
                Some(serde_json::json!({ "console_access_enabled": false })),
                Some(principal(Role::Admin)),
            )
            .await;
            assert_ne!(status, StatusCode::FORBIDDEN, "{body}");
        }

        const LINKED_TENANT: &str = "6f1c2a34-5b6d-4e7f-8a90-1b2c3d4e5f60";

        /// The service, linked to the organization `tenant_id`.
        fn linked_service(tenant_id: &str) -> (tempfile::TempDir, Arc<CloudService>) {
            let temp = tempfile::tempdir().expect("cloud-link state dir");
            let state_dir = temp.path().join("cloud-link");
            std::fs::create_dir_all(&state_dir).expect("state dir");
            std::fs::write(
                state_dir.join("state.json"),
                serde_json::json!({
                    "instance_id": "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d",
                    "base_url": "http://127.0.0.1:9/",
                    "allow_loopback_development": true,
                    "token": "test-link-token",
                    "tenant_id": tenant_id,
                    "account_email": "owner@example.invalid",
                })
                .to_string(),
            )
            .expect("state file");
            cloud_service_in(
                temp,
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres),
            )
        }

        #[derive(Default)]
        struct Captured(Mutex<Vec<temps_core::NewChangeRequest>>);

        #[async_trait::async_trait]
        impl temps_core::ChangeApprovals for Captured {
            async fn request_approval(
                &self,
                request: temps_core::NewChangeRequest,
            ) -> Result<temps_core::ChangeRequestTicket, temps_core::ChangeApprovalError>
            {
                self.0.lock().expect("captured").push(request.clone());
                Ok(temps_core::ChangeRequestTicket {
                    id: 6,
                    action: request.action.to_string(),
                    summary: request.summary,
                    expires_at: chrono::Utc::now(),
                })
            }
        }

        /// Console access lets in the administrators of whatever organization
        /// is linked, and linking another one is not gated while it is off. An
        /// approval is for the organization the approver was shown.
        #[tokio::test]
        async fn an_approval_of_console_access_is_for_the_organization_linked_when_asked() {
            let enable = serde_json::json!({ "console_access_enabled": true });
            let captured = Arc::new(Captured::default());
            let (_temp, service) = linked_service(LINKED_TENANT);
            let (status, ..) = send_to(
                service,
                ApprovalGate::new(
                    Arc::new(Policy(temps_core::SensitiveActionDecision::RequireApproval)),
                    captured.clone(),
                    Arc::new(temps_core::NoopAuditLogger),
                ),
                Method::PATCH,
                "/cloud/features",
                Some(enable.clone()),
                Some(principal(Role::Admin)),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            let held = captured.0.lock().expect("captured").remove(0);
            let shown = held
                .details
                .iter()
                .map(|detail| format!("{}: {}", detail.label, detail.value))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(shown.contains(LINKED_TENANT), "{shown}");
            assert!(shown.contains("owner@example.invalid"), "{shown}");
            assert!(shown.contains("http://127.0.0.1:9/"), "{shown}");

            for (tenant_id, stale) in [
                (LINKED_TENANT, false),
                ("7e2d3b45-6c7e-4f80-9ba1-2c3d4e5f6071", true),
            ] {
                let (_temp, service) = linked_service(tenant_id);
                let approved = ApprovedChange::new(6, "enable_cloud_console_access")
                    .with_precondition(held.precondition.clone());
                let (status, _, body, audited) = send_approved(
                    service.clone(),
                    gate(temps_core::SensitiveActionDecision::RequireApproval),
                    Method::PATCH,
                    "/cloud/features",
                    Some(enable.clone()),
                    Some(principal(Role::Admin)),
                    Some(approved.clone()),
                )
                .await;
                assert_eq!(approved.was_claimed(), !stale, "{body}");
                assert_eq!(
                    body["error_code"] == "APPROVED_CHANGE_STALE",
                    stale,
                    "{status} {body}"
                );
                if stale {
                    assert_eq!(status, StatusCode::CONFLICT);
                    assert!(audited.is_empty(), "nothing changed");
                    assert!(!service.feature_switches().console_access);
                }
            }
        }

        #[tokio::test]
        async fn an_unlinked_installation_says_so_to_the_approver() {
            let shown = super::super::console_access_details(None);
            assert!(shown.iter().any(|detail| detail
                .value
                .starts_with("None: this installation is not linked")));
        }

        /// While console access is on, linking another organization lets its
        /// administrators in, and an enrollment code cannot wait.
        #[tokio::test]
        async fn linking_again_with_console_access_on_is_refused_while_approvals_are_on() {
            for (console_access, refused) in [(true, true), (false, false)] {
                let (_temp, service) = cloud_service();
                service
                    .set_feature_switches(temps_cloud_client::CloudFeatureSwitches {
                        console_access,
                        ..service.feature_switches()
                    })
                    .expect("the switch is stored");
                let (_, _, body, audited) = send_to(
                    service,
                    gate(temps_core::SensitiveActionDecision::RequireApproval),
                    Method::POST,
                    "/cloud/enroll",
                    Some(serde_json::json!({ "enrollment_code": "not-a-code" })),
                    Some(principal(Role::Admin)),
                )
                .await;
                assert_eq!(
                    body["error_code"] == "APPROVAL_NOT_AVAILABLE",
                    refused,
                    "{body}"
                );
                if refused {
                    assert!(audited.is_empty(), "a refused link changes nothing");
                }
            }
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
