// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, TransactionTrait,
};
use serde::Serialize;
use std::sync::OnceLock;
use temps_cloud_client::{
    BackendUrl, CloudError, CloudFeatureSwitches, CloudLink, ConsoleDispatchSlot,
    ConsoleProxyWorker, Enrollment, FirstLinkEnrollment,
};
use temps_cloud_protocol::{
    ManagedBackupCapability, ManagedNotificationAccepted, ManagedNotificationRequest,
};
use temps_config::{ConfigService, ConfigServiceError};
use temps_core::EncryptionService;

use crate::console_oidc_bootstrap::{ConsentTrace, ConsoleAccessConsent, ConsoleOidcApplyFailure};
use temps_core::{
    BackupScheduleAuthority, ManagedBackupArchiveConflict, ManagedBackupSchedule,
    ManagedBackupScheduleProvisioner, ReleasedManagedBackupSchedules,
    DEFAULT_MANAGED_BACKUP_RETENTION_DAYS,
};
use thiserror::Error;
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};
use utoipa::ToSchema;
use uuid::Uuid;

const SETUP_PATH: &str = "/settings/cloud";
const SHUTDOWN_TASK_TIMEOUT: Duration = Duration::from_secs(6);
/// Name given to the auto-provisioned Cloud-managed `s3_sources` row.
/// Distinct from any operator-chosen name so it is unmistakable in the UI.
const MANAGED_BACKUP_SOURCE_NAME: &str = "Temps Cloud managed backups";

#[derive(Debug, Error)]
pub enum CloudServiceError {
    #[error("Could not read managed-control-plane settings: {0}")]
    Configuration(#[from] ConfigServiceError),
    #[error("Managed-control-plane URL is invalid: {reason}")]
    InvalidBackend { reason: String },
    #[error("Managed-control-plane operation failed: {0}")]
    Client(CloudError),
    #[error("Could not persist the managed-control-plane link: {0}")]
    State(temps_cloud_client::state::StateError),
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
    #[error("Could not persist the managed Cloud backup credential: {0}")]
    ManagedBackupCredential(#[from] temps_entities::s3_sources::S3SourceCredentialError),
    #[error("Managing the Cloud backup destination requires an instance administrator with backup permissions")]
    ManagedBackupAdminRequired,
    #[error("Could not set up the backup schedule for the managed destination: {0}")]
    ManagedBackupSchedule(#[from] temps_core::ManagedBackupScheduleError),
    #[error("Could not provision the managed console-access OIDC provider: {0}")]
    ConsoleOidcProvisioning(#[from] temps_auth::oidc_errors::OidcError),
    #[error("Managed console-access OIDC provisioning is not configured on this instance")]
    ConsoleOidcUnavailable,
    /// The continuous WAL archive of these services still writes to the
    /// managed backup destination. Removing it would only unpin them (the
    /// foreign key sets the pin to NULL) while WAL-G kept archiving to the
    /// bucket the disconnect is about to lose access to.
    #[error(
        "The continuous WAL archive of service(s) {service_ids:?} still writes to the Temps \
         Cloud managed backup destination (S3 source {s3_source_id}). Point those archives at \
         another backup destination, then retry the disconnect."
    )]
    ManagedBackupDestinationArchivePinned {
        s3_source_id: i32,
        service_ids: Vec<i32>,
    },
    /// A disconnect that stopped at a step after it had already changed
    /// something: switched Cloud-primary projects back to local span storage
    /// (kept: the safe direction), revoked the managed console provider, or
    /// forgotten the credential. `progress` says which, so each change is
    /// reported and audited although the request failed.
    #[error(
        "Disconnect stopped while {failed_step}, after {}. Cause: {source}",
        progress.describe()
    )]
    DisconnectIncomplete {
        progress: DisconnectProgress,
        failed_step: &'static str,
        #[source]
        source: Box<CloudServiceError>,
    },
}

/// What a disconnect attempt had already done when it stopped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisconnectProgress {
    /// Projects switched back to local span storage since the disconnect was
    /// first attempted, including by attempts that stopped at a later step.
    pub projects_reverted: usize,
    /// Of those, the ones this attempt switched back (the rest were already
    /// reported and audited by an earlier attempt).
    pub reverted_by_this_attempt: usize,
    /// The backup schedules targeting the managed destination this attempt
    /// stopped: the ones enrollment created were deleted, the operator's own
    /// disabled. Neither is undone when a later step fails.
    pub released_backup_schedules: ReleasedManagedBackupSchedules,
    /// This attempt revoked the managed console-access provider.
    pub console_oidc_revoked: bool,
    /// This attempt forgot the Cloud credential: the instance is no longer
    /// linked, and only cleanup after it failed.
    pub link_disconnected: bool,
}

impl DisconnectProgress {
    /// Whether anything was changed that the caller must report and audit.
    pub fn changed_anything(&self) -> bool {
        self.projects_reverted > 0
            || self.released_any_backup_schedule()
            || self.console_oidc_revoked
            || self.link_disconnected
    }

    /// Whether this attempt deleted or disabled any backup schedule.
    pub fn released_any_backup_schedule(&self) -> bool {
        !self.released_backup_schedules.deleted.is_empty()
            || !self.released_backup_schedules.disabled.is_empty()
    }

    /// The sentence the error and the Problem detail carry.
    pub fn describe(&self) -> String {
        let mut done = Vec::new();
        if self.projects_reverted > 0 {
            done.push(format!(
                "{} project(s) were switched back to storing telemetry on this instance (that \
                 change was kept)",
                self.projects_reverted
            ));
        }
        let released = &self.released_backup_schedules;
        if !released.deleted.is_empty() {
            done.push(format!(
                "the backup schedule(s) enrollment created for the managed destination were \
                 deleted (ids {:?})",
                released.deleted
            ));
        }
        if !released.disabled.is_empty() {
            done.push(format!(
                "the backup schedule(s) targeting the managed destination were disabled (ids \
                 {:?}); re-enable them once they point at another destination",
                released.disabled
            ));
        }
        if self.console_oidc_revoked {
            done.push("the managed console-access provider was revoked".to_string());
        }
        if self.link_disconnected {
            done.push(
                "the instance was disconnected from Temps Cloud; only cleanup after it failed, \
                 so there is nothing to retry"
                    .to_string(),
            );
        } else {
            done.push("the Cloud link is still active; retry the disconnect".to_string());
        }
        done.join("; ")
    }
}

/// What a completed [`CloudService::disconnect`] did.
#[derive(Debug)]
pub struct Disconnected {
    pub status: CloudStatus,
    pub backup_credential_revoked: bool,
    pub console_oidc_revoked: bool,
    /// The backup schedules this attempt deleted or disabled.
    pub released_backup_schedules: ReleasedManagedBackupSchedules,
    /// Projects switched back to local span storage since the disconnect was
    /// first attempted, including by attempts that stopped at a later step.
    pub projects_reverted: usize,
    /// Of those, the ones this attempt switched back.
    pub reverted_by_this_attempt: usize,
}

/// Wrap a failure after the disconnect changed something, so it says what was
/// changed and which step failed. A failure before any change is returned
/// as it is.
fn disconnect_incomplete(
    progress: DisconnectProgress,
    failed_step: &'static str,
) -> impl FnOnce(CloudServiceError) -> CloudServiceError {
    move |source| {
        if !progress.changed_anything() {
            return source;
        }
        CloudServiceError::DisconnectIncomplete {
            progress,
            failed_step,
            source: Box::new(source),
        }
    }
}

/// Refuse when a service's continuous WAL archive is pinned to the managed
/// backup destination (`s3_source_id`, or any Cloud-managed source when
/// `None`); see [`CloudServiceError::ManagedBackupDestinationArchivePinned`].
/// One query either way.
async fn refuse_archive_pinned_destination<C: sea_orm::ConnectionTrait>(
    db: &C,
    s3_source_id: Option<i32>,
) -> Result<(), CloudServiceError> {
    use temps_entities::external_services::Column as Service;
    let pinned_to = match s3_source_id {
        Some(id) => Service::ContinuousArchiveS3SourceId.eq(id),
        None => Service::ContinuousArchiveS3SourceId.in_subquery(
            sea_orm::sea_query::Query::select()
                .column(temps_entities::s3_sources::Column::Id)
                .from(temps_entities::s3_sources::Entity)
                .and_where(temps_entities::s3_sources::Column::ManagedByCloud.eq(true))
                .to_owned(),
        ),
    };
    let pinned: Vec<(i32, Option<i32>)> = temps_entities::external_services::Entity::find()
        .select_only()
        .column(Service::Id)
        .column(Service::ContinuousArchiveS3SourceId)
        .filter(pinned_to)
        .order_by_asc(Service::Id)
        .into_tuple()
        .all(db)
        .await?;
    let Some(s3_source_id) = pinned.iter().find_map(|(_, source_id)| *source_id) else {
        return Ok(());
    };
    Err(CloudServiceError::ManagedBackupDestinationArchivePinned {
        s3_source_id,
        service_ids: pinned
            .into_iter()
            .map(|(service_id, _)| service_id)
            .collect(),
    })
}

/// Outcome of attempting to provision a Cloud-managed backup source as part
/// of [`CloudService::enroll`]. Never turns enrollment itself into a failure
/// — a tenant without managed backups, or a backend that is not ready yet,
/// still gets a fully linked instance.
#[derive(Debug, Clone, PartialEq)]
pub enum ManagedBackupOutcome {
    /// Cloud reported `configured: false` (tier does not include managed
    /// backups, or the backend has not provisioned one yet).
    NotConfigured { reason: Option<String> },
    /// A Cloud-managed `s3_sources` row now exists (inserted, or rotated
    /// in place against the same bucket it already pointed at).
    Provisioned,
    /// Cloud returned a *different* `bucket_name` than the one already on
    /// record for this instance's managed source. The credential was still
    /// rotated in place — refusing would strand the instance without a
    /// usable managed source — but this should never happen under a correct
    /// backend contract (the tenant->bucket mapping must be a stable 1:1
    /// record, established once): it either means an unannounced storage
    /// migration on Cloud's side, or a backend bug re-provisioning a fresh
    /// bucket per call. Either way, backups already written under the
    /// previous bucket are now orphaned from this instance's `s3_sources`
    /// row and invisible in the UI, so this is surfaced loudly rather than
    /// treated as a routine rotation.
    ProvisionedBucketChanged {
        previous_bucket_name: String,
        new_bucket_name: String,
    },
    /// The capability call or the local persistence failed. Enrollment still
    /// succeeded; the reason is logged and available here for the caller to
    /// decide whether to surface it.
    Unavailable(String),
}

/// What [`CloudService::apply_bootstrap_backend_url`] did.
///
/// A `TEMPS_CLOUD_BACKEND_URL` bootstrap has no operator behind it, so
/// "someone linked this instance first" is a normal outcome rather than an
/// error: the operator's choice of backend wins and the bootstrap input is
/// dropped. Distinguishing the two is what lets the caller log which
/// happened instead of reporting a silent success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapBackendUrlOutcome {
    /// `cloud.backend_url` now holds the bootstrap value, and the instance
    /// was still unlinked when it was written.
    Applied,
    /// A link already existed, so nothing was written. The established
    /// link's backend stands.
    AlreadyLinked,
}

/// Outcome of upserting the local `managed_by_cloud` row, distinguishing a
/// routine credential rotation from one that landed on a different bucket
/// than what was already on record (see [`ManagedBackupOutcome::ProvisionedBucketChanged`]).
enum UpsertOutcome {
    /// The managed source did not exist yet and was inserted: the moment
    /// the destination gets its default schedule (ADR-044).
    Created,
    SameBucket,
    BucketChanged {
        previous_bucket_name: String,
        new_bucket_name: String,
    },
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CloudCapability {
    pub configured: bool,
    pub reason: Option<String>,
    pub setup_path: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CloudAiCapability {
    pub configured: bool,
    pub reason: Option<String>,
    pub setup_path: String,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManagedBackupSetupStatus {
    Disabled,
    Ready,
    NeedsSetup,
    SubscriptionRequired,
    Unavailable,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManagedBackupSetupAction {
    None,
    Retry,
    RenewSubscription,
}

#[derive(Debug, Clone, Serialize, ToSchema, PartialEq, Eq)]
pub struct ManagedBackupSetup {
    pub status: ManagedBackupSetupStatus,
    pub ready: bool,
    pub message: String,
    pub action: ManagedBackupSetupAction,
    /// The schedule that writes to the managed destination, when one does.
    /// `None` on a ready destination means nothing backs up to Cloud yet:
    /// the console offers to create the nightly schedule (ADR-044).
    pub schedule: Option<ManagedBackupSchedule>,
    /// The `s3_sources` row of the managed destination, when it exists, so a
    /// client can repoint a conflicting service at it.
    pub managed_s3_source_id: Option<i32>,
    /// Services whose continuous archive is pinned elsewhere. Each fails
    /// under the nightly Cloud schedule until repointed (ADR-044).
    pub archive_conflicts: Vec<ManagedBackupArchiveConflict>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CloudStatus {
    pub status: String,
    pub status_message: String,
    pub health: String,
    pub health_message: String,
    #[schema(value_type = Option<String>)]
    pub instance_id: Option<Uuid>,
    pub account_email: Option<String>,
    pub spooled_spans: usize,
    pub backend_url: String,
    pub telemetry_enabled: bool,
    pub backups_enabled: bool,
    pub notifications_enabled: bool,
    /// ADR-045 §5: whether this instance currently permits Temps Cloud to
    /// open its console over the console-proxy tunnel.
    pub console_access_enabled: bool,
    pub managed_backup_setup: ManagedBackupSetup,
}

pub struct CloudService {
    link: Arc<CloudLink>,
    config: Arc<ConfigService>,
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    cancel: watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    backup_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    backup_credential_rotation_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    heartbeat_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// ADR-094: the Temps Cloud console session re-check.
    console_session_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    lifecycle_notify_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// ADR-045 §3: the console-proxy connection task and its own stop
    /// switch. Separate from `cancel` because the worker owns a dedicated
    /// `watch` channel (`ConsoleProxyWorker::spawn` returns it) rather than
    /// subscribing to the service-wide one.
    console_proxy_task: Mutex<Option<(tokio::task::JoinHandle<()>, watch::Sender<bool>)>>,
    /// Lets [`Self::wake_backup_mirror`] pull the next sweep tick forward the
    /// moment a local backup finishes, instead of it waiting behind whatever
    /// backoff `backup_mirror::run` is currently sitting on. See the comment
    /// on that `select!` arm for why this matters.
    backup_mirror_wake: Arc<Notify>,
    allow_loopback_development: bool,
    configuration_issue: RwLock<Option<String>>,
    managed_backup_setup: RwLock<Option<ManagedBackupSetup>>,
    /// Serialize destination changes with consent, credential replacement,
    /// rotation and disconnect. Acquire after the feature or enrollment lock.
    managed_backup_reconcile_lock: AsyncMutex<()>,
    /// Serializes everything that decides *which backend this instance is
    /// linked to*: [`Self::enroll_link`], [`Self::enroll_link_if_unlinked`]
    /// and [`Self::apply_bootstrap_backend_url`].
    ///
    /// `CloudLink` already makes the credential write itself atomic, but the
    /// backend URL that enrollment redeems against lives in the settings row,
    /// one layer out. Without this lock an operator enrollment could complete
    /// between the bootstrap's "is this instance linked?" check and its
    /// `cloud.backend_url` write, leaving the settings row naming one backend
    /// and the persisted credential another -- which the next boot rejects as
    /// `BackendChangeRequiresDisconnect` -- i.e. `configuration_invalid`,
    /// blocking Cloud entirely.
    ///
    /// Held across the enrollment round-trip on purpose: the window to close
    /// *is* that round-trip. It is bounded by the Cloud client's own request
    /// timeout, and enrollment happens at most a handful of times in an
    /// instance's life, so nothing on a hot path ever waits here.
    enrollment_lock: AsyncMutex<()>,
    /// Creates the nightly schedule for the managed destination (ADR-044).
    /// Registered by the backup plugin and handed over once every service
    /// exists, so the two crates stay independent.
    schedule_provisioner: OnceLock<Arc<dyn ManagedBackupScheduleProvisioner>>,
    /// The plan's retention, from the last managed backup capability Cloud
    /// answered. Outer `None`: no capability read yet this process, so the
    /// value must be fetched before a schedule is created. Inner `None`:
    /// Cloud answered without a figure (older backend), so the default
    /// applies.
    managed_backup_retention_days: RwLock<Option<Option<u16>>>,
    /// ADR-045 §4: provisions/revokes the managed `oidc_providers` row for
    /// console access. `OnceLock` rather than a constructor argument because
    /// `temps-auth`'s `OidcService` is registered by a different plugin;
    /// two-phase plugin init hands it over once both exist (see
    /// `CloudPlugin::initialize_plugin_services`), the same pattern
    /// `schedule_provisioner` above already uses for `temps-backup`. `None`
    /// on a build with no auth plugin registered (never happens in practice,
    /// but the console-proxy path degrades to "no managed provider" rather
    /// than panicking).
    oidc_provisioner: OnceLock<Arc<temps_auth::oidc_service::OidcService>>,
    /// ADR-045 §1/§5: tracks `cloud.console_access_enabled` for
    /// `ConsoleProxyWorker::spawn`'s `enabled` parameter. Updated from
    /// settings at `initialize()`/enrollment time and by
    /// [`Self::update_feature_switches`]; flipped to `false` on
    /// [`Self::disconnect`]. A `watch` channel (not the plain atomics
    /// `CloudLink` uses for the other three switches) because the
    /// console-proxy connection task needs to `.changed()` on it to open or
    /// close the tunnel without polling.
    console_access_tx: watch::Sender<bool>,
    feature_update_lock: AsyncMutex<()>,
}

impl CloudService {
    pub fn new(
        link: Arc<CloudLink>,
        config: Arc<ConfigService>,
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        allow_loopback_development: bool,
    ) -> Self {
        let (cancel, _) = watch::channel(false);
        let (console_access_tx, _) = watch::channel(false);
        Self {
            link,
            config,
            db,
            encryption,
            cancel,
            task: Mutex::new(None),
            backup_task: Mutex::new(None),
            backup_credential_rotation_task: Mutex::new(None),
            heartbeat_task: Mutex::new(None),
            console_session_task: Mutex::new(None),
            lifecycle_notify_task: Mutex::new(None),
            console_proxy_task: Mutex::new(None),
            backup_mirror_wake: Arc::new(Notify::new()),
            allow_loopback_development,
            configuration_issue: RwLock::new(None),
            managed_backup_setup: RwLock::new(None),
            managed_backup_reconcile_lock: AsyncMutex::new(()),
            enrollment_lock: AsyncMutex::new(()),
            schedule_provisioner: OnceLock::new(),
            managed_backup_retention_days: RwLock::new(None),
            oidc_provisioner: OnceLock::new(),
            console_access_tx,
            feature_update_lock: AsyncMutex::new(()),
        }
    }

    /// Wire the managed-OIDC provisioner in once `temps-auth` has registered
    /// it. Idempotent, mirroring [`Self::set_schedule_provisioner`].
    pub fn set_oidc_service(&self, oidc_service: Arc<temps_auth::oidc_service::OidcService>) {
        let _ = self.oidc_provisioner.set(oidc_service);
    }

    /// Tracks `cloud.console_access_enabled` for
    /// `ConsoleProxyWorker::spawn`'s `enabled: watch::Receiver<bool>`
    /// parameter (ADR-045 §1); see [`Self::start_console_proxy_worker`].
    pub fn console_access_enabled_rx(&self) -> watch::Receiver<bool> {
        self.console_access_tx.subscribe()
    }

    /// Read-only snapshot, for status/tests.
    pub fn console_access_enabled(&self) -> bool {
        *self.console_access_tx.borrow()
    }

    /// Publish `settings.cloud.console_access_enabled` to
    /// [`Self::console_access_enabled_rx`]. A no-op send when the value has
    /// not changed, so subscribers only wake on a real transition.
    fn apply_console_access_from_settings(&self, settings: &temps_config::AppSettings) {
        let enabled = settings.cloud.console_access_enabled;
        self.console_access_tx.send_if_modified(|current| {
            if *current == enabled {
                false
            } else {
                *current = enabled;
                true
            }
        });
    }

    /// Consume the `<TEMPS_DATA_DIR>/cloud-oidc.json` first-boot bootstrap
    /// file at `path`, if present: parse it, apply it via
    /// [`Self::apply_bootstrap_console_oidc_config`], and delete it. A thin wrapper
    /// around [`crate::console_oidc_bootstrap::apply_console_oidc_bootstrap_file_with`]
    /// so that function stays testable without a real `CloudService`.
    pub async fn apply_console_oidc_bootstrap_file(
        &self,
        path: &std::path::Path,
        route_table: &dyn temps_core::route_table::RouteTableRefresher,
    ) -> Result<
        crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome,
        crate::console_oidc_bootstrap::ConsoleOidcBootstrapError,
    > {
        let mut outcome =
            crate::console_oidc_bootstrap::apply_console_oidc_bootstrap_file_with(path, |config| {
                self.apply_bootstrap_console_oidc_config(config)
            })
            .await?;
        if let crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome::Applied {
            telemetry,
            external_url,
            ..
        } = &mut outcome
        {
            if *telemetry == crate::console_oidc_bootstrap::TelemetryConsent::Requested {
                *telemetry = self.apply_bootstrap_telemetry_consent().await;
            }
            if let crate::SuppliedExternalUrl::Requested { url } = external_url {
                *external_url = crate::bootstrap_external_url::apply_supplied_external_url(
                    &self.config,
                    route_table,
                    url,
                )
                .await;
            }
        }
        Ok(outcome)
    }

    /// Turn telemetry export on because the bootstrap file asked for it (see
    /// [`crate::console_oidc_bootstrap::TelemetryConsent`]). Never fails the
    /// bootstrap: console access has already been applied, and a plane that
    /// cannot switch export on keeps working locally -- the failure is
    /// returned for the caller to log and audit.
    async fn apply_bootstrap_telemetry_consent(
        &self,
    ) -> crate::console_oidc_bootstrap::TelemetryConsent {
        use crate::console_oidc_bootstrap::TelemetryConsent;
        let _update = self.feature_update_lock.lock().await;
        let previous = self.link.feature_switches();
        let updated = match self.config.grant_bootstrap_telemetry_consent().await {
            Ok(Some(updated)) => updated,
            Ok(None) => return TelemetryConsent::AlreadyDecided,
            Err(error) => {
                return TelemetryConsent::Failed {
                    reason: error.to_string(),
                }
            }
        };
        if previous.telemetry {
            return TelemetryConsent::AlreadyEnabled;
        }
        match self.publish_cloud_switches(&updated) {
            Ok(new) => TelemetryConsent::GrantedByBootstrap { previous, new },
            Err(error) => TelemetryConsent::Failed {
                reason: error.to_string(),
            },
        }
    }

    /// Wire the backup scheduler in once it is registered. Idempotent.
    pub fn set_schedule_provisioner(&self, provisioner: Arc<dyn ManagedBackupScheduleProvisioner>) {
        let _ = self.schedule_provisioner.set(provisioner);
    }

    fn set_managed_backup_retention_days(&self, days: Option<u16>) {
        *self
            .managed_backup_retention_days
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(days);
    }

    /// The retention to create a schedule with, once a capability has been
    /// read this process. `None` means nothing has been read yet.
    fn loaded_retention_days(&self) -> Option<u16> {
        self.managed_backup_retention_days
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .map(|days| days.unwrap_or(DEFAULT_MANAGED_BACKUP_RETENTION_DAYS))
    }

    /// The plan's retention, fetching the capability first when this process
    /// has not read one yet (a restart, say). A schedule is never created
    /// from a guessed figure: a 30-day plan must not end up with a 7-day
    /// schedule because the capability was not loaded.
    async fn plan_retention_days(
        &self,
        s3_source_id: i32,
        authority: BackupScheduleAuthority,
    ) -> Result<u16, CloudServiceError> {
        if let Some(days) = self.loaded_retention_days() {
            return Ok(days);
        }
        let outcome = self.provision_managed_backup_source(authority).await;
        self.loaded_retention_days().ok_or_else(|| {
            temps_core::ManagedBackupScheduleError::Create {
                s3_source_id,
                reason: format!(
                    "Temps Cloud did not answer the plan's retention ({}); retry once the link is healthy",
                    managed_backup_setup_from_outcome(&outcome).message
                ),
            }
            .into()
        })
    }

    /// Stop the schedules that write to the managed destination before its
    /// credential is revoked. Nothing to do without a destination or a
    /// scheduler.
    async fn release_managed_backup_schedules(
        &self,
    ) -> Result<ReleasedManagedBackupSchedules, CloudServiceError> {
        let Some(source_id) = self.managed_backup_source_id().await? else {
            return Ok(ReleasedManagedBackupSchedules::default());
        };
        let Some(provisioner) = self.schedule_provisioner.get() else {
            return Ok(ReleasedManagedBackupSchedules::default());
        };
        let released = provisioner.release_schedules_for_source(source_id).await?;
        if !released.deleted.is_empty() || !released.disabled.is_empty() {
            tracing::info!(
                s3_source_id = source_id,
                deleted = ?released.deleted,
                disabled = ?released.disabled,
                "released the backup schedules targeting the Temps Cloud destination"
            );
        }
        Ok(released)
    }

    async fn managed_backup_source_id(&self) -> Result<Option<i32>, CloudServiceError> {
        Ok(temps_entities::s3_sources::Entity::find()
            .filter(temps_entities::s3_sources::Column::ManagedByCloud.eq(true))
            .one(self.db.as_ref())
            .await?
            .map(|source| source.id))
    }

    /// Attach the schedule that targets the managed destination to a setup
    /// that is otherwise ready. A lookup failure is logged and leaves the
    /// field empty: status must keep answering when the scheduler cannot.
    async fn with_schedule(&self, setup: ManagedBackupSetup) -> ManagedBackupSetup {
        if !setup.ready {
            return setup;
        }
        let Some(provisioner) = self.schedule_provisioner.get() else {
            return setup;
        };
        let source_id = match self.managed_backup_source_id().await {
            Ok(Some(id)) => id,
            Ok(None) => return setup,
            Err(error) => {
                tracing::warn!(%error, "could not look up the managed backup source for its schedule");
                return setup;
            }
        };
        let schedule = match provisioner.schedule_for_source(source_id).await {
            Ok(schedule) => schedule,
            Err(error) => {
                tracing::warn!(%error, "could not read the managed destination's backup schedule");
                return ManagedBackupSetup {
                    managed_s3_source_id: Some(source_id),
                    ..setup
                };
            }
        };
        let archive_conflicts = match provisioner.archive_conflicts_for_source(source_id).await {
            Ok(conflicts) => conflicts,
            Err(error) => {
                tracing::warn!(%error, "could not check which services archive elsewhere");
                Vec::new()
            }
        };
        ManagedBackupSetup {
            schedule,
            managed_s3_source_id: Some(source_id),
            archive_conflicts,
            ..setup
        }
    }

    /// Create the nightly schedule for the managed destination unless one
    /// already targets it, and answer the setup with the schedule attached.
    /// The operator-facing entry point behind "Create nightly schedule";
    /// enrollment calls the same path when it first creates the destination.
    ///
    /// The schedule backs up every database and the control plane, so only
    /// [`BackupScheduleAuthority::InstanceAdmin`] may create it (NV1); a
    /// scoped caller gets [`temps_core::ManagedBackupScheduleError::NotAuthorized`]
    /// before any lookup or Cloud call.
    pub async fn ensure_managed_backup_schedule(
        &self,
        authority: BackupScheduleAuthority,
    ) -> Result<ManagedBackupSetup, CloudServiceError> {
        if !authority.is_instance_admin() {
            let s3_source_id = self.managed_backup_source_id().await?.unwrap_or(0);
            return Err(
                temps_core::ManagedBackupScheduleError::NotAuthorized { s3_source_id }.into(),
            );
        }
        let _guard = self.managed_backup_reconcile_lock.lock().await;
        if !self.link.feature_switches().backups {
            return Ok(default_managed_backup_setup(false));
        }
        let setup = match self.managed_backup_setup() {
            Some(setup) => setup,
            None if self.has_managed_backup_source().await? => ready_managed_backup_setup(),
            None => default_managed_backup_setup(self.link.feature_switches().backups),
        };
        let Some(source_id) = self.managed_backup_source_id().await? else {
            return Ok(setup);
        };
        let provisioner = self.schedule_provisioner.get().ok_or_else(|| {
            temps_core::ManagedBackupScheduleError::Create {
                s3_source_id: source_id,
                reason: "the backup plugin is not enabled on this instance".to_string(),
            }
        })?;
        let retention_days = self.plan_retention_days(source_id, authority).await?;
        let schedule = provisioner
            .ensure_schedule_for_source(source_id, retention_days, authority)
            .await?;
        tracing::info!(
            schedule_id = schedule.id,
            retention_days = schedule.retention_period,
            "backup schedule targets the Temps Cloud managed destination"
        );
        let archive_conflicts = provisioner
            .archive_conflicts_for_source(source_id)
            .await
            .unwrap_or_default();
        Ok(ManagedBackupSetup {
            schedule: Some(schedule),
            managed_s3_source_id: Some(source_id),
            archive_conflicts,
            ..setup
        })
    }

    fn set_configuration_issue(&self, issue: Option<String>) {
        *self
            .configuration_issue
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = issue;
    }

    fn configuration_issue(&self) -> Option<String> {
        self.configuration_issue
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_managed_backup_setup(&self, setup: ManagedBackupSetup) {
        *self
            .managed_backup_setup
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(setup);
    }

    fn managed_backup_setup(&self) -> Option<ManagedBackupSetup> {
        self.managed_backup_setup
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn start_flusher(&self) {
        let mut task = self
            .task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if task.is_none() {
            let link = self.link.clone();
            let cancel = self.cancel.subscribe();
            *task = Some(tokio::spawn(async move {
                temps_cloud_client::flusher::run(link, cancel).await;
            }));
        }
    }

    pub fn start_backup_mirror(
        &self,
        db: Arc<sea_orm::DatabaseConnection>,
        encryption: Arc<temps_core::EncryptionService>,
    ) {
        let mut task = self
            .backup_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if task.is_none() {
            tracing::info!("Cloud service launching backup mirror task");
            let link = self.link.clone();
            let cancel = self.cancel.subscribe();
            let wake = self.backup_mirror_wake.clone();
            *task = Some(tokio::spawn(async move {
                crate::backup_mirror::run(link, db, encryption, cancel, wake).await;
            }));
        } else {
            tracing::debug!("Cloud backup mirror task is already registered");
        }
    }

    /// Pull the backup mirror's next sweep tick forward immediately, rather
    /// than leaving it to whatever backoff it currently sits on. Called by
    /// [`crate::lifecycle_notify::run`] right after a local backup completes.
    pub fn wake_backup_mirror(&self) {
        self.backup_mirror_wake.notify_one();
    }

    /// Launch the background loop that keeps the Cloud-managed backup
    /// credential from ever going stale. Cloud-issued credentials are
    /// ephemeral — expiring at least daily by contract — so a linked
    /// instance that only ever provisioned once at enroll time would start
    /// silently failing every backup once that credential expired. This
    /// re-fetches and rotates it well inside that window regardless.
    pub fn start_backup_credential_rotation(self: &Arc<Self>) {
        let mut task = self
            .backup_credential_rotation_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if task.is_none() {
            tracing::info!("Cloud service launching backup credential rotation task");
            let service = self.clone();
            let cancel = self.cancel.subscribe();
            *task = Some(tokio::spawn(async move {
                crate::backup_credential_rotation::run(service, cancel).await;
            }));
        } else {
            tracing::debug!("Cloud backup credential rotation task is already registered");
        }
    }

    /// Launch the heartbeat sender: a dedicated liveness signal on the
    /// management channel, independent of whatever telemetry or backups this
    /// instance does or does not have to ship. Like the backup mirror, it is
    /// safe to spawn unconditionally at startup -- it self-gates on
    /// [`temps_cloud_client::CloudLink::is_linked`] every cycle, so it starts
    /// working the moment the instance links and goes quiet (cheaply) the
    /// moment it disconnects, with no separate start/stop wiring needed.
    ///
    /// Reports the worker count from the local database in the background.
    pub fn start_heartbeat_sender(&self) {
        let mut task = self
            .heartbeat_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if task.is_none() {
            tracing::info!("Cloud service launching heartbeat sender task");
            let link = self.link.clone();
            let cancel = self.cancel.subscribe();
            let provider = Arc::new(temps_cloud_client::status_provider::WorkerStatusProvider(
                self.db.clone(),
            ));
            // ADR-094: with an auth plugin, this instance applies Cloud's
            // signed console logouts and says so in its `Hello`.
            let console_logout = self.oidc_provisioner.get().map(|oidc| {
                Arc::new(crate::console_sessions::ConsoleLogoutAdapter::new(
                    oidc.clone(),
                )) as Arc<dyn temps_cloud_client::ConsoleLogoutSink>
            });
            *task = Some(tokio::spawn(async move {
                temps_cloud_client::heartbeat::run_with_console_logout(
                    link,
                    cancel,
                    Some(provider),
                    console_logout,
                )
                .await;
            }));
        } else {
            tracing::debug!("Cloud heartbeat sender task is already registered");
        }
    }

    /// ADR-094: re-check Temps Cloud console sessions with Cloud every minute
    /// and end the ones Cloud no longer vouches for. Safe to start
    /// unconditionally: without the Cloud-managed provider each pass is one
    /// local query that finds nothing to do.
    pub fn start_console_session_checker(&self) {
        let mut task = self
            .console_session_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if task.is_some() {
            return;
        }
        let Some(oidc) = self.oidc_provisioner.get().cloned() else {
            tracing::debug!("no OidcService registered; no Temps Cloud console sessions to check");
            return;
        };
        let cancel = self.cancel.subscribe();
        *task = Some(tokio::spawn(crate::console_sessions::run_session_checker(
            oidc, cancel,
        )));
    }

    /// Launch the backup lifecycle notifier: subscribes to the job queue and
    /// pushes started/completed/failed events to Cloud as they happen. Safe
    /// to spawn unconditionally -- like the heartbeat sender, it self-gates
    /// on [`temps_cloud_client::CloudLink::is_linked`] per event rather than
    /// needing separate start/stop wiring.
    pub fn start_backup_lifecycle_notify(self: &Arc<Self>, queue: Arc<dyn temps_core::JobQueue>) {
        let mut task = self
            .lifecycle_notify_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if task.is_none() {
            tracing::info!("Cloud service launching backup lifecycle notifier task");
            let service = self.clone();
            *task = Some(tokio::spawn(async move {
                crate::lifecycle_notify::run(service, queue).await;
            }));
        } else {
            tracing::debug!("Cloud backup lifecycle notifier task is already registered");
        }
    }

    /// ADR-045 §3: launch the console-proxy worker that lets Temps Cloud
    /// reach this instance's console through the outbound tunnel. Safe to
    /// spawn unconditionally at startup: it does nothing until the link is
    /// established *and* `cloud.console_access_enabled` is on (both are
    /// re-checked before every connection attempt), and a mid-connection
    /// flip to off closes the tunnel. `dispatch` is the slot the host
    /// process fills with the console router once that router exists.
    pub fn start_console_proxy_worker(self: &Arc<Self>, dispatch: ConsoleDispatchSlot) {
        let mut task = self
            .console_proxy_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if task.is_none() {
            tracing::info!("Cloud service launching console-proxy worker task");
            let sink = Arc::new(crate::console_oidc::ConsoleOidcAdapter::new(self.clone()));
            *task = Some(ConsoleProxyWorker::spawn(
                self.link.clone(),
                self.console_access_enabled_rx(),
                dispatch,
                sink,
            ));
        } else {
            tracing::debug!("Cloud console-proxy worker task is already registered");
        }
    }

    pub fn link(&self) -> Arc<CloudLink> {
        self.link.clone()
    }

    /// Apply explicit persisted operator consent. Enrollment does not call
    /// this method and therefore cannot enable exports by itself.
    pub fn set_feature_switches(
        &self,
        switches: CloudFeatureSwitches,
    ) -> Result<(), CloudServiceError> {
        self.link
            .set_feature_switches(switches)
            .map_err(CloudServiceError::State)
    }

    pub fn feature_switches(&self) -> CloudFeatureSwitches {
        self.link.feature_switches()
    }

    /// Tell the link whether a Cloud-managed backup destination exists locally.
    ///
    /// The backup mirror keys off this rather than off the export consent
    /// switch: once `s3_sources.managed_by_cloud` exists, completed backups are
    /// physically written into a Cloud-owned bucket, and only the mirror can
    /// give Cloud a record of them. Refreshed from the row itself, which is the
    /// single source of truth, rather than inferred from settings.
    async fn refresh_managed_backup_destination(&self) {
        match self.has_managed_backup_source().await {
            Ok(present) => self.link.set_managed_backup_destination(present),
            Err(error) => tracing::error!(
                %error,
                "could not determine whether a Cloud-managed backup destination exists; \
                 leaving backup mirroring gated on the export consent switch"
            ),
        }
    }

    pub async fn initialize(&self) -> Result<(), CloudServiceError> {
        // Before any early return below: a degraded Cloud configuration must
        // not make the instance forget that its backups are already landing in
        // a Cloud-managed bucket.
        self.refresh_managed_backup_destination().await;
        let settings = match self.config.get_settings().await {
            Ok(settings) => settings,
            Err(error) => {
                tracing::error!(%error, "Cloud settings unavailable; Cloud integration disabled");
                if let Err(state_error) = self
                    .link
                    .set_feature_switches(CloudFeatureSwitches::default())
                {
                    tracing::error!(%state_error, "could not purge Cloud telemetry while disabling integration");
                }
                self.link
                    .block_outbound("Cloud settings are unavailable; fix local settings and retry");
                self.set_configuration_issue(Some(
                    "Cloud settings could not be loaded. Check the server logs, then retry."
                        .to_string(),
                ));
                self.start_flusher();
                return Ok(());
            }
        };
        self.apply_console_access_from_settings(&settings);
        if let Err(state_error) = self.link.set_feature_switches(CloudFeatureSwitches {
            telemetry: settings.cloud.telemetry_enabled,
            backups: settings.cloud.backups_enabled,
            notifications: settings.cloud.notifications_enabled,
            console_access: settings.cloud.console_access_enabled,
        }) {
            tracing::error!(%state_error, "Cloud consent state could not be applied; outbound operations blocked");
            self.link.block_outbound(
                "telemetry consent state could not be persisted; repair the Cloud link state",
            );
            self.set_configuration_issue(Some(
                "Cloud telemetry consent could not be persisted. Check the server logs before reconnecting."
                    .to_string(),
            ));
            self.start_flusher();
            return Ok(());
        }
        let backend = match parse_backend(
            &settings.cloud.backend_url,
            self.allow_loopback_development || self.link.allows_loopback_development(),
        ) {
            Ok(backend) => backend,
            Err(error) => {
                tracing::error!(%error, "Cloud backend configuration invalid; Cloud integration disabled");
                if let Err(state_error) = self
                    .link
                    .set_feature_switches(CloudFeatureSwitches::default())
                {
                    tracing::error!(%state_error, "could not purge Cloud telemetry while disabling invalid integration");
                }
                self.link
                    .block_outbound("the configured backend URL is invalid; update Cloud settings");
                self.set_configuration_issue(Some(format!(
                    "Cloud backend configuration is invalid: {error}. Update it in Cloud settings."
                )));
                self.start_flusher();
                return Ok(());
            }
        };
        if let Err(error) = self.link.configure(backend) {
            if matches!(
                error,
                temps_cloud_client::state::StateError::UnreadableStateBlocksMutation { .. }
            ) {
                tracing::error!(%error, "Cloud service started with unreadable link state");
            } else {
                tracing::error!(%error, "Cloud link configuration could not be applied; Cloud integration disabled");
                if let Err(state_error) = self
                    .link
                    .set_feature_switches(CloudFeatureSwitches::default())
                {
                    tracing::error!(%state_error, "could not purge Cloud telemetry after configuration failure");
                }
                self.link.block_outbound(
                    "the configured Cloud link could not be applied; check server logs",
                );
                self.set_configuration_issue(Some(
                    "Cloud link configuration could not be applied. Check the server logs and Cloud settings."
                        .to_string(),
                ));
            }
        } else {
            self.set_configuration_issue(None);
            self.record_link_binding().await;
        }
        self.start_flusher();
        Ok(())
    }

    /// Record the link this server applied as its database's link, so a tool
    /// that loads a link from a data directory can tell whether it is this
    /// database's. Best effort: a failure leaves the previous record, which
    /// that tool then refuses to send under, so nothing leaves under a link
    /// the database has not been seen with.
    async fn record_link_binding(&self) {
        let Some(destination) = self.link.destination() else {
            return;
        };
        if let Err(error) =
            crate::link_binding::record_link_binding(self.db.as_ref(), &destination).await
        {
            tracing::warn!(
                %error,
                "Could not record which Cloud link belongs to this database; the standalone Cloud telemetry backfill refuses to send until the server records it"
            );
        }
    }

    pub async fn capability(&self) -> CloudCapability {
        match self.config.get_settings().await {
            Ok(settings) => {
                match parse_backend(
                    &settings.cloud.backend_url,
                    self.allow_loopback_development || self.link.allows_loopback_development(),
                ) {
                    Ok(_) => CloudCapability {
                        configured: true,
                        reason: None,
                        setup_path: SETUP_PATH.to_string(),
                    },
                    Err(error) => CloudCapability {
                        configured: false,
                        reason: Some(error.to_string()),
                        setup_path: SETUP_PATH.to_string(),
                    },
                }
            }
            Err(error) => CloudCapability {
                configured: false,
                reason: Some(format!("Could not load settings: {error}")),
                setup_path: SETUP_PATH.to_string(),
            },
        }
    }

    pub async fn status(&self) -> Result<CloudStatus, CloudServiceError> {
        let (backend_url, settings_issue) = match self.config.get_settings().await {
            Ok(settings) => (settings.cloud.backend_url, None),
            Err(error) => {
                tracing::error!(%error, "Could not refresh Cloud settings for status");
                (
                    String::new(),
                    Some(
                        "Cloud settings could not be loaded. Check the server logs, then retry."
                            .to_string(),
                    ),
                )
            }
        };
        let link_status = self.link.status();
        let issue = settings_issue.or_else(|| self.configuration_issue());
        let (status, status_message) = if matches!(
            link_status,
            temps_cloud_client::LinkStatus::StateUnreadable { .. }
        ) {
            (status_name(&link_status).to_string(), link_status.message())
        } else if let Some(issue) = issue {
            ("configuration_invalid".to_string(), issue)
        } else {
            (status_name(&link_status).to_string(), link_status.message())
        };
        let health = self.link.health();
        let switches = self.link.feature_switches();
        let managed_backup_setup = if let Some(setup) = self.managed_backup_setup() {
            setup
        } else if self.has_managed_backup_source().await? {
            ready_managed_backup_setup()
        } else {
            default_managed_backup_setup(switches.backups)
        };
        let managed_backup_setup = self.with_schedule(managed_backup_setup).await;
        Ok(CloudStatus {
            status,
            status_message,
            health: health_name(&health).to_string(),
            health_message: health.message(),
            instance_id: self.link.instance_id(),
            account_email: self.link.account_email(),
            spooled_spans: self.link.spooled(),
            backend_url,
            telemetry_enabled: switches.telemetry,
            backups_enabled: switches.backups,
            notifications_enabled: switches.notifications,
            console_access_enabled: switches.console_access,
            managed_backup_setup,
        })
    }

    pub async fn ai_capability(&self) -> Result<CloudAiCapability, CloudServiceError> {
        match self.link.managed_ai_capability().await {
            Ok(capability) => Ok(CloudAiCapability {
                configured: capability.configured,
                reason: capability.reason,
                setup_path: capability.setup_path,
                model: capability.managed_model,
            }),
            Err(CloudError::NotEnrolled) => Ok(CloudAiCapability {
                configured: false,
                reason: Some("Link this instance to use managed AI.".to_string()),
                setup_path: SETUP_PATH.to_string(),
                model: None,
            }),
            Err(error) => Err(CloudServiceError::Client(error)),
        }
    }

    pub async fn update_feature_switches(
        &self,
        switches: CloudFeatureSwitches,
        authority: BackupScheduleAuthority,
    ) -> Result<CloudStatus, CloudServiceError> {
        self.patch_feature_switches(
            Some(switches.telemetry),
            Some(switches.backups),
            Some(switches.notifications),
            Some(switches.console_access),
            authority,
        )
        .await
    }

    /// Only an explicit backup change may reconcile the managed source.
    /// Updating unrelated settings must never implicitly rotate its credentials.
    pub async fn patch_feature_switches(
        &self,
        telemetry: Option<bool>,
        backups: Option<bool>,
        notifications: Option<bool>,
        console_access: Option<bool>,
        authority: BackupScheduleAuthority,
    ) -> Result<CloudStatus, CloudServiceError> {
        if backups.is_some() && !authority.is_instance_admin() {
            return Err(CloudServiceError::ManagedBackupAdminRequired);
        }
        let _update = self.feature_update_lock.lock().await;
        let backup_guard = if backups.is_some() {
            Some(self.managed_backup_reconcile_lock.lock().await)
        } else {
            None
        };
        let updated = self
            .config
            .update_cloud_features(telemetry, backups, notifications, console_access)
            .await?;
        let switches = self.publish_cloud_switches(&updated)?;
        if backups.is_some() {
            if switches.backups {
                let outcome = self.provision_managed_backup_source(authority).await;
                self.set_managed_backup_setup(managed_backup_setup_from_outcome(&outcome));
            } else {
                self.set_managed_backup_setup(default_managed_backup_setup(false));
            }
        }
        drop(backup_guard);
        // ADR-045 §5: "Toggling off does the reverse [of toggling on]:
        // symmetric with disconnect" -- the managed OIDC provider row (and
        // its sessions) must not survive an operator turning console access
        // back off, even though the console-proxy connection itself is torn
        // down asynchronously by the worker observing `console_access_tx`.
        if console_access == Some(false) {
            // Explicit retries must re-attempt revocation even after the
            // persisted switch and relay have already been disabled.
            self.revoke_console_oidc_provider().await?;
        }
        self.status().await
    }

    /// Push freshly persisted Cloud settings into the live link and the
    /// console-access watch channel. The caller must hold
    /// [`Self::feature_update_lock`] and must have just written `updated`
    /// through [`ConfigService::update_cloud_features`].
    fn publish_cloud_switches(
        &self,
        updated: &temps_config::AppSettings,
    ) -> Result<CloudFeatureSwitches, CloudServiceError> {
        let switches = CloudFeatureSwitches {
            telemetry: updated.cloud.telemetry_enabled,
            backups: updated.cloud.backups_enabled,
            notifications: updated.cloud.notifications_enabled,
            console_access: updated.cloud.console_access_enabled,
        };
        if let Err(error) = self.link.set_feature_switches(switches) {
            self.link.block_outbound(
                "telemetry consent state could not be persisted; repair the Cloud link state",
            );
            return Err(CloudServiceError::State(error));
        }
        self.console_access_tx.send_if_modified(|current| {
            if *current == switches.console_access {
                false
            } else {
                *current = switches.console_access;
                true
            }
        });
        Ok(switches)
    }

    /// Persist `cloud.console_access_enabled` alone and publish it. The
    /// caller must hold [`Self::feature_update_lock`].
    async fn persist_console_access_locked(
        &self,
        enabled: bool,
    ) -> Result<CloudFeatureSwitches, CloudServiceError> {
        let updated = self
            .config
            .update_cloud_features(None, None, None, Some(enabled))
            .await?;
        self.publish_cloud_switches(&updated)
    }

    /// Last-resort, in-memory-only fail-closed: force the console-access
    /// switch off in the link and the watch channel without touching the
    /// database. Used only when the durable write that should have done it
    /// has itself failed.
    fn force_console_access_off_in_memory(&self) {
        let mut switches = self.link.feature_switches();
        switches.console_access = false;
        if let Err(error) = self.link.set_feature_switches(switches) {
            tracing::error!(%error, "could not clear the in-memory console-access switch");
        }
        self.console_access_tx.send_replace(false);
    }

    /// Apply the managed console-access OIDC configuration found in the
    /// `cloud-oidc.json` first-boot bootstrap file (ADR-045 Amendment 1).
    ///
    /// Unlike [`Self::apply_console_oidc_config`], which handles the
    /// per-connect `ConsoleOidcConfig` frame and demands *enabled and linked*,
    /// this treats the file's presence on a Cloud-hosted plane as the
    /// operator's consent: if `cloud.console_access_enabled` is off it is
    /// persisted on through the normal settings path (so the watch channel,
    /// link switches and Settings UI agree) and the change is returned in
    /// [`ConsoleAccessConsent::GrantedByBootstrap`] for the caller to audit.
    /// It does not require the link to be established -- enrollment runs
    /// after the bootstrap and in the background.
    ///
    /// **Ordering is the safety property.** The provider is upserted *first*
    /// and consent is written *second*, so the only states a failure can leave
    /// behind are fail-closed ones: provider upsert fails -> consent was never
    /// touched; consent write fails -> the provider is revoked again and
    /// consent is forced back off (durably if the database allows, in memory
    /// regardless). The reverse order would leave remote-console consent on
    /// whenever the compensating write failed. The database cannot make the two
    /// writes one transaction (they go through different services), so any
    /// compensation that itself fails is reported in the returned
    /// [`ConsentTrace`] and logged at `error`, never swallowed.
    pub async fn apply_bootstrap_console_oidc_config(
        &self,
        config: temps_auth::oidc_service::ManagedCloudOidcConfig,
    ) -> Result<ConsoleAccessConsent, ConsoleOidcApplyFailure> {
        let _update = self.feature_update_lock.lock().await;
        let Some(oidc) = self.oidc_provisioner.get() else {
            tracing::error!(
                "the cloud-oidc.json bootstrap file was found but no OidcService is registered \
                 on this build; console access cannot be authenticated"
            );
            return Err(ConsoleOidcApplyFailure::untouched(
                CloudServiceError::ConsoleOidcUnavailable,
            ));
        };
        if let Err(error) = oidc.upsert_managed_cloud_provider(config).await {
            return Err(ConsoleOidcApplyFailure::untouched(
                CloudServiceError::ConsoleOidcProvisioning(error),
            ));
        }
        if self.console_access_enabled() {
            return Ok(ConsoleAccessConsent::AlreadyEnabled);
        }

        let previous = self.link.feature_switches();
        match self.persist_console_access_locked(true).await {
            Ok(new) => Ok(ConsoleAccessConsent::GrantedByBootstrap { previous, new }),
            Err(error) => {
                // The settings row may have committed before the failure
                // surfaced (e.g. while publishing to the link), so do not
                // assume nothing was written: undo both halves.
                let restored = match self.persist_console_access_locked(false).await {
                    Ok(_) => true,
                    Err(restore_error) => {
                        self.force_console_access_off_in_memory();
                        tracing::error!(
                            %restore_error,
                            "the cloud-oidc.json bootstrap could not durably switch console \
                             access back off after failing to switch it on; the settings row \
                             may still say cloud.console_access_enabled=true -- check Settings > \
                             Temps Cloud"
                        );
                        false
                    }
                };
                let provider_revoked = match self.revoke_console_oidc_provider().await {
                    Ok(_) => true,
                    Err(revoke_error) => {
                        tracing::error!(
                            %revoke_error,
                            "the cloud-oidc.json bootstrap created the managed OIDC provider but \
                             could not remove it after the consent write failed; remove it by \
                             disabling console access in Settings > Temps Cloud"
                        );
                        false
                    }
                };
                Err(ConsoleOidcApplyFailure {
                    error,
                    consent: ConsentTrace::WriteFailed {
                        previous,
                        restored,
                        provider_revoked,
                    },
                })
            }
        }
    }

    /// Upsert the managed console-access `oidc_providers` row from a
    /// `ConsoleOidcConfig` frame (ADR-045 §4). Called by the
    /// `ConsoleOidcSink` adapter (`crate::console_oidc`) on every
    /// console-proxy connect/reconnect. A `None` [`Self::oidc_provisioner`]
    /// (no auth plugin registered) fails closed so the relay never enables
    /// routing without an authentication provider.
    pub async fn apply_console_oidc_config(
        &self,
        config: temps_auth::oidc_service::ManagedCloudOidcConfig,
    ) -> Result<(), CloudServiceError> {
        // Serialize provisioning with consent updates and disconnect. A delayed
        // configuration must never recreate the provider after revocation.
        let _update = self.feature_update_lock.lock().await;
        let Some(oidc) = self.oidc_provisioner.get() else {
            tracing::error!(
                "received a managed console-access OIDC configuration but no OidcService is \
                 registered on this build; console access cannot be authenticated"
            );
            return Err(CloudServiceError::ConsoleOidcUnavailable);
        };
        if !self.console_access_enabled() || !self.link.is_linked() {
            return Err(CloudServiceError::Client(CloudError::FeatureDisabled {
                feature: "console_access",
            }));
        }
        oidc.upsert_managed_cloud_provider(config).await?;
        Ok(())
    }

    /// Delete the managed console-access `oidc_providers` row and invalidate
    /// every session it issued (ADR-045 §4). Idempotent: a build with no
    /// managed row, or no `OidcService` registered, returns `Ok(false)`
    /// rather than erroring, since "there was nothing to revoke" is a normal
    /// outcome on the local-toggle and Cloud-revoke paths alike.
    pub async fn revoke_console_oidc_provider(&self) -> Result<bool, CloudServiceError> {
        let Some(oidc) = self.oidc_provisioner.get() else {
            return Ok(false);
        };
        Ok(oidc.revoke_managed_cloud_provider().await?)
    }

    /// Enroll this instance and, if the tenant's plan includes it, provision
    /// a Cloud-managed offsite backup destination. Backup provisioning never
    /// fails enrollment itself — see [`ManagedBackupOutcome`].
    ///
    /// The returned [`Enrollment`] says whether this call *established* the
    /// link or merely re-authenticated an existing one, and which credential it
    /// installed. It is passed straight through from [`CloudLink::enroll`],
    /// which is the only place that can still see the prior credential, and it
    /// exists so a caller with a side effect that belongs to linking — ADR-042's
    /// purchase-triggered telemetry activation — does not fire it on an
    /// ordinary credential recovery, and binds that side effect to the
    /// credential that authorized it.
    ///
    /// A linked instance refuses a code for another organization
    /// ([`temps_cloud_client::CloudError::LinkedToDifferentOrganization`]);
    /// switching organization is a [`Self::disconnect`] first.
    ///
    /// A settings writer can link an instance without managed backups.
    /// Replacing a link that controls a destination requires backup authority
    /// before the credential is redeemed, including when export is paused.
    pub async fn enroll(
        &self,
        code: &str,
        authority: BackupScheduleAuthority,
    ) -> Result<(CloudStatus, ManagedBackupOutcome, Enrollment), CloudServiceError> {
        let enrollment = self.enroll_link(code, authority).await?;
        let backup_outcome = self
            .provision_managed_backups_after_enrollment(authority)
            .await;
        let status = self.status().await?;
        Ok((status, backup_outcome, enrollment))
    }

    /// The first half of [`Self::enroll`]: redeem `code` and persist the
    /// resulting Cloud credential. Once this returns `Ok`, the instance *is*
    /// linked, whatever happens next.
    ///
    /// Exposed separately (with [`Self::provision_managed_backups_after_enrollment`])
    /// for callers that must do something the moment the credential lands --
    /// the unattended first-boot path in `temps-cli` writes its
    /// `CLOUD_LINK_CONNECTED` audit row here, *before* the second network
    /// round-trip for managed backups, so no timeout or shutdown can leave a
    /// persisted link without its audit record.
    /// Takes [`Self::enrollment_lock`] for the whole attempt -- reading
    /// `cloud.backend_url`, pointing the link at it, and redeeming the code --
    /// so a concurrent `TEMPS_CLOUD_BACKEND_URL` bootstrap cannot repoint the
    /// settings row at a different backend halfway through.
    pub async fn enroll_link(
        &self,
        code: &str,
        authority: BackupScheduleAuthority,
    ) -> Result<Enrollment, CloudServiceError> {
        let _enrollment = self.enrollment_lock.lock().await;
        let _backup = self.managed_backup_reconcile_lock.lock().await;
        self.configure_link_for_enrollment(authority).await?;
        let enrollment = self
            .link
            .enroll(code)
            .await
            .map_err(CloudServiceError::Client)?;
        self.record_link_binding().await;
        Ok(enrollment)
    }

    /// [`Self::enroll_link`] for a caller with no operator behind it: redeems
    /// `code` only if this instance holds no credential, and never replaces
    /// one that appears while the code is in flight. The check is made inside
    /// [`temps_cloud_client::CloudLink::enroll_if_unlinked`], under the same
    /// lock as the write — a check made out here first would leave the window
    /// this method exists to close.
    ///
    /// The cheap pre-check is still worth doing: it keeps a stale code from
    /// re-running [`Self::configure_link_for_enrollment`] — which bumps the
    /// link generation and would spuriously refuse an operator's enrollment
    /// that happens to be in flight — on an instance that is already linked.
    /// It is not what makes this safe.
    pub async fn enroll_link_if_unlinked(
        &self,
        code: &str,
    ) -> Result<FirstLinkEnrollment, CloudServiceError> {
        let _enrollment = self.enrollment_lock.lock().await;
        if self.link.is_linked() {
            return Ok(FirstLinkEnrollment::AlreadyLinked);
        }
        let _backup = self.managed_backup_reconcile_lock.lock().await;
        self.configure_link_for_enrollment(BackupScheduleAuthority::InstanceAdmin)
            .await?;
        let enrollment = self
            .link
            .enroll_if_unlinked(code)
            .await
            .map_err(CloudServiceError::Client)?;
        self.record_link_binding().await;
        Ok(enrollment)
    }

    /// Apply the `TEMPS_CLOUD_BACKEND_URL` one-shot bootstrap input: validate
    /// `url` with the same rule [`Self::status`]/[`Self::capability`] apply to
    /// `cloud.backend_url`, then persist it via
    /// [`ConfigService::set_cloud_backend_url`] so the enrollment that follows
    /// (`enroll_link_if_unlinked`, via [`Self::configure_link_for_enrollment`])
    /// reads it back from settings and points the link at it.
    ///
    /// Deliberately does not itself decide whether enrollment should run --
    /// that is `run_cloud_enrollment_bootstrap`'s job in `temps-cli`, kept
    /// thin by calling this and then the existing enroll path. Returns
    /// [`CloudServiceError::InvalidBackend`] without writing anything if `url`
    /// fails validation, so an operator's typo in the bootstrap input can
    /// never point this instance's default Cloud settings at an unreachable
    /// or malicious host.
    ///
    /// The already-linked decision is made *here*, under
    /// [`Self::enrollment_lock`] and in the same critical section as the
    /// write, not by the caller. An operator enrollment (`POST /cloud/enroll`
    /// -> [`Self::enroll_link`]) holds that lock for its whole round-trip, so
    /// this call either wins -- and the enrollment that follows reads the URL
    /// it just wrote -- or finds a link already established and returns
    /// [`BootstrapBackendUrlOutcome::AlreadyLinked`] having written nothing.
    /// A caller-side check could not give that guarantee: a link established
    /// between the check and the write would leave `cloud.backend_url` naming
    /// a backend the persisted credential does not belong to, which the next
    /// boot refuses to reconcile (`configuration_invalid`) and which takes an
    /// operator disconnect to clear.
    pub async fn apply_bootstrap_backend_url(
        &self,
        url: &str,
    ) -> Result<BootstrapBackendUrlOutcome, CloudServiceError> {
        // Validated before the lock: a rejected URL is never written, so it
        // has no ordering relationship with enrollment to protect.
        parse_backend(
            url,
            self.allow_loopback_development || self.link.allows_loopback_development(),
        )
        .map_err(|error| CloudServiceError::InvalidBackend {
            reason: error.to_string(),
        })?;
        let _enrollment = self.enrollment_lock.lock().await;
        if self.link.is_linked() {
            return Ok(BootstrapBackendUrlOutcome::AlreadyLinked);
        }
        self.config.set_cloud_backend_url(url).await?;
        Ok(BootstrapBackendUrlOutcome::Applied)
    }

    /// Point the link at the configured backend and apply the feature
    /// switches from settings, so the enrollment that follows persists a
    /// credential for the right origin with the right exports enabled.
    async fn configure_link_for_enrollment(
        &self,
        authority: BackupScheduleAuthority,
    ) -> Result<(), CloudServiceError> {
        let settings = self.config.get_settings().await?;
        // Rotation uses the persisted link without an operator present. Refuse
        // a scoped caller before that link can be redirected to another tenant.
        if !authority.is_instance_admin()
            && (settings.cloud.backups_enabled || self.has_managed_backup_source().await?)
        {
            return Err(CloudServiceError::ManagedBackupAdminRequired);
        }
        let backend = parse_backend(
            &settings.cloud.backend_url,
            self.allow_loopback_development || self.link.allows_loopback_development(),
        )
        .map_err(|error| CloudServiceError::InvalidBackend {
            reason: error.to_string(),
        })?;
        self.link
            .configure(backend)
            .map_err(CloudServiceError::State)?;
        self.set_configuration_issue(None);
        self.apply_console_access_from_settings(&settings);
        self.link
            .set_feature_switches(CloudFeatureSwitches {
                telemetry: settings.cloud.telemetry_enabled,
                backups: settings.cloud.backups_enabled,
                notifications: settings.cloud.notifications_enabled,
                console_access: settings.cloud.console_access_enabled,
            })
            .map_err(CloudServiceError::State)
    }

    /// The second half of [`Self::enroll`]: fetch the tenant's managed backup
    /// credential (if the plan includes one) and record the resulting setup
    /// state. Never fails -- see [`ManagedBackupOutcome`].
    pub async fn provision_managed_backups_after_enrollment(
        &self,
        authority: BackupScheduleAuthority,
    ) -> ManagedBackupOutcome {
        let _backup = self.managed_backup_reconcile_lock.lock().await;
        if !self.link.feature_switches().backups {
            let disabled = default_managed_backup_setup(false);
            self.set_managed_backup_setup(disabled);
            return ManagedBackupOutcome::NotConfigured { reason: None };
        }
        let backup_outcome = self.provision_managed_backup_source(authority).await;
        self.set_managed_backup_setup(managed_backup_setup_from_outcome(&backup_outcome));
        backup_outcome
    }

    /// Existing destinations may still hold restorable data after opt-out.
    /// Keep their credentials fresh without creating or retargeting a source.
    pub(crate) async fn rotate_managed_backup_credentials(&self) {
        let _backup = self.managed_backup_reconcile_lock.lock().await;
        self.provision_managed_backup_source(BackupScheduleAuthority::InstanceAdmin)
            .await;
    }

    /// Fetch (or refresh) the tenant's managed backup credential and upsert
    /// it into `s3_sources`. Failures are logged and returned as
    /// [`ManagedBackupOutcome::Unavailable`] rather than propagated — a
    /// linked instance must never lose its link over this.
    ///
    /// The caller holds the backup reconciliation lock. Only rotation can
    /// reach here with export disabled, and then only for an existing source.
    async fn provision_managed_backup_source(
        &self,
        authority: BackupScheduleAuthority,
    ) -> ManagedBackupOutcome {
        let allow_provisioning = self.link.backups_enabled();
        if !authority.is_instance_admin()
            || (!allow_provisioning && !self.link.managed_backup_destination())
        {
            return ManagedBackupOutcome::NotConfigured { reason: None };
        }
        let capability = match self.link.managed_backup_credentials().await {
            Ok(capability) => capability,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "could not fetch a managed Cloud backup credential; continuing without one"
                );
                return ManagedBackupOutcome::Unavailable(error.to_string());
            }
        };
        if !capability.configured {
            let reason = capability.reason;
            tracing::info!(
                reason = reason.as_deref().unwrap_or("no reason given"),
                "Temps Cloud did not provision a managed backup destination for this tenant"
            );
            return ManagedBackupOutcome::NotConfigured { reason };
        }
        self.set_managed_backup_retention_days(capability.retention_days);
        let credentials = match managed_backup_credentials_from_capability(capability) {
            Ok(credentials) => credentials,
            Err(reason) => {
                tracing::error!(
                    reason,
                    "managed backend reported configured=true but omitted required backup credential fields"
                );
                return ManagedBackupOutcome::Unavailable(reason);
            }
        };
        let upserted = self
            .upsert_managed_backup_source(credentials, allow_provisioning)
            .await;
        if upserted.is_ok() {
            // The destination now exists, so every completed backup written to
            // it must be declared to Cloud from here on.
            self.link.set_managed_backup_destination(true);
        }
        match upserted {
            Ok(UpsertOutcome::SameBucket) => ManagedBackupOutcome::Provisioned,
            Ok(UpsertOutcome::Created) => {
                // The destination exists for the first time: give it the
                // nightly schedule the offer promises (ADR-044). Best effort
                // here; the console shows the gap and offers the same action
                // if this does not happen.
                if let Some(provisioner) = self.schedule_provisioner.get() {
                    if let Ok(Some(source_id)) = self.managed_backup_source_id().await {
                        // The capability was read just above, so the plan's
                        // retention is loaded.
                        let retention_days = self
                            .loaded_retention_days()
                            .unwrap_or(DEFAULT_MANAGED_BACKUP_RETENTION_DAYS);
                        match provisioner
                            .ensure_schedule_for_source(source_id, retention_days, authority)
                            .await
                        {
                            Ok(schedule) => tracing::info!(
                                schedule_id = schedule.id,
                                retention_days = schedule.retention_period,
                                "created the nightly backup schedule for the Temps Cloud destination"
                            ),
                            Err(error) => tracing::warn!(
                                %error,
                                "could not create the nightly backup schedule for the Temps Cloud destination; the Cloud settings page offers to retry"
                            ),
                        }
                    }
                }
                ManagedBackupOutcome::Provisioned
            }
            Ok(UpsertOutcome::BucketChanged {
                previous_bucket_name,
                new_bucket_name,
            }) => {
                tracing::error!(
                    previous_bucket_name,
                    new_bucket_name,
                    "Temps Cloud returned a different bucket for this tenant's managed backup \
                     source than the one already on record — the tenant->bucket mapping should \
                     be stable. Rotated the credential in place, but any backups already written \
                     to the previous bucket are now orphaned from this instance's S3 Sources list."
                );
                ManagedBackupOutcome::ProvisionedBucketChanged {
                    previous_bucket_name,
                    new_bucket_name,
                }
            }
            Err(error) => {
                tracing::error!(%error, "failed to persist the Cloud-managed backup source");
                ManagedBackupOutcome::Unavailable(error.to_string())
            }
        }
    }

    async fn upsert_managed_backup_source(
        &self,
        credentials: temps_entities::s3_sources::S3SourceCredentials,
        allow_provisioning: bool,
    ) -> Result<UpsertOutcome, CloudServiceError> {
        let existing = temps_entities::s3_sources::Entity::find()
            .filter(temps_entities::s3_sources::Column::ManagedByCloud.eq(true))
            .one(self.db.as_ref())
            .await?;
        if !allow_provisioning
            && !existing.as_ref().is_some_and(|row| {
                row.bucket_name == credentials.bucket_name
                    && row.bucket_path == credentials.bucket_path
                    && row.region == credentials.region
                    && row.endpoint == credentials.endpoint
                    && row.force_path_style == credentials.force_path_style
            })
        {
            return Err(CloudServiceError::Client(CloudError::FeatureDisabled {
                feature: "managed backup provisioning",
            }));
        }
        match existing {
            Some(row) => {
                let previous_bucket_name = row.bucket_name.clone();
                let bucket_changed = previous_bucket_name != credentials.bucket_name;
                let new_bucket_name = credentials.bucket_name.clone();
                temps_entities::s3_sources::update_encrypted(
                    self.db.as_ref(),
                    &self.encryption,
                    row.id,
                    credentials,
                )
                .await?;
                Ok(if bucket_changed {
                    UpsertOutcome::BucketChanged {
                        previous_bucket_name,
                        new_bucket_name,
                    }
                } else {
                    UpsertOutcome::SameBucket
                })
            }
            None => {
                let existing_count = temps_entities::s3_sources::Entity::find()
                    .count(self.db.as_ref())
                    .await?;
                temps_entities::s3_sources::insert_encrypted(
                    self.db.as_ref(),
                    &self.encryption,
                    credentials,
                    existing_count == 0,
                    true,
                    None,
                )
                .await?;
                Ok(UpsertOutcome::Created)
            }
        }
    }

    /// Disconnect this instance and remove any Cloud-managed backup source.
    /// Returns whether a managed source was found and removed, so the caller
    /// can decide whether to audit a credential revocation.
    /// Disconnects this instance, releasing everything the link provisioned.
    /// Returns `(status, backup_credential_revoked, console_oidc_revoked)` so
    /// the caller can audit each independently.
    pub async fn disconnect(
        &self,
        authority: BackupScheduleAuthority,
    ) -> Result<Disconnected, CloudServiceError> {
        if !authority.is_instance_admin() {
            return Err(CloudServiceError::ManagedBackupAdminRequired);
        }
        let _update = self.feature_update_lock.lock().await;
        let _backup = self.managed_backup_reconcile_lock.lock().await;
        if !self.link.is_linked() {
            // Nothing to revoke, so nothing to release either: the answer
            // `revoke` would give, before any schedule is touched.
            return Err(CloudServiceError::Client(CloudError::NotEnrolled));
        }
        // Before anything is changed: a continuous archive pinned to the
        // managed destination keeps the disconnect from removing it, and the
        // operator repoints the archive first. Checked again, under the
        // source's row lock, when the source is removed.
        refuse_archive_pinned_destination(self.db.as_ref(), None).await?;
        // First, before anything below that cannot be undone: switching
        // Cloud-primary projects back to local span storage is the step that
        // can still refuse the disconnect, and its error says nothing was
        // revoked. Run later, it failed after backup schedules were released
        // and the console provider revoked, with the link left active and
        // neither change audited.
        let prepared = self
            .link
            .prepare_disconnect()
            .await
            .map_err(CloudServiceError::Client)?;
        // Every failure from here on leaves the projects the fallback moved
        // on local storage, which is kept: it is the safe direction. Each says
        // how many moved and which step failed, so the operator learns of the
        // change from the error rather than from project settings later.
        let mut progress = DisconnectProgress {
            projects_reverted: prepared.projects_reverted_since_first_attempt(),
            reverted_by_this_attempt: prepared.projects_reverted(),
            ..Default::default()
        };
        let stopped = |progress: DisconnectProgress, failed_step| {
            disconnect_incomplete(progress, failed_step)
        };
        // Before the credential is revoked: a schedule that keeps firing
        // against a dead destination fails every night, and the source
        // cleanup below refuses to remove a destination a schedule still
        // points at. A failure here leaves the link intact and is reported.
        progress.released_backup_schedules = self
            .release_managed_backup_schedules()
            .await
            .map_err(stopped(
                progress.clone(),
                "releasing the managed backup schedules",
            ))?;
        // ADR-045 §4: revoke the managed console-access OIDC provider (and
        // its sessions) before the credential itself, the same ordering
        // `remove_managed_backup_source` already follows below.
        //
        // SECURITY: a failure here is fatal to the disconnect, like the
        // schedule release above. Swallowing it would report a successful
        // disconnect while the enabled provider and every session it issued
        // stayed live — Cloud identities keeping console access on an
        // instance the operator believes they just cut loose, with no audit
        // row recording a revocation and nothing to retry. Leaving the link
        // intact instead means the operator sees the error and can retry the
        // disconnect once the database is reachable again.
        progress.console_oidc_revoked =
            self.revoke_console_oidc_provider().await.map_err(stopped(
                progress.clone(),
                "revoking the managed console-access provider",
            ))?;
        self.console_access_tx.send_if_modified(|current| {
            if *current {
                *current = false;
                true
            } else {
                false
            }
        });
        match prepared.revoke().await {
            Ok(()) | Err(CloudError::CredentialRejected) => {}
            Err(error) => {
                return Err(stopped(progress.clone(), "revoking the Cloud credential")(
                    CloudServiceError::Client(error),
                ))
            }
        }
        self.link
            .disconnect()
            .map_err(CloudServiceError::State)
            .map_err(stopped(progress.clone(), "forgetting the Cloud credential"))?;
        // Disconnected from here on: a failure below is cleanup, and is
        // reported with everything above so it is still audited.
        progress.link_disconnected = true;
        let removed = self.remove_managed_backup_source().await.map_err(stopped(
            progress.clone(),
            "removing the managed backup destination",
        ))?;
        self.set_managed_backup_setup(default_managed_backup_setup(false));
        let status = self.status().await.map_err(stopped(
            progress.clone(),
            "reading the Cloud status after disconnecting",
        ))?;
        Ok(Disconnected {
            status,
            backup_credential_revoked: removed,
            console_oidc_revoked: progress.console_oidc_revoked,
            released_backup_schedules: progress.released_backup_schedules,
            projects_reverted: progress.projects_reverted,
            reverted_by_this_attempt: progress.reverted_by_this_attempt,
        })
    }

    async fn has_managed_backup_source(&self) -> Result<bool, CloudServiceError> {
        Ok(temps_entities::s3_sources::Entity::find()
            .filter(temps_entities::s3_sources::Column::ManagedByCloud.eq(true))
            .count(self.db.as_ref())
            .await?
            > 0)
    }

    /// Replacing the managed destination affects every schedule targeting it.
    pub async fn reconcile_managed_backup_source(
        &self,
        authority: BackupScheduleAuthority,
    ) -> Result<ManagedBackupSetup, CloudServiceError> {
        if !authority.is_instance_admin() {
            return Err(CloudServiceError::ManagedBackupAdminRequired);
        }
        let _guard = self.managed_backup_reconcile_lock.lock().await;
        if !self.link.feature_switches().backups {
            let setup = default_managed_backup_setup(false);
            self.set_managed_backup_setup(setup.clone());
            return Ok(setup);
        }

        let outcome = self.provision_managed_backup_source(authority).await;
        let setup = managed_backup_setup_from_outcome(&outcome);
        self.set_managed_backup_setup(setup.clone());
        Ok(self.with_schedule(setup).await)
    }

    /// Remove the Cloud-managed `s3_sources` row created by
    /// [`CloudService::enroll`], bypassing the user-facing `is_default` and
    /// `managed_by_cloud` guards in `temps-backup` — this is a system
    /// cleanup, not a user action. Still refuses to delete a row still
    /// referenced by backup schedules or retained backup records: `s3_sources`
    /// has an `ON DELETE CASCADE` foreign key from both, so deleting it out
    /// from under an operator's backup history on disconnect would silently
    /// destroy that history instead of merely removing a credential.
    async fn remove_managed_backup_source(&self) -> Result<bool, CloudServiceError> {
        // One transaction, with the source row locked before anything is
        // counted. Schedules and backups reference it through foreign keys
        // that cascade on delete, and inserting one takes a `FOR KEY SHARE`
        // lock on the row, which conflicts with `FOR UPDATE`. Counted without
        // the lock, a schedule or backup committed between the count and the
        // delete was cascaded away with the source. Now an insert in flight
        // is waited for and counted, and a later one waits for this commit
        // and then fails its foreign-key check rather than being lost.
        let txn = self.db.begin().await?;
        let Some(source) = temps_entities::s3_sources::Entity::find()
            .filter(temps_entities::s3_sources::Column::ManagedByCloud.eq(true))
            .lock_exclusive()
            .one(&txn)
            .await?
        else {
            return Ok(false);
        };
        // Pinning a continuous archive to the source takes a key-share lock
        // on its row, so a pin made since the check before the disconnect
        // started is counted here rather than nulled by the delete.
        refuse_archive_pinned_destination(&txn, Some(source.id)).await?;

        let schedule_count = temps_entities::backup_schedules::Entity::find()
            .filter(temps_entities::backup_schedules::Column::S3SourceId.eq(source.id))
            .count(&txn)
            .await?;
        let backup_count = temps_entities::backups::Entity::find()
            .filter(temps_entities::backups::Column::S3SourceId.eq(source.id))
            .count(&txn)
            .await?;
        // Per-database dumps keep only their key: without the source they
        // could no longer be downloaded, restored or deleted from storage.
        let database_backup_count = temps_entities::database_backups::Entity::find()
            .filter(temps_entities::database_backups::Column::S3SourceId.eq(source.id))
            .count(&txn)
            .await?;
        if schedule_count > 0 || backup_count > 0 || database_backup_count > 0 {
            tracing::warn!(
                s3_source_id = source.id,
                schedule_count,
                backup_count,
                database_backup_count,
                "Cloud-managed S3 source is still referenced by backup schedules, backup \
                 records or per-database dumps; leaving it in place on disconnect instead of \
                 cascading away backup history. Remove them, then delete the source manually."
            );
            return Ok(false);
        }

        temps_entities::s3_sources::Entity::delete_by_id(source.id)
            .exec(&txn)
            .await?;
        // A backup that names no destination uses the default: when that was
        // the managed one, the oldest remaining source takes over, in the
        // same transaction, as when an operator deletes the default.
        if source.is_default {
            match temps_entities::s3_sources::promote_next_default(&txn).await? {
                Some(next) => tracing::info!(
                    removed_source_id = source.id,
                    promoted_source_id = next.id,
                    "Removed the default Temps Cloud managed backup destination; '{}' is now the \
                     default backup destination",
                    next.name
                ),
                None => tracing::info!(
                    removed_source_id = source.id,
                    "Removed the default Temps Cloud managed backup destination; no other backup \
                     destination remains to become the default"
                ),
            }
        }
        txn.commit().await?;
        // Nothing of this instance's is in Cloud storage any more, so the
        // mirror goes back to being gated purely on operator consent.
        self.link.set_managed_backup_destination(false);
        Ok(true)
    }

    pub async fn send_notification(
        &self,
        request: &ManagedNotificationRequest,
    ) -> Result<ManagedNotificationAccepted, CloudServiceError> {
        self.link
            .send_notification(request)
            .await
            .map_err(CloudServiceError::Client)
    }

    pub async fn shutdown(&self) {
        let _ = self.cancel.send(true);
        let task = self
            .task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(task) = task {
            await_task_shutdown(task, "managed telemetry mirror", SHUTDOWN_TASK_TIMEOUT).await;
        }
        let backup_task = self
            .backup_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(task) = backup_task {
            await_task_shutdown(task, "Cloud backup mirror", SHUTDOWN_TASK_TIMEOUT).await;
        }
        let rotation_task = self
            .backup_credential_rotation_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(task) = rotation_task {
            await_task_shutdown(
                task,
                "Cloud backup credential rotation",
                SHUTDOWN_TASK_TIMEOUT,
            )
            .await;
        }
        let heartbeat_task = self
            .heartbeat_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(task) = heartbeat_task {
            await_task_shutdown(task, "Cloud heartbeat sender", SHUTDOWN_TASK_TIMEOUT).await;
        }
        let console_session_task = self
            .console_session_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(task) = console_session_task {
            await_task_shutdown(
                task,
                "Temps Cloud console session checker",
                SHUTDOWN_TASK_TIMEOUT,
            )
            .await;
        }
        let console_proxy_task = self
            .console_proxy_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some((task, stop)) = console_proxy_task {
            // The worker answers this with `GoingAway` on its open streams so
            // Cloud can tell browsers to retry (ADR-045 §3).
            let _ = stop.send(true);
            await_task_shutdown(task, "Cloud console-proxy worker", SHUTDOWN_TASK_TIMEOUT).await;
        }
    }
}

async fn await_task_shutdown(
    mut task: tokio::task::JoinHandle<()>,
    task_name: &'static str,
    timeout: Duration,
) {
    match tokio::time::timeout(timeout, &mut task).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, task_name, "Cloud task did not shut down cleanly"),
        Err(_) => {
            tracing::warn!(
                task_name,
                timeout_ms = timeout.as_millis(),
                "Cloud task exceeded shutdown deadline; cancelling in-flight network work"
            );
            task.abort();
            let _ = task.await;
        }
    }
}

/// Validate that a `configured: true` capability actually carries every
/// field required to build a usable S3 source, and translate it. `endpoint`
/// alone stays optional — some providers (plain AWS S3) don't need one.
fn managed_backup_credentials_from_capability(
    capability: ManagedBackupCapability,
) -> Result<temps_entities::s3_sources::S3SourceCredentials, String> {
    let region = capability
        .region
        .ok_or_else(|| "managed backend response was missing `region`".to_string())?;
    let bucket_name = capability
        .bucket_name
        .ok_or_else(|| "managed backend response was missing `bucket_name`".to_string())?;
    let bucket_path = capability
        .bucket_path
        .ok_or_else(|| "managed backend response was missing `bucket_path`".to_string())?;
    let access_key_id = capability
        .access_key_id
        .ok_or_else(|| "managed backend response was missing `access_key_id`".to_string())?;
    let secret_key = capability
        .secret_key
        .ok_or_else(|| "managed backend response was missing `secret_key`".to_string())?;
    Ok(temps_entities::s3_sources::S3SourceCredentials {
        name: MANAGED_BACKUP_SOURCE_NAME.to_string(),
        bucket_name,
        bucket_path,
        access_key_id,
        secret_key,
        // Not required: a backend may vend a long-lived credential, and one
        // that predates the temporary-credential protocol sends neither field
        // at all. Both decode to `None`, which is the same shape as every
        // operator-configured source, so the row behaves identically.
        //
        // When it *is* present the credential is STS-style and unusable
        // without it — `update_encrypted`/`insert_encrypted` seal it with the
        // same `EncryptionService` as `secret_key`, and every signer and
        // shell-out reads it back from there.
        //
        // This is the boundary where a wire payload first becomes a stored
        // credential, so an empty string is normalised to `None` here rather
        // than left for each downstream signer to guess about: `Some("")` is
        // not "a session token", and one that reaches a SigV4 signer gets
        // signed as `X-Amz-Security-Token: ` and rejected by the provider.
        session_token: capability.session_token.filter(|token| !token.is_empty()),
        credentials_expire_at: capability.expires_at,
        region,
        endpoint: capability.endpoint,
        // Cloud-issued endpoints are always virtual-hosted-style S3 APIs;
        // path-style is the OSS-only MinIO/dev-loopback convention.
        force_path_style: Some(false),
    })
}

/// The backend `value` names, validated as the server validates
/// `cloud.backend_url`: loopback origins only when loopback development is
/// allowed. Public so a tool comparing a stored link with the settings row
/// reads the setting exactly as `temps serve` does.
pub fn parse_backend(
    value: &str,
    allow_loopback_development: bool,
) -> Result<BackendUrl, CloudError> {
    if allow_loopback_development {
        BackendUrl::loopback_development(value)
    } else {
        BackendUrl::production(value)
    }
}

fn ready_managed_backup_setup() -> ManagedBackupSetup {
    ManagedBackupSetup {
        managed_s3_source_id: None,
        archive_conflicts: Vec::new(),
        schedule: None,
        status: ManagedBackupSetupStatus::Ready,
        ready: true,
        message: "Managed backup destination is ready.".to_string(),
        action: ManagedBackupSetupAction::None,
    }
}

fn default_managed_backup_setup(backups_enabled: bool) -> ManagedBackupSetup {
    if backups_enabled {
        ManagedBackupSetup {
            managed_s3_source_id: None,
            archive_conflicts: Vec::new(),
            schedule: None,
            status: ManagedBackupSetupStatus::NeedsSetup,
            ready: false,
            message: "Temps Cloud has not created the managed backup destination yet.".to_string(),
            action: ManagedBackupSetupAction::Retry,
        }
    } else {
        ManagedBackupSetup {
            managed_s3_source_id: None,
            archive_conflicts: Vec::new(),
            schedule: None,
            status: ManagedBackupSetupStatus::Disabled,
            ready: false,
            message: "Enable Cloud backup export to provision the managed destination.".to_string(),
            action: ManagedBackupSetupAction::None,
        }
    }
}

fn managed_backup_setup_from_outcome(outcome: &ManagedBackupOutcome) -> ManagedBackupSetup {
    match outcome {
        ManagedBackupOutcome::Provisioned
        | ManagedBackupOutcome::ProvisionedBucketChanged { .. } => ready_managed_backup_setup(),
        ManagedBackupOutcome::NotConfigured { reason }
            if reason.as_deref().is_some_and(requires_subscription_renewal) =>
        {
            subscription_required_managed_backup_setup()
        }
        // Cloud's `reason` is operator-facing by design (the capability
        // contract requires a specific, actionable string whenever
        // `configured: false`) — surface it verbatim instead of a generic
        // placeholder, so an operator sees exactly why (no storage
        // configured, no entitlement, instance too old, ...) rather than a
        // single message covering every case identically.
        ManagedBackupOutcome::NotConfigured { reason } => ManagedBackupSetup {
            managed_s3_source_id: None,
            archive_conflicts: Vec::new(),
            schedule: None,
            status: ManagedBackupSetupStatus::NeedsSetup,
            ready: false,
            message: reason.clone().unwrap_or_else(|| {
                "Temps Cloud has not created the managed backup destination yet.".to_string()
            }),
            action: ManagedBackupSetupAction::Retry,
        },
        ManagedBackupOutcome::Unavailable(reason) if requires_subscription_renewal(reason) => {
            subscription_required_managed_backup_setup()
        }
        // `reason` here is `error.to_string()` from the client call or the
        // local persistence step (see `provision_managed_backup_source`), not
        // raw transport internals, so it's safe and useful to show directly
        // rather than flattening every failure into one generic sentence.
        ManagedBackupOutcome::Unavailable(reason) => ManagedBackupSetup {
            managed_s3_source_id: None,
            archive_conflicts: Vec::new(),
            schedule: None,
            status: ManagedBackupSetupStatus::Unavailable,
            ready: false,
            message: format!(
                "Temps Cloud could not create the managed backup destination: {reason}"
            ),
            action: ManagedBackupSetupAction::Retry,
        },
    }
}

fn subscription_required_managed_backup_setup() -> ManagedBackupSetup {
    ManagedBackupSetup {
        managed_s3_source_id: None,
        archive_conflicts: Vec::new(),
        schedule: None,
        status: ManagedBackupSetupStatus::SubscriptionRequired,
        ready: false,
        message: "Your Temps Cloud subscription is inactive. Renew it before managed backups can be provisioned."
            .to_string(),
        action: ManagedBackupSetupAction::RenewSubscription,
    }
}

fn requires_subscription_renewal(reason: &str) -> bool {
    let normalized = reason.to_ascii_lowercase();
    [
        "subscription",
        "billing",
        "payment",
        "trial",
        "past_due",
        "past due",
        "expired",
        "canceled",
        "cancelled",
        "inactive",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

fn status_name(status: &temps_cloud_client::LinkStatus) -> &'static str {
    match status {
        temps_cloud_client::LinkStatus::StateUnreadable { .. } => "state_unreadable",
        temps_cloud_client::LinkStatus::NotConfigured => "not_configured",
        temps_cloud_client::LinkStatus::AwaitingEnrollment { .. } => "awaiting_enrollment",
        temps_cloud_client::LinkStatus::Linked { .. } => "linked",
        temps_cloud_client::LinkStatus::CredentialRejected { .. } => "credential_rejected",
    }
}

fn health_name(health: &temps_cloud_client::MirrorHealth) -> &'static str {
    match health {
        temps_cloud_client::MirrorHealth::Healthy => "healthy",
        temps_cloud_client::MirrorHealth::Buffering { .. } => "buffering",
        temps_cloud_client::MirrorHealth::Dropping { .. } => "dropping",
        temps_cloud_client::MirrorHealth::Degraded { .. } => "degraded",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_subscription_requires_renewal_instead_of_retry() {
        let setup = managed_backup_setup_from_outcome(&ManagedBackupOutcome::NotConfigured {
            reason: Some("subscription expired".to_string()),
        });

        assert_eq!(setup.status, ManagedBackupSetupStatus::SubscriptionRequired);
        assert_eq!(setup.action, ManagedBackupSetupAction::RenewSubscription);
        assert!(!setup.ready);
    }

    #[test]
    fn transient_managed_backup_failure_can_be_retried() {
        let setup = managed_backup_setup_from_outcome(&ManagedBackupOutcome::Unavailable(
            "503 Service Unavailable".to_string(),
        ));

        assert_eq!(setup.status, ManagedBackupSetupStatus::Unavailable);
        assert_eq!(setup.action, ManagedBackupSetupAction::Retry);
        assert!(!setup.ready);
    }

    #[test]
    fn disabled_backup_export_has_no_setup_action() {
        let setup = default_managed_backup_setup(false);

        assert_eq!(setup.status, ManagedBackupSetupStatus::Disabled);
        assert_eq!(setup.action, ManagedBackupSetupAction::None);
        assert!(!setup.ready);
    }

    #[test]
    fn production_cloud_configuration_rejects_plain_http() {
        assert!(parse_backend("http://cloud.example.com", false).is_err());
        assert!(parse_backend("http://cloud.example.com", true).is_err());
    }

    #[test]
    fn loopback_http_requires_the_explicit_development_gate() {
        assert!(parse_backend("http://127.0.0.1:19200", false).is_err());
        assert!(parse_backend("http://127.0.0.1:19200", true).is_ok());
    }

    #[test]
    fn status_names_are_stable_api_values() {
        assert_eq!(
            status_name(&temps_cloud_client::LinkStatus::StateUnreadable {
                state_path: "/data/cloud-link/state.json".to_string(),
            }),
            "state_unreadable"
        );
        assert_eq!(
            status_name(&temps_cloud_client::LinkStatus::Linked {
                base_url: "https://cloud.test".to_string(),
            }),
            "linked"
        );
        assert_eq!(
            health_name(&temps_cloud_client::MirrorHealth::Buffering {
                spooled: 1,
                reason: "offline".to_string(),
            }),
            "buffering"
        );
    }

    #[tokio::test]
    async fn shutdown_aborts_in_flight_work_after_the_deadline() {
        let task = tokio::spawn(std::future::pending::<()>());
        tokio::time::timeout(
            Duration::from_secs(1),
            await_task_shutdown(task, "test mirror", Duration::from_millis(10)),
        )
        .await
        .unwrap();
    }

    fn capability(
        session_token: Option<&str>,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> ManagedBackupCapability {
        ManagedBackupCapability {
            configured: true,
            endpoint: Some("https://example.r2.cloudflarestorage.com".to_string()),
            region: Some("auto".to_string()),
            bucket_name: Some("temps-cloud-shared".to_string()),
            bucket_path: Some("tenants/1/instances/2/managed-backups/".to_string()),
            access_key_id: Some("AKIA-vended".to_string()),
            secret_key: Some("vended-secret".to_string()),
            session_token: session_token.map(str::to_string),
            expires_at,
            retention_days: None,
            reason: None,
        }
    }

    /// The write-back half of the credential-vending contract: whatever the
    /// rotation loop receives has to reach the `s3_sources` row, or the
    /// instance stores a temporary credential it cannot sign with.
    #[test]
    fn a_vended_temporary_credential_carries_its_token_and_expiry_into_storage() {
        let expires_at = chrono::DateTime::parse_from_rfc3339("2026-09-03T12:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&chrono::Utc);

        let credentials = managed_backup_credentials_from_capability(capability(
            Some("vended-session-token"),
            Some(expires_at),
        ))
        .expect("a complete capability translates");

        assert_eq!(
            credentials.session_token.as_deref(),
            Some("vended-session-token")
        );
        assert_eq!(credentials.credentials_expire_at, Some(expires_at));
    }

    /// A backend that vends a long-lived credential — or one that predates the
    /// temporary-credential protocol and sends neither field — produces a row
    /// shaped exactly like an operator-configured source.
    #[test]
    fn a_vended_long_lived_credential_stores_no_session_token() {
        let credentials = managed_backup_credentials_from_capability(capability(None, None))
            .expect("a capability without the optional fields still translates");

        assert!(credentials.session_token.is_none());
        assert!(credentials.credentials_expire_at.is_none());
    }

    /// This is the boundary where a wire payload first becomes a stored
    /// credential, so `Some("")` — which only a backend can produce, never an
    /// existing self-hosted row — is normalised here rather than left for each
    /// downstream signer to guess about. An empty `X-Amz-Security-Token` gets
    /// signed and rejected; no token at all is correct.
    #[test]
    fn a_vended_empty_session_token_is_normalised_to_none() {
        let credentials = managed_backup_credentials_from_capability(capability(Some(""), None))
            .expect("an empty session token is not a translation failure");

        assert!(
            credentials.session_token.is_none(),
            "an empty session token must be indistinguishable from no session token"
        );
    }

    /// Neither secret may reach a log line or an error string through `{:?}`.
    #[test]
    fn translated_credentials_debug_output_redacts_both_secrets() {
        let credentials = managed_backup_credentials_from_capability(capability(
            Some("vended-session-token"),
            None,
        ))
        .expect("a complete capability translates");

        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("vended-secret"));
        assert!(!rendered.contains("vended-session-token"));
    }

    fn test_credentials(bucket_name: &str) -> temps_entities::s3_sources::S3SourceCredentials {
        temps_entities::s3_sources::S3SourceCredentials {
            name: MANAGED_BACKUP_SOURCE_NAME.to_string(),
            bucket_name: bucket_name.to_string(),
            bucket_path: "tenant".to_string(),
            access_key_id: "AKIA-rotated".to_string(),
            secret_key: "rotated-secret".to_string(),
            session_token: None,
            credentials_expire_at: None,
            region: "auto".to_string(),
            endpoint: Some("https://example.r2.cloudflarestorage.com".to_string()),
            force_path_style: Some(false),
        }
    }

    fn test_cloud_service(db: Arc<sea_orm::DatabaseConnection>) -> CloudService {
        let temp = tempfile::tempdir().expect("cloud-link state dir");
        let link = Arc::new(CloudLink::load_for_loopback_development(
            temp.path().to_path_buf(),
            "test-agent",
        ));
        // Never started, and never read by `upsert_managed_backup_source` —
        // just needed to satisfy the constructor.
        let config = Arc::new(ConfigService::new(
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
        let encryption = Arc::new(EncryptionService::new_from_password("cloud-service-test"));
        CloudService::new(link, config, db, encryption, true)
    }

    fn managed_row(id: i32, bucket_name: &str) -> temps_entities::s3_sources::Model {
        temps_entities::s3_sources::Model {
            id,
            backing_service_id: None,
            name: MANAGED_BACKUP_SOURCE_NAME.to_string(),
            bucket_name: bucket_name.to_string(),
            bucket_path: "tenant".to_string(),
            access_key_id: "AKIA-old".to_string(),
            secret_key: "old-secret".to_string(),
            session_token: None,
            credentials_expire_at: None,
            region: "auto".to_string(),
            endpoint: Some("https://example.r2.cloudflarestorage.com".to_string()),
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

    #[tokio::test]
    async fn disconnect_keeps_a_managed_source_that_holds_per_database_dumps() {
        let count_row = |count: i64| {
            let mut row = std::collections::BTreeMap::new();
            row.insert("num_items".to_string(), sea_orm::Value::BigInt(Some(count)));
            row
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![managed_row(4, "temps-cloud-tenant-abc")]])
                // No continuous archive pinned to it.
                .append_query_results(vec![Vec::<
                    std::collections::BTreeMap<String, sea_orm::Value>,
                >::new()])
                // No schedules, no whole-server backups, two per-database dumps.
                .append_query_results(vec![vec![count_row(0)]])
                .append_query_results(vec![vec![count_row(0)]])
                .append_query_results(vec![vec![count_row(2)]])
                .into_connection(),
        );
        let service = test_cloud_service(db.clone());

        let removed = service
            .remove_managed_backup_source()
            .await
            .expect("the lookups succeed");

        assert!(!removed, "the source still holds per-database dumps");
        drop(service);
        let db = Arc::try_unwrap(db).expect("service must release the mock database");
        assert!(
            !db.into_transaction_log()
                .iter()
                .flat_map(|transaction| transaction.statements())
                .any(|statement| statement.sql.starts_with("DELETE")),
            "the source must not be deleted"
        );
    }

    #[tokio::test]
    async fn upsert_rotates_in_place_when_the_bucket_is_unchanged() {
        let existing = managed_row(1, "temps-cloud-tenant-abc");
        let updated = managed_row(1, "temps-cloud-tenant-abc");
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![existing], vec![updated]])
                .into_connection(),
        );
        let service = test_cloud_service(db);

        let outcome = service
            .upsert_managed_backup_source(test_credentials("temps-cloud-tenant-abc"), false)
            .await
            .expect("rotation against the same bucket should succeed");

        assert!(matches!(outcome, UpsertOutcome::SameBucket));
    }

    #[tokio::test]
    async fn rotation_without_export_consent_cannot_create_or_retarget_a_source() {
        let mut moved = managed_row(1, "existing-bucket");
        moved.bucket_path = "different-prefix".to_string();
        for existing in [vec![], vec![moved], vec![managed_row(1, "other-bucket")]] {
            let db = Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results([existing])
                    .into_connection(),
            );
            let service = test_cloud_service(db);
            assert!(matches!(
                service
                    .upsert_managed_backup_source(test_credentials("existing-bucket"), false)
                    .await,
                Err(CloudServiceError::Client(
                    CloudError::FeatureDisabled { .. }
                ))
            ));
        }
    }

    #[tokio::test]
    async fn upsert_flags_a_bucket_change_instead_of_rotating_silently() {
        let existing = managed_row(1, "temps-cloud-tenant-abc");
        let updated = managed_row(1, "temps-cloud-tenant-XYZ-different");
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![existing], vec![updated]])
                .into_connection(),
        );
        let service = test_cloud_service(db);

        let outcome = service
            .upsert_managed_backup_source(
                test_credentials("temps-cloud-tenant-XYZ-different"),
                true,
            )
            .await
            .expect("the credential should still be rotated even when the bucket changed");

        match outcome {
            UpsertOutcome::BucketChanged {
                previous_bucket_name,
                new_bucket_name,
            } => {
                assert_eq!(previous_bucket_name, "temps-cloud-tenant-abc");
                assert_eq!(new_bucket_name, "temps-cloud-tenant-XYZ-different");
            }
            UpsertOutcome::Created | UpsertOutcome::SameBucket => {
                panic!("expected a bucket-changed outcome")
            }
        }
    }

    /// A [`CloudService`] whose link is already enrolled, so `disconnect`
    /// runs its full release sequence instead of returning `NotEnrolled`.
    /// Returns the `TempDir` too: dropping it removes the state file the link
    /// reads and writes.
    fn linked_cloud_service(
        db: Arc<sea_orm::DatabaseConnection>,
    ) -> (tempfile::TempDir, CloudService) {
        linked_cloud_service_at(db, "http://127.0.0.1:9/")
    }

    /// [`linked_cloud_service`] with its credential issued by `base_url`.
    fn linked_cloud_service_at(
        db: Arc<sea_orm::DatabaseConnection>,
        base_url: &str,
    ) -> (tempfile::TempDir, CloudService) {
        let temp = tempfile::tempdir().expect("cloud-link state dir");
        let state_dir = temp.path().join("cloud-link");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        std::fs::write(
            state_dir.join("state.json"),
            serde_json::json!({
                "instance_id": uuid::Uuid::new_v4(),
                "base_url": base_url,
                "allow_loopback_development": true,
                "token": "test-link-token",
                "tenant_id": serde_json::Value::Null,
                "account_email": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("state file");

        let link = Arc::new(CloudLink::load_for_loopback_development(
            temp.path().to_path_buf(),
            "test-agent",
        ));
        let config = Arc::new(ConfigService::new(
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
        let encryption = Arc::new(EncryptionService::new_from_password("cloud-service-test"));
        (temp, CloudService::new(link, config, db, encryption, true))
    }

    #[tokio::test]
    async fn scoped_backup_changes_are_refused_before_any_mutation() {
        // No database responses queued. A release, configuration write or
        // source update reached before checking authority would fail the test.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let (_dir, service) = linked_cloud_service(db);
        let scoped = BackupScheduleAuthority::Scoped;
        assert!(matches!(
            service.disconnect(scoped).await,
            Err(CloudServiceError::ManagedBackupAdminRequired)
        ));
        assert!(service.link.is_linked());
        for enabled in [true, false] {
            assert!(matches!(
                service
                    .patch_feature_switches(None, Some(enabled), None, None, scoped)
                    .await,
                Err(CloudServiceError::ManagedBackupAdminRequired)
            ));
        }
        assert!(matches!(
            service.reconcile_managed_backup_source(scoped).await,
            Err(CloudServiceError::ManagedBackupAdminRequired)
        ));
    }

    #[tokio::test]
    async fn enrollment_and_rotation_respect_disabled_backups_even_for_admins() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let (_dir, service) = linked_cloud_service(db);
        let admin = BackupScheduleAuthority::InstanceAdmin;
        assert!(!service.link.feature_switches().backups);
        assert!(matches!(
            service
                .provision_managed_backups_after_enrollment(admin)
                .await,
            ManagedBackupOutcome::NotConfigured { .. }
        ));
        assert_eq!(
            service.managed_backup_setup().unwrap().status,
            ManagedBackupSetupStatus::Disabled
        );
        assert_eq!(
            service
                .reconcile_managed_backup_source(admin)
                .await
                .unwrap()
                .status,
            ManagedBackupSetupStatus::Disabled
        );
        assert_eq!(
            service
                .ensure_managed_backup_schedule(admin)
                .await
                .unwrap()
                .status,
            ManagedBackupSetupStatus::Disabled
        );
    }

    #[tokio::test]
    async fn delayed_console_config_rechecks_consent_under_lifecycle_lock() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let (_temp, service) = linked_cloud_service(db.clone());
        service.set_oidc_service(Arc::new(temps_auth::oidc_service::OidcService::new(
            db.clone(),
            Arc::new(EncryptionService::new_from_password("consent-race-test")),
            Arc::new(temps_auth::UserService::new(
                db,
                Arc::new(
                    temps_core::EncryptionService::new(&"7a".repeat(32))
                        .expect("fixed test key must be valid"),
                ),
            )),
        )));
        service.console_access_tx.send_replace(true);
        let guard = service.feature_update_lock.lock().await;
        let mut delayed = Box::pin(service.apply_console_oidc_config(
            temps_auth::oidc_service::ManagedCloudOidcConfig {
                issuer: "https://cloud.example.com".into(),
                client_id: "client".into(),
                client_secret: "test-secret".into(),
            },
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut delayed)
                .await
                .is_err(),
            "provisioning must wait for an ongoing lifecycle operation"
        );
        // The disable path publishes this value while holding the same lock.
        service.console_access_tx.send_replace(false);
        drop(guard);
        assert!(matches!(
            delayed.await,
            Err(CloudServiceError::Client(CloudError::FeatureDisabled {
                feature: "console_access"
            }))
        ));
        // Even stale enabled consent cannot provision a disconnected link.
        service.console_access_tx.send_replace(true);
        service.link.disconnect().unwrap();
        assert!(matches!(
            service
                .apply_console_oidc_config(temps_auth::oidc_service::ManagedCloudOidcConfig {
                    issuer: "https://cloud.example.com".into(),
                    client_id: "client".into(),
                    client_secret: "test-secret".into(),
                },)
                .await,
            Err(CloudServiceError::Client(
                CloudError::FeatureDisabled { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn console_provisioning_without_auth_fails_closed() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let (_temp, service) = linked_cloud_service(db);
        let result = service
            .apply_console_oidc_config(temps_auth::oidc_service::ManagedCloudOidcConfig {
                issuer: "https://cloud.example.com".into(),
                client_id: "client".into(),
                client_secret: "test-secret".into(),
            })
            .await;
        assert!(matches!(
            result,
            Err(CloudServiceError::ConsoleOidcUnavailable)
        ));
    }

    #[tokio::test]
    async fn explicit_disable_retries_failed_provider_revocation() {
        let row = temps_entities::settings::Model {
            id: 1,
            data: temps_config::AppSettings::default().to_json(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![
                    // Each update reads, returns the updated row, and reloads
                    // the invalidated settings cache before revocation.
                    vec![row.clone()],
                    vec![row.clone()],
                    vec![row.clone()],
                    vec![row.clone()],
                    vec![row.clone()],
                    vec![row],
                ])
                .append_exec_results(vec![
                    sea_orm::MockExecResult {
                        last_insert_id: 1,
                        rows_affected: 1,
                    };
                    2
                ])
                .into_connection(),
        );
        let (_temp, service) = linked_cloud_service(db);
        let oidc_db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_errors(vec![
                    sea_orm::DbErr::Custom("revocation unavailable".into()),
                    sea_orm::DbErr::Custom("revocation still unavailable".into()),
                ])
                .into_connection(),
        );
        service.set_oidc_service(Arc::new(temps_auth::oidc_service::OidcService::new(
            oidc_db.clone(),
            Arc::new(EncryptionService::new_from_password("oidc-retry-test")),
            Arc::new(temps_auth::UserService::new(
                oidc_db,
                Arc::new(
                    temps_core::EncryptionService::new(&"7a".repeat(32))
                        .expect("fixed test key must be valid"),
                ),
            )),
        )));
        for _ in 0..2 {
            let result = service
                .patch_feature_switches(
                    None,
                    None,
                    None,
                    Some(false),
                    BackupScheduleAuthority::InstanceAdmin,
                )
                .await;
            assert!(
                matches!(result, Err(CloudServiceError::ConsoleOidcProvisioning(_))),
                "unexpected disable result: {result:?}"
            );
            assert!(
                !service.console_access_enabled(),
                "the relay stays disabled while revocation is retried"
            );
        }
    }

    fn bootstrap_settings_row() -> temps_entities::settings::Model {
        temps_entities::settings::Model {
            id: 1,
            data: temps_config::AppSettings::default().to_json(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn managed_provider_row() -> temps_entities::oidc_providers::Model {
        temps_entities::oidc_providers::Model {
            id: 1,
            name: "Temps Cloud".into(),
            issuer_url: "https://cloud.example.com".into(),
            client_id: "bootstrap-client".into(),
            client_secret_encrypted: "encrypted".into(),
            scopes: "openid email profile temps_cloud_instance_role".into(),
            jit_provisioning: true,
            enabled: true,
            template: "temps_cloud".into(),
            group_claim: "temps_cloud_instance_role".into(),
            role_claim: "temps_cloud_instance_role".into(),
            default_role: "user".into(),
            trust_idp_email: false,
            managed_by_cloud: true,
            admin_only_role_required: true,
            cloud_sessions_confirmed_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn bootstrap_role_mapping_rows() -> Vec<Vec<temps_entities::oidc_role_mappings::Model>> {
        (0..3)
            .map(|id| {
                vec![temps_entities::oidc_role_mappings::Model {
                    id: id + 1,
                    provider_id: 1,
                    priority: id,
                    idp_group: "owner".into(),
                    role: "admin".into(),
                    created_at: chrono::Utc::now(),
                }]
            })
            .collect()
    }

    /// Mock DB for the OIDC side of a successful managed-provider upsert
    /// onto an empty `oidc_providers` table.
    fn oidc_db_accepting_a_first_upsert() -> Arc<sea_orm::DatabaseConnection> {
        let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results(vec![
                // no existing managed row
                vec![],
                // no ordinary provider already using the issuer
                vec![],
                // the inserted managed row
                vec![managed_provider_row()],
            ])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }]);
        let mappings = bootstrap_role_mapping_rows();
        for mapping in mappings {
            db = db.append_query_results(vec![mapping]);
        }
        Arc::new(db.into_connection())
    }

    fn consent_writes_mock(writes: usize) -> sea_orm::MockDatabase {
        let row = bootstrap_settings_row();
        let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres);
        for _ in 0..writes {
            // One consent write consumes three result sets: the locked read,
            // the row Sea-ORM re-selects after UPDATE, and the cache reload.
            db = db.append_query_results(vec![
                vec![row.clone()],
                vec![row.clone()],
                vec![row.clone()],
            ]);
        }
        db.append_exec_results(vec![
            sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            };
            writes
        ])
    }

    fn settings_db_accepting_consent_writes(writes: usize) -> Arc<sea_orm::DatabaseConnection> {
        Arc::new(consent_writes_mock(writes).into_connection())
    }

    /// Every `cloud.console_access_enabled` value that was actually written
    /// to the settings row, in order, read from the mock's statement log.
    /// This is what "persisted" means: the in-memory switch and the watch
    /// channel can say `true` while the row was never saved. The caller must
    /// have dropped every other handle to `db`.
    fn persisted_console_access_writes(db: Arc<sea_orm::DatabaseConnection>) -> Vec<bool> {
        let db = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("a handle to the settings mock is still alive"));
        let mut writes = Vec::new();
        for transaction in db.into_transaction_log() {
            for statement in transaction.statements() {
                let Some(values) = &statement.values else {
                    continue;
                };
                for value in &values.0 {
                    if let sea_orm::Value::Json(Some(document)) = value {
                        if let Some(enabled) = document
                            .pointer("/cloud/console_access_enabled")
                            .and_then(serde_json::Value::as_bool)
                        {
                            writes.push(enabled);
                        }
                    }
                }
            }
        }
        writes
    }

    fn failing_settings_db(
        failures: usize,
        then_succeeding_writes: usize,
    ) -> Arc<sea_orm::DatabaseConnection> {
        let row = bootstrap_settings_row();
        let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors(
                (0..failures).map(|_| sea_orm::DbErr::Custom("settings store unavailable".into())),
            );
        for _ in 0..then_succeeding_writes {
            db = db.append_query_results(vec![
                vec![row.clone()],
                vec![row.clone()],
                vec![row.clone()],
            ]);
        }
        Arc::new(
            db.append_exec_results(vec![
                sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                };
                then_succeeding_writes
            ])
            .into_connection(),
        )
    }

    /// Mock DB for a successful first upsert followed by a revoke that finds
    /// and deletes the row it just created.
    fn oidc_db_upserting_then_revoking() -> Arc<sea_orm::DatabaseConnection> {
        let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results(vec![vec![], vec![], vec![managed_provider_row()]]);
        for mapping in bootstrap_role_mapping_rows() {
            db = db.append_query_results(vec![mapping]);
        }
        Arc::new(
            db.append_query_results(vec![vec![managed_provider_row()]])
                // upsert: delete old mappings; revoke: login states, sessions,
                // ingress grants, mappings, provider.
                .append_exec_results(vec![
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    };
                    6
                ])
                .into_connection(),
        )
    }

    fn attach_oidc(service: &CloudService, oidc_db: Arc<sea_orm::DatabaseConnection>) {
        service.set_oidc_service(Arc::new(temps_auth::oidc_service::OidcService::new(
            oidc_db.clone(),
            Arc::new(EncryptionService::new_from_password("bootstrap-oidc-test")),
            Arc::new(temps_auth::UserService::new(
                oidc_db,
                Arc::new(
                    temps_core::EncryptionService::new(&"7a".repeat(32))
                        .expect("fixed test key must be valid"),
                ),
            )),
        )));
    }

    /// A route table that serves no application.
    struct NoApplications;

    #[async_trait::async_trait]
    impl temps_core::route_table::RouteTableRefresher for NoApplications {
        async fn refresh_routes(&self) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
            Ok(0)
        }

        async fn application_serving_host(
            &self,
            _host: &str,
        ) -> Result<Option<String>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(None)
        }
    }

    /// A route table that serves one application, at this host.
    struct ServesApplication(&'static str);

    #[async_trait::async_trait]
    impl temps_core::route_table::RouteTableRefresher for ServesApplication {
        async fn refresh_routes(&self) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
            Ok(1)
        }

        async fn application_serving_host(
            &self,
            host: &str,
        ) -> Result<Option<String>, Box<dyn std::error::Error + Send + Sync>> {
            Ok((host == self.0).then(|| "a deployed application".to_string()))
        }
    }

    const BOOTSTRAP_FILE: &str = r#"{"issuer":"https://cloud.example.com","client_id":"bootstrap-client","client_secret":"shh"}"#;

    /// ADR-045 Amendment 1: on a hosted plane the file is the consent. With
    /// the switch off and the link not yet established -- the exact state
    /// that used to fail with "feature 'console_access' is disabled" -- the
    /// provider is created, the switch is persisted on, and the file goes.
    #[tokio::test]
    async fn bootstrap_file_grants_consent_and_provisions_without_a_link() {
        let settings_db = settings_db_accepting_consent_writes(1);
        let service = test_cloud_service(settings_db.clone());
        attach_oidc(&service, oidc_db_accepting_a_first_upsert());
        assert!(!service.link.is_linked(), "precondition: not enrolled yet");
        assert!(
            !service.console_access_enabled(),
            "precondition: switch off"
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(&path, BOOTSTRAP_FILE).expect("fixture");

        let outcome = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect("the bootstrap must succeed on an unlinked, switched-off instance");

        let crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome::Applied { consent, .. } =
            outcome
        else {
            panic!("expected Applied");
        };
        let ConsoleAccessConsent::GrantedByBootstrap { previous, new } = consent else {
            panic!("expected consent to be granted by the bootstrap");
        };
        assert!(!previous.console_access, "audit must show the prior state");
        assert!(new.console_access, "audit must show the new state");
        assert!(service.console_access_enabled(), "watch channel is on");
        assert!(
            service.feature_switches().console_access,
            "link feature switch is consistent with the watch channel"
        );
        assert!(!path.exists(), "the file is consumed");
        assert!(!service.link.is_linked(), "the bootstrap does not enroll");
        drop(service);
        assert_eq!(
            persisted_console_access_writes(settings_db),
            vec![true],
            "consent must be saved to the settings row, not only held in memory"
        );
    }

    /// A hosted plane's file also asks for telemetry export: it is switched on,
    /// persisted, and reported for auditing -- after console access, never
    /// instead of it.
    #[tokio::test]
    async fn bootstrap_file_asking_for_telemetry_turns_export_on() {
        let settings_db = settings_db_accepting_consent_writes(2);
        let service = test_cloud_service(settings_db.clone());
        attach_oidc(&service, oidc_db_accepting_a_first_upsert());
        assert!(!service.feature_switches().telemetry, "precondition: off");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(
            &path,
            r#"{"issuer":"https://cloud.example.com","client_id":"bootstrap-client","client_secret":"shh","telemetry_enabled":true}"#,
        )
        .expect("fixture");

        let outcome = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect("the bootstrap must succeed");

        let crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome::Applied {
            consent,
            telemetry,
            ..
        } = outcome
        else {
            panic!("expected Applied");
        };
        assert!(consent.was_granted(), "console access is still granted");
        let crate::TelemetryConsent::GrantedByBootstrap { previous, new } = telemetry else {
            panic!("expected telemetry to be granted by the bootstrap, got {telemetry:?}");
        };
        assert!(!previous.telemetry && new.telemetry);
        assert!(service.feature_switches().telemetry, "link switch is on");
        assert!(!path.exists(), "the file is consumed");
    }

    /// Without the field nothing about telemetry changes -- the shape every
    /// file had before Cloud started asking.
    #[tokio::test]
    async fn bootstrap_file_without_the_telemetry_field_leaves_export_alone() {
        let settings_db = settings_db_accepting_consent_writes(1);
        let service = test_cloud_service(settings_db.clone());
        attach_oidc(&service, oidc_db_accepting_a_first_upsert());
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(&path, BOOTSTRAP_FILE).expect("fixture");

        let outcome = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect("the bootstrap must succeed");

        assert!(matches!(
            outcome,
            crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome::Applied {
                telemetry: crate::TelemetryConsent::NotRequested,
                ..
            }
        ));
        assert!(!service.feature_switches().telemetry);
    }

    /// The address in the file becomes `external_url`, after console access.
    #[tokio::test]
    async fn bootstrap_file_naming_an_address_sets_the_external_url() {
        let row = bootstrap_settings_row();
        let none = Vec::<temps_entities::project_custom_domains::Model>::new;
        // Console access is already on, so only the address is written: the
        // row, the hostname-claim lock and its four checks, the row written,
        // and the cache reload.
        let settings_db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![row.clone()]])
                .append_query_results([none(), none(), none(), none()])
                .append_query_results([vec![row.clone()], vec![row]])
                .append_exec_results(vec![
                    sea_orm::MockExecResult {
                        last_insert_id: 1,
                        rows_affected: 1,
                    };
                    2
                ])
                .into_connection(),
        );
        let service = test_cloud_service(settings_db.clone());
        attach_oidc(&service, oidc_db_accepting_a_first_upsert());
        service.console_access_tx.send_replace(true);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(
            &path,
            r#"{"issuer":"https://cloud.example.com","client_id":"bootstrap-client","client_secret":"shh","external_url":"https://plane.console.example.com"}"#,
        )
        .expect("fixture");

        let outcome = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect("the bootstrap must succeed");

        let crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome::Applied {
            external_url,
            ..
        } = outcome
        else {
            panic!("expected Applied");
        };
        assert_eq!(
            external_url,
            crate::SuppliedExternalUrl::Applied {
                previous: None,
                url: "https://plane.console.example.com".to_string()
            }
        );
        assert!(!path.exists(), "the file is consumed");
    }

    /// The route table is asked about the address's host, and one it serves
    /// an application under is not taken. The sign-in half still applies.
    #[tokio::test]
    async fn bootstrap_file_naming_an_applications_address_leaves_it_alone() {
        // Only the row is read: nothing is written.
        let settings_db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![bootstrap_settings_row()]])
                .into_connection(),
        );
        let service = test_cloud_service(settings_db);
        attach_oidc(&service, oidc_db_accepting_a_first_upsert());
        service.console_access_tx.send_replace(true);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(
            &path,
            r#"{"issuer":"https://cloud.example.com","client_id":"bootstrap-client","client_secret":"shh","external_url":"https://plane.console.example.com"}"#,
        )
        .expect("fixture");

        let outcome = service
            .apply_console_oidc_bootstrap_file(
                &path,
                &ServesApplication("plane.console.example.com"),
            )
            .await
            .expect("the bootstrap must succeed");

        let crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome::Applied {
            external_url,
            ..
        } = outcome
        else {
            panic!("expected Applied");
        };
        assert_eq!(
            external_url,
            crate::SuppliedExternalUrl::HostnameInUse {
                hostname: "plane.console.example.com".to_string(),
                claimed_by: "a deployed application".to_string(),
            }
        );
        assert!(!path.exists(), "the file is consumed");
    }

    /// An address that cannot be used, or saved, never costs the sign-in.
    #[tokio::test]
    async fn bootstrap_file_with_an_unusable_address_still_provisions_sign_in() {
        for (url, saved) in [
            ("http://plane.console.example.com", false),
            ("https://plane.console.example.com", true),
        ] {
            // No settings query is queued: reaching the row fails.
            let service = test_cloud_service(settings_db_accepting_consent_writes(0));
            attach_oidc(&service, oidc_db_accepting_a_first_upsert());
            service.console_access_tx.send_replace(true);
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
            std::fs::write(
                &path,
                format!(
                    r#"{{"issuer":"https://cloud.example.com","client_id":"bootstrap-client","client_secret":"shh","external_url":"{url}"}}"#
                ),
            )
            .expect("fixture");

            let outcome = service
                .apply_console_oidc_bootstrap_file(&path, &NoApplications)
                .await
                .expect("the bootstrap must succeed");

            let crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome::Applied {
                external_url,
                ..
            } = outcome
            else {
                panic!("expected Applied");
            };
            assert_eq!(
                matches!(external_url, crate::SuppliedExternalUrl::Failed { .. }),
                saved,
                "{external_url:?}"
            );
            assert_eq!(
                matches!(external_url, crate::SuppliedExternalUrl::Refused { .. }),
                !saved,
                "{external_url:?}"
            );
            assert!(!path.exists(), "the file is consumed");
        }
    }

    #[tokio::test]
    async fn bootstrap_file_on_an_instance_that_already_consented_leaves_consent_alone() {
        // No settings writes are queued: touching the settings row would fail.
        let settings_db = settings_db_accepting_consent_writes(0);
        let service = test_cloud_service(settings_db.clone());
        attach_oidc(&service, oidc_db_accepting_a_first_upsert());
        service.console_access_tx.send_replace(true);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(&path, BOOTSTRAP_FILE).expect("fixture");

        let outcome = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect("bootstrap on an already-enabled instance must succeed");

        assert!(matches!(
            outcome,
            crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome::Applied {
                consent: ConsoleAccessConsent::AlreadyEnabled,
                ..
            }
        ));
        assert!(!path.exists());
        drop(service);
        assert!(
            persisted_console_access_writes(settings_db).is_empty(),
            "an instance that already consented is not rewritten"
        );
    }

    /// Self-hosted instances never have the file: nothing may change.
    #[tokio::test]
    async fn no_bootstrap_file_changes_nothing_and_leaves_consent_off() {
        // Neither database has queued results; any query would error.
        let settings_db = settings_db_accepting_consent_writes(0);
        let service = test_cloud_service(settings_db.clone());
        attach_oidc(
            &service,
            Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
            ),
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);

        let outcome = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect("a missing file is not an error");

        assert_eq!(
            outcome,
            crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome::NotPresent
        );
        assert!(!service.console_access_enabled());
        assert!(!service.feature_switches().console_access);
        drop(service);
        assert!(
            persisted_console_access_writes(settings_db).is_empty(),
            "no file means no settings write at all"
        );
    }

    /// Provider first, consent second: when the provider cannot be created the
    /// consent write is never even attempted, so nothing needs undoing and
    /// nothing can be left on.
    #[tokio::test]
    async fn failed_provider_upsert_never_writes_consent_and_keeps_the_file() {
        let settings_db = settings_db_accepting_consent_writes(0);
        let service = test_cloud_service(settings_db.clone());
        attach_oidc(
            &service,
            Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_errors(vec![sea_orm::DbErr::Custom(
                        "provider table unavailable".into(),
                    )])
                    .into_connection(),
            ),
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(&path, BOOTSTRAP_FILE).expect("fixture");

        let error = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect_err("a failing upsert must fail the bootstrap");

        assert!(
            error.to_string().contains("provider table unavailable"),
            "the error names the real cause: {error}"
        );
        assert!(matches!(
            error,
            crate::console_oidc_bootstrap::ConsoleOidcBootstrapError::Apply {
                consent: ConsentTrace::Untouched,
                ..
            }
        ));
        assert!(!service.console_access_enabled());
        assert!(!service.feature_switches().console_access);
        assert!(path.exists(), "the file stays in place");
        drop(service);
        assert!(persisted_console_access_writes(settings_db).is_empty());
    }

    /// The consent write fails after the provider was created: the provider
    /// is revoked again, consent is durably written back off, and the failed
    /// attempt is reported so it can be audited.
    #[tokio::test]
    async fn failed_consent_write_revokes_the_provider_and_restores_consent() {
        // First write (grant) fails; the compensating write succeeds.
        let settings_db = failing_settings_db(1, 1);
        let service = test_cloud_service(settings_db.clone());
        attach_oidc(&service, oidc_db_upserting_then_revoking());
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(&path, BOOTSTRAP_FILE).expect("fixture");

        let error = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect_err("a failing consent write must fail the bootstrap");

        assert!(
            error.to_string().contains("settings store unavailable"),
            "the error names the real cause: {error}"
        );
        let crate::console_oidc_bootstrap::ConsoleOidcBootstrapError::Apply { consent, .. } = error
        else {
            panic!("expected an Apply error");
        };
        assert!(
            matches!(
                consent,
                ConsentTrace::WriteFailed {
                    restored: true,
                    provider_revoked: true,
                    ..
                }
            ),
            "the failed consent attempt must be reported: {consent:?}"
        );
        assert!(!service.console_access_enabled());
        assert!(!service.feature_switches().console_access);
        assert!(path.exists(), "the file stays for the next boot to retry");
        drop(service);
        assert_eq!(
            persisted_console_access_writes(settings_db),
            vec![false],
            "the only row ever written says consent is off"
        );
    }

    /// If even the compensating write fails, the in-memory switch is still
    /// forced off (fail closed) and the trace says the row may be stale.
    #[tokio::test]
    async fn failed_consent_write_with_failed_restore_still_fails_closed_in_memory() {
        let settings_db = failing_settings_db(2, 0);
        let service = test_cloud_service(settings_db.clone());
        attach_oidc(&service, oidc_db_upserting_then_revoking());
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(&path, BOOTSTRAP_FILE).expect("fixture");

        let error = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect_err("a failing consent write must fail the bootstrap");

        let crate::console_oidc_bootstrap::ConsoleOidcBootstrapError::Apply { consent, .. } = error
        else {
            panic!("expected an Apply error");
        };
        assert!(
            matches!(
                consent,
                ConsentTrace::WriteFailed {
                    restored: false,
                    provider_revoked: true,
                    ..
                }
            ),
            "an unconfirmed restore must be reported as such: {consent:?}"
        );
        assert!(!service.console_access_enabled(), "relay stays off");
        assert!(!service.feature_switches().console_access);
        assert!(path.exists());
    }

    #[tokio::test]
    async fn bootstrap_without_an_oidc_service_fails_closed_and_grants_nothing() {
        let service = test_cloud_service(settings_db_accepting_consent_writes(0));

        let result = service
            .apply_bootstrap_console_oidc_config(temps_auth::oidc_service::ManagedCloudOidcConfig {
                issuer: "https://cloud.example.com".into(),
                client_id: "client".into(),
                client_secret: "test-secret".into(),
            })
            .await;

        assert!(matches!(
            result,
            Err(ConsoleOidcApplyFailure {
                error: CloudServiceError::ConsoleOidcUnavailable,
                consent: ConsentTrace::Untouched,
            })
        ));
        assert!(!service.console_access_enabled());
    }

    /// The per-connect frame path keeps its guards: a bootstrap that turned
    /// the switch on must not have loosened them.
    #[tokio::test]
    async fn frame_path_still_rejects_when_disabled_or_unlinked() {
        let service = test_cloud_service(settings_db_accepting_consent_writes(0));
        attach_oidc(&service, oidc_db_accepting_a_first_upsert());
        let config = || temps_auth::oidc_service::ManagedCloudOidcConfig {
            issuer: "https://cloud.example.com".into(),
            client_id: "client".into(),
            client_secret: "test-secret".into(),
        };

        // Disabled and unlinked.
        assert!(matches!(
            service.apply_console_oidc_config(config()).await,
            Err(CloudServiceError::Client(CloudError::FeatureDisabled {
                feature: "console_access"
            }))
        ));
        // Enabled but still unlinked (the state right after a bootstrap).
        service.console_access_tx.send_replace(true);
        assert!(matches!(
            service.apply_console_oidc_config(config()).await,
            Err(CloudServiceError::Client(CloudError::FeatureDisabled {
                feature: "console_access"
            }))
        ));
    }

    /// Turning console access off after a bootstrap still tears the managed
    /// provider down (ADR-045 §5): delete role mappings and provider, and
    /// invalidate its sessions and login states.
    #[tokio::test]
    async fn disabling_console_access_after_bootstrap_still_removes_the_provider() {
        // A console-only patch leaves backup setup untouched. With no cached
        // setup, status() counts the existing managed destinations after
        // reloading settings. Model one destination that must stay available.
        let count = std::collections::BTreeMap::from([(
            "num_items".to_string(),
            sea_orm::Value::BigInt(Some(1)),
        )]);
        let service = test_cloud_service(Arc::new(
            consent_writes_mock(1)
                .append_query_results([vec![count]])
                .into_connection(),
        ));
        service.console_access_tx.send_replace(true);
        let oidc_db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![
                    vec![managed_provider_row()],
                    // The provider is gone by the second look.
                    vec![],
                ])
                // Login states, sessions, ingress grants, mappings, provider.
                .append_exec_results(vec![
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    };
                    5
                ])
                .into_connection(),
        );
        attach_oidc(&service, oidc_db);

        let status = service
            .patch_feature_switches(
                None,
                None,
                None,
                Some(false),
                BackupScheduleAuthority::InstanceAdmin,
            )
            .await
            .expect("disabling must succeed and revoke the provider");

        assert!(!status.console_access_enabled);
        assert!(status.managed_backup_setup.ready);
        assert!(!service.console_access_enabled());
        assert!(!service.feature_switches().console_access);
        // The first revoke deleted the row; a second finds nothing to do.
        assert!(!service
            .revoke_console_oidc_provider()
            .await
            .expect("a second revoke is a no-op, not an error"));
    }

    // ---- Real-Postgres tests (skip when no container runtime is available) ----

    async fn postgres_or_skip(name: &str) -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping {name}: {error}");
                None
            }
            Err(error) => panic!("failed to create the {name} test database: {error}"),
        }
    }

    /// The standalone Cloud backfill proves the link it loaded from a data
    /// directory is this database's by comparing it with what the server
    /// recorded. The server records it once it has applied the link at
    /// startup, and records nothing when the settings name a backend the link
    /// was not issued by (the pairing startup refuses).
    #[tokio::test]
    async fn startup_records_the_applied_link_as_this_databases_and_only_that_one() {
        let Some(test_db) = postgres_or_skip("link binding at startup").await else {
            return;
        };
        let db = test_db.connection_arc();

        // Settings still name the default backend, which did not issue the
        // link's credential: configure refuses, nothing is recorded.
        let (_mismatched_dir, mismatched) = linked_cloud_service(db.clone());
        mismatched.initialize().await.expect("startup degrades");
        mismatched.shutdown().await;
        assert_eq!(
            crate::link_binding::recorded_link_binding(db.as_ref())
                .await
                .expect("binding read"),
            None
        );

        let (_dir, service) = linked_cloud_service(db.clone());
        let origin = service
            .link
            .destination()
            .expect("the test link is linked")
            .base_url;
        service
            .config
            .set_cloud_backend_url(&origin)
            .await
            .expect("backend saved");
        service
            .initialize()
            .await
            .expect("startup applies the link");
        service.shutdown().await;

        assert_eq!(
            crate::link_binding::recorded_link_binding(db.as_ref())
                .await
                .expect("binding read"),
            service.link.destination()
        );
    }

    /// A service over a real database: real `ConfigService` settings row,
    /// real `OidcService` tables, link not enrolled.
    fn real_service(db: Arc<sea_orm::DatabaseConnection>) -> CloudService {
        let service = test_cloud_service(db.clone());
        attach_oidc(&service, db);
        service
    }

    async fn persisted_console_access(db: &sea_orm::DatabaseConnection) -> bool {
        match temps_entities::settings::Entity::find_by_id(1)
            .one(db)
            .await
            .expect("settings row query")
        {
            Some(row) => {
                temps_config::AppSettings::from_json(row.data)
                    .cloud
                    .console_access_enabled
            }
            None => false,
        }
    }

    async fn managed_provider_count(db: &sea_orm::DatabaseConnection) -> u64 {
        temps_entities::oidc_providers::Entity::find()
            .filter(temps_entities::oidc_providers::Column::ManagedByCloud.eq(true))
            .count(db)
            .await
            .expect("provider count")
    }

    fn write_bootstrap_file(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let path = dir.path().join(crate::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
        std::fs::write(&path, BOOTSTRAP_FILE).expect("fixture");
        path
    }

    /// End to end against real tables: the file creates an admin-gated,
    /// Cloud-managed provider with its three role mappings, consent is saved
    /// to the settings row, and the file is gone -- all before any enrollment.
    #[tokio::test]
    async fn postgres_bootstrap_provisions_an_admin_gated_provider_and_saves_consent() {
        let Some(test_db) = postgres_or_skip("bootstrap provisioning").await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = real_service(db.clone());
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_bootstrap_file(&dir);

        let outcome = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect("bootstrap against a real database");

        assert!(matches!(
            outcome,
            crate::console_oidc_bootstrap::ConsoleOidcBootstrapOutcome::Applied {
                consent: ConsoleAccessConsent::GrantedByBootstrap { .. },
                ..
            }
        ));
        assert!(persisted_console_access(&db).await, "consent is saved");
        assert!(!path.exists());
        let provider = temps_entities::oidc_providers::Entity::find()
            .filter(temps_entities::oidc_providers::Column::ManagedByCloud.eq(true))
            .one(db.as_ref())
            .await
            .expect("provider query")
            .expect("the managed provider exists");
        assert!(provider.enabled);
        assert!(
            provider.admin_only_role_required,
            "only owners/admins may sign in through the managed provider"
        );
        assert!(
            !provider.trust_idp_email,
            "Cloud must supply verified email provenance on every login"
        );
        assert_eq!(provider.issuer_url, "https://cloud.example.com");
        let mappings = temps_entities::oidc_role_mappings::Entity::find()
            .filter(temps_entities::oidc_role_mappings::Column::ProviderId.eq(provider.id))
            .count(db.as_ref())
            .await
            .expect("mapping count");
        assert_eq!(mappings, 3);
        assert!(!service.link.is_linked());
    }

    /// The frame path keeps its guard after a real bootstrap: consent is on
    /// but the link is not established, so a frame is still refused.
    #[tokio::test]
    async fn postgres_frame_path_still_requires_a_link_after_bootstrap() {
        let Some(test_db) = postgres_or_skip("frame guard").await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = real_service(db.clone());
        let dir = tempfile::tempdir().expect("tempdir");
        service
            .apply_console_oidc_bootstrap_file(&write_bootstrap_file(&dir), &NoApplications)
            .await
            .expect("bootstrap");

        let result = service
            .apply_console_oidc_config(temps_auth::oidc_service::ManagedCloudOidcConfig {
                issuer: "https://cloud.example.com".into(),
                client_id: "other".into(),
                client_secret: "other".into(),
            })
            .await;

        assert!(matches!(
            result,
            Err(CloudServiceError::Client(
                CloudError::FeatureDisabled { .. }
            ))
        ));
    }

    /// A real failure: an ordinary provider already registered for the same
    /// issuer makes the managed upsert refuse (it would bypass the admin
    /// gate). Consent must never be written, and the file must survive.
    #[tokio::test]
    async fn postgres_conflicting_provider_fails_the_bootstrap_without_granting_consent() {
        let Some(test_db) = postgres_or_skip("bootstrap conflict").await else {
            return;
        };
        let db = test_db.connection_arc();
        use sea_orm::{ActiveModelTrait, Set};
        temps_entities::oidc_providers::ActiveModel {
            name: Set("Operator SSO".to_string()),
            issuer_url: Set("https://cloud.example.com".to_string()),
            client_id: Set("operator".to_string()),
            client_secret_encrypted: Set("encrypted".to_string()),
            scopes: Set("openid email profile".to_string()),
            jit_provisioning: Set(false),
            enabled: Set(true),
            template: Set("generic".to_string()),
            group_claim: Set("groups".to_string()),
            role_claim: Set("groups".to_string()),
            default_role: Set("user".to_string()),
            trust_idp_email: Set(false),
            managed_by_cloud: Set(false),
            admin_only_role_required: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("ordinary provider");
        let service = real_service(db.clone());
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_bootstrap_file(&dir);

        let error = service
            .apply_console_oidc_bootstrap_file(&path, &NoApplications)
            .await
            .expect_err("a shadowing provider must fail the bootstrap");

        assert!(matches!(
            error,
            crate::console_oidc_bootstrap::ConsoleOidcBootstrapError::Apply {
                consent: ConsentTrace::Untouched,
                ..
            }
        ));
        assert!(!persisted_console_access(&db).await, "consent not saved");
        assert!(!service.console_access_enabled());
        assert_eq!(managed_provider_count(&db).await, 0);
        assert!(path.exists());
    }

    /// Disabling console access after a bootstrap deletes the managed
    /// provider and its role mappings from the real tables.
    #[tokio::test]
    async fn postgres_disable_after_bootstrap_deletes_the_provider_and_mappings() {
        let Some(test_db) = postgres_or_skip("disable after bootstrap").await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = real_service(db.clone());
        let dir = tempfile::tempdir().expect("tempdir");
        service
            .apply_console_oidc_bootstrap_file(&write_bootstrap_file(&dir), &NoApplications)
            .await
            .expect("bootstrap");
        assert_eq!(managed_provider_count(&db).await, 1);

        service
            .patch_feature_switches(
                None,
                None,
                None,
                Some(false),
                BackupScheduleAuthority::InstanceAdmin,
            )
            .await
            .expect("disable");

        assert!(!persisted_console_access(&db).await);
        assert_eq!(managed_provider_count(&db).await, 0);
        let leftover_mappings = temps_entities::oidc_role_mappings::Entity::find()
            .count(db.as_ref())
            .await
            .expect("mapping count");
        assert_eq!(leftover_mappings, 0, "no orphaned role mappings");
    }

    /// The bootstrap races an operator disabling console access. The lifecycle
    /// lock must serialize them, so whichever wins the persisted switch and the
    /// provider row always agree: on with a provider, or off without one.
    #[tokio::test]
    async fn postgres_bootstrap_racing_a_disable_never_leaves_consent_and_provider_split() {
        let Some(test_db) = postgres_or_skip("bootstrap race").await else {
            return;
        };
        let db = test_db.connection_arc();
        for round in 0..6 {
            let service = real_service(db.clone());
            // Reset to a known state: off, no provider.
            service
                .patch_feature_switches(
                    None,
                    None,
                    None,
                    Some(false),
                    BackupScheduleAuthority::InstanceAdmin,
                )
                .await
                .expect("reset");
            let dir = tempfile::tempdir().expect("tempdir");
            let path = write_bootstrap_file(&dir);

            let (bootstrap, disable) = tokio::join!(
                service.apply_console_oidc_bootstrap_file(&path, &NoApplications),
                service.patch_feature_switches(
                    None,
                    None,
                    None,
                    Some(false),
                    BackupScheduleAuthority::InstanceAdmin,
                ),
            );
            bootstrap.expect("the bootstrap itself must not fail in a race");
            disable.expect("the disable itself must not fail in a race");

            let persisted = persisted_console_access(&db).await;
            let providers = managed_provider_count(&db).await;
            assert_eq!(
                persisted,
                providers == 1,
                "round {round}: consent saved={persisted} but managed providers={providers}"
            );
            assert_eq!(
                service.console_access_enabled(),
                persisted,
                "round {round}: in-memory switch must match the saved one"
            );
        }
    }

    /// Switching Cloud-primary projects back to local storage always fails.
    struct FailingTelemetryFallback;

    #[async_trait::async_trait]
    impl temps_cloud_client::CloudTelemetryFallback for FailingTelemetryFallback {
        async fn revert_to_local(
            &self,
            _reason: temps_cloud_client::CloudFallbackReason,
        ) -> Result<usize, temps_cloud_client::CloudFallbackFailed> {
            Err(temps_cloud_client::CloudFallbackFailed {
                detail: "the database refused the transaction".to_string(),
            })
        }
    }

    /// The telemetry fallback is the disconnect step that can still refuse
    /// it, and its error says nothing was revoked. It used to run after the
    /// backup schedules were released and the console provider revoked, so
    /// a failure left those done, unaudited, behind a link still active. It
    /// now runs first: the database is never touched (the mock has nothing
    /// queued, so a schedule release would fail with a database error
    /// instead), and the link stays as it was.
    #[tokio::test]
    async fn a_disconnect_whose_telemetry_fallback_fails_releases_and_revokes_nothing() {
        // Only the check for continuous archives pinned to the destination.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<
                    std::collections::BTreeMap<String, sea_orm::Value>,
                >::new()])
                .into_connection(),
        );
        let (_temp, service) = linked_cloud_service(db);
        service
            .link
            .set_telemetry_fallback(Arc::new(FailingTelemetryFallback));
        let console_access = service.console_access_enabled();

        let error = service
            .disconnect(BackupScheduleAuthority::InstanceAdmin)
            .await
            .expect_err("a failed fallback fails the disconnect");

        assert!(
            matches!(
                error,
                CloudServiceError::Client(CloudError::TelemetryFallbackFailed { .. })
            ),
            "the fallback failure is reported before any other step ran, got {error}"
        );
        assert!(service.link.is_linked());
        assert!(!service.link.is_disconnecting());
        assert_eq!(service.console_access_enabled(), console_access);
    }

    /// Switches the given number of Cloud-primary projects back to local
    /// storage on its first run, and finds none left on later runs, as the
    /// real fallback would.
    struct RevertingTelemetryFallback {
        remaining: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl temps_cloud_client::CloudTelemetryFallback for RevertingTelemetryFallback {
        async fn revert_to_local(
            &self,
            _reason: temps_cloud_client::CloudFallbackReason,
        ) -> Result<usize, temps_cloud_client::CloudFallbackFailed> {
            Ok(self.remaining.swap(0, std::sync::atomic::Ordering::AcqRel))
        }
    }

    /// An OIDC service whose database fails every query, so revoking the
    /// managed console-access provider fails.
    fn failing_oidc_service() -> Arc<temps_auth::oidc_service::OidcService> {
        let oidc_db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_errors(vec![
                    sea_orm::DbErr::Custom(
                        "connection reset while revoking the managed provider".to_string(),
                    ),
                    sea_orm::DbErr::Custom(
                        "connection reset while revoking the managed provider".to_string(),
                    ),
                ])
                .into_connection(),
        );
        Arc::new(temps_auth::oidc_service::OidcService::new(
            oidc_db.clone(),
            Arc::new(EncryptionService::new_from_password("oidc-revocation-test")),
            Arc::new(temps_auth::UserService::new(
                oidc_db,
                Arc::new(
                    temps_core::EncryptionService::new(&"7a".repeat(32))
                        .expect("fixed test key must be valid"),
                ),
            )),
        ))
    }

    /// The telemetry fallback runs first, so a later step that fails leaves
    /// projects on local storage behind a link still active. That is kept
    /// (the safe direction), but the error says how many moved and what
    /// failed, and a retry, whose own fallback finds nothing left to move,
    /// still reports them.
    #[tokio::test]
    async fn a_disconnect_stopped_after_its_fallback_reports_the_projects_it_moved_and_so_does_the_retry(
    ) {
        // Per attempt: the pinned-archive check, then the managed-backup
        // lookup, each finding nothing.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<
                    std::collections::BTreeMap<String, sea_orm::Value>,
                >::new()])
                .append_query_results(vec![Vec::<temps_entities::s3_sources::Model>::new()])
                .append_query_results(vec![Vec::<
                    std::collections::BTreeMap<String, sea_orm::Value>,
                >::new()])
                .append_query_results(vec![Vec::<temps_entities::s3_sources::Model>::new()])
                .into_connection(),
        );
        let (_temp, service) = linked_cloud_service(db);
        service
            .link
            .set_telemetry_fallback(Arc::new(RevertingTelemetryFallback {
                remaining: std::sync::atomic::AtomicUsize::new(3),
            }));
        service.set_oidc_service(failing_oidc_service());

        for (attempt, reverted_by_this_attempt) in [(1, 3), (2, 0)] {
            let error = service
                .disconnect(BackupScheduleAuthority::InstanceAdmin)
                .await
                .expect_err("a failed console-provider revocation fails the disconnect");
            match &error {
                CloudServiceError::DisconnectIncomplete {
                    progress,
                    failed_step,
                    source,
                } => {
                    assert_eq!(progress.projects_reverted, 3, "attempt {attempt}: {error}");
                    assert_eq!(
                        progress.reverted_by_this_attempt, reverted_by_this_attempt,
                        "attempt {attempt}"
                    );
                    assert!(!progress.link_disconnected && !progress.console_oidc_revoked);
                    assert_eq!(*failed_step, "revoking the managed console-access provider");
                    assert!(
                        matches!(**source, CloudServiceError::ConsoleOidcProvisioning(_)),
                        "attempt {attempt}: {source}"
                    );
                }
                other => panic!("attempt {attempt}: expected DisconnectIncomplete, got {other}"),
            }
            assert!(
                error.to_string().contains("3 project(s)"),
                "the message names the count: {error}"
            );
            assert!(service.link.is_linked(), "the link stays active to retry");
        }
    }

    /// A Cloud stub that accepts every credential revocation.
    async fn revoking_backend() -> Option<String> {
        let app = axum::Router::new().route(
            "/v1/revoke",
            axum::routing::post(|| async { axum::http::StatusCode::NO_CONTENT }),
        );
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping disconnect cleanup test: sandbox denied TCP bind");
                return None;
            }
            Err(error) => panic!("test backend must bind: {error}"),
        };
        let address = listener.local_addr().expect("test backend has an address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Some(format!("http://{address}/"))
    }

    /// Once the credential is forgotten the disconnect happened. A cleanup
    /// failure after it (removing the managed backup destination) used to be
    /// returned bare, so neither the disconnect nor the projects already
    /// moved to local storage were reported or audited. It now carries both.
    #[tokio::test]
    async fn a_cleanup_failure_after_the_credential_is_forgotten_still_reports_what_was_done() {
        let Some(backend) = revoking_backend().await else {
            return;
        };
        // No archive is pinned and release finds no managed destination; the
        // removal after the disconnect fails at its first query.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<
                    std::collections::BTreeMap<String, sea_orm::Value>,
                >::new()])
                .append_query_results(vec![Vec::<temps_entities::s3_sources::Model>::new()])
                .append_query_errors(vec![sea_orm::DbErr::Custom(
                    "connection reset while removing the managed destination".to_string(),
                )])
                .into_connection(),
        );
        let (_temp, service) = linked_cloud_service_at(db, &backend);
        service
            .link
            .set_telemetry_fallback(Arc::new(RevertingTelemetryFallback {
                remaining: std::sync::atomic::AtomicUsize::new(2),
            }));

        let error = service
            .disconnect(BackupScheduleAuthority::InstanceAdmin)
            .await
            .expect_err("the cleanup failure is reported");

        match &error {
            CloudServiceError::DisconnectIncomplete {
                progress,
                failed_step,
                source,
            } => {
                assert!(progress.link_disconnected, "{error}");
                assert_eq!(progress.projects_reverted, 2);
                assert_eq!(progress.reverted_by_this_attempt, 2);
                assert_eq!(*failed_step, "removing the managed backup destination");
                assert!(
                    matches!(**source, CloudServiceError::Database(_)),
                    "{source}"
                );
            }
            other => panic!("expected DisconnectIncomplete, got {other}"),
        }
        let message = error.to_string();
        assert!(
            message.contains("disconnected from Temps Cloud") && !message.contains("still active"),
            "the message does not claim the link is still active: {message}"
        );
        assert!(!service.link.is_linked());
    }

    /// A schedule being created for the managed destination while the
    /// disconnect removes it was not counted (it had not committed), and the
    /// delete then cascaded it away once it had. The removal now locks the
    /// source first: it waits for the insert, counts it, and keeps the
    /// source and the schedule.
    #[tokio::test]
    async fn a_schedule_committed_while_the_destination_is_removed_is_kept_with_it() {
        use sea_orm::{ActiveModelTrait, ConnectionTrait};
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping the destination removal race: {error}");
                return;
            }
            Err(error) => panic!("test database: {error}"),
        };
        let db = database.db.clone();
        let now = chrono::Utc::now();
        let source = temps_entities::s3_sources::ActiveModel {
            name: sea_orm::Set(MANAGED_BACKUP_SOURCE_NAME.to_owned()),
            bucket_name: sea_orm::Set("tenant-bucket".to_owned()),
            region: sea_orm::Set("auto".to_owned()),
            endpoint: sea_orm::Set(Some("https://storage.example.test".to_owned())),
            bucket_path: sea_orm::Set("tenant".to_owned()),
            access_key_id: sea_orm::Set("encrypted-test-key".to_owned()),
            secret_key: sea_orm::Set("encrypted-test-secret".to_owned()),
            force_path_style: sea_orm::Set(Some(false)),
            is_default: sea_orm::Set(true),
            managed_by_cloud: sea_orm::Set(true),
            created_at: sea_orm::Set(now),
            updated_at: sea_orm::Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("managed source inserts");
        let (_temp, service) = linked_cloud_service(db.clone());
        let service = Arc::new(service);

        // An operator's schedule for the destination, not committed yet.
        let creating = db.begin().await.expect("schedule transaction begins");
        creating
            .execute(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO backup_schedules (name, backup_type, retention_period, s3_source_id, \
                 schedule_expression, enabled, created_at, updated_at, tags) \
                 VALUES ('nightly', 'full', 7, $1, '0 0 * * *', true, now(), now(), '[]')",
                vec![source.id.into()],
            ))
            .await
            .expect("schedule inserts");

        let removal = tokio::spawn({
            let service = service.clone();
            async move { service.remove_managed_backup_source().await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        creating.commit().await.expect("schedule commits");
        let removed = tokio::time::timeout(std::time::Duration::from_secs(10), removal)
            .await
            .expect("the removal finishes")
            .expect("the removal task completes")
            .expect("the removal succeeds");

        assert!(!removed, "a referenced destination is kept");
        let schedules = temps_entities::backup_schedules::Entity::find()
            .filter(temps_entities::backup_schedules::Column::S3SourceId.eq(source.id))
            .count(db.as_ref())
            .await
            .expect("schedules count");
        assert_eq!(schedules, 1, "the schedule was not cascaded away");
        assert!(temps_entities::s3_sources::Entity::find_by_id(source.id)
            .one(db.as_ref())
            .await
            .expect("source reads")
            .is_some());
    }

    /// A test database, or `None` (skipping the test) without Docker.
    async fn test_database(what: &str) -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping {what}: {error}");
                None
            }
            Err(error) => panic!("test database: {error}"),
        }
    }

    /// An S3 source row: the managed one, or an operator's.
    async fn insert_s3_source(
        db: &sea_orm::DatabaseConnection,
        name: &str,
        is_default: bool,
        managed_by_cloud: bool,
    ) -> temps_entities::s3_sources::Model {
        use sea_orm::ActiveModelTrait;
        let now = chrono::Utc::now();
        temps_entities::s3_sources::ActiveModel {
            name: sea_orm::Set(name.to_owned()),
            bucket_name: sea_orm::Set("test-bucket".to_owned()),
            region: sea_orm::Set("auto".to_owned()),
            endpoint: sea_orm::Set(Some("https://storage.example.test".to_owned())),
            bucket_path: sea_orm::Set("backups".to_owned()),
            access_key_id: sea_orm::Set("encrypted-test-key".to_owned()),
            secret_key: sea_orm::Set("encrypted-test-secret".to_owned()),
            force_path_style: sea_orm::Set(Some(false)),
            is_default: sea_orm::Set(is_default),
            managed_by_cloud: sea_orm::Set(managed_by_cloud),
            created_at: sea_orm::Set(now),
            updated_at: sea_orm::Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("source inserts")
    }

    /// A Postgres service whose continuous WAL archive is pinned to
    /// `s3_source_id`; returns its id.
    async fn insert_archive_pinned_service(
        db: &sea_orm::DatabaseConnection,
        name: &str,
        s3_source_id: i32,
    ) -> i32 {
        use sea_orm::ConnectionTrait;
        let row = db
            .query_one(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO external_services (name, service_type, status, topology, created_at, \
                 updated_at, continuous_archive_s3_source_id, continuous_archive_pinned_at) \
                 VALUES ($1, 'postgres', 'running', 'standalone', now(), now(), $2, now()) \
                 RETURNING id",
                vec![name.into(), s3_source_id.into()],
            ))
            .await
            .expect("service inserts")
            .expect("the insert returns the row");
        row.try_get("", "id").expect("service id")
    }

    /// Deleting the managed source would only unpin the archive (the foreign
    /// key sets it to NULL) while WAL-G kept writing to the bucket. The
    /// disconnect refuses before changing anything and names the service.
    #[tokio::test]
    async fn a_disconnect_keeps_a_destination_a_continuous_archive_writes_to() {
        let Some(database) = test_database("the archive-pinned disconnect").await else {
            return;
        };
        let db = database.db.clone();
        let source = insert_s3_source(&db, MANAGED_BACKUP_SOURCE_NAME, true, true).await;
        let service_id = insert_archive_pinned_service(&db, "archived-pg", source.id).await;
        let (_temp, service) = linked_cloud_service(db.clone());

        let error = service
            .disconnect(BackupScheduleAuthority::InstanceAdmin)
            .await
            .expect_err("a pinned destination keeps the disconnect from removing it");

        match &error {
            CloudServiceError::ManagedBackupDestinationArchivePinned {
                s3_source_id,
                service_ids,
            } => {
                assert_eq!(*s3_source_id, source.id);
                assert_eq!(service_ids, &vec![service_id]);
            }
            other => panic!("expected the archive-pinned refusal, got {other:?}"),
        }
        assert!(
            error.to_string().contains(&format!("[{service_id}]")),
            "{error}"
        );
        assert!(service.link.is_linked(), "nothing was revoked");
        assert!(temps_entities::s3_sources::Entity::find_by_id(source.id)
            .one(db.as_ref())
            .await
            .expect("source reads")
            .is_some());
        let pin = temps_entities::external_services::Entity::find_by_id(service_id)
            .one(db.as_ref())
            .await
            .expect("service reads")
            .expect("service exists")
            .continuous_archive_s3_source_id;
        assert_eq!(
            pin,
            Some(source.id),
            "the archive was not silently unpinned"
        );
    }

    /// The removal checks again under the source's row lock: a pin made after
    /// the disconnect started keeps the source too.
    #[tokio::test]
    async fn removing_the_destination_refuses_while_a_continuous_archive_writes_to_it() {
        let Some(database) = test_database("the archive-pinned removal").await else {
            return;
        };
        let db = database.db.clone();
        let source = insert_s3_source(&db, MANAGED_BACKUP_SOURCE_NAME, true, true).await;
        let service_id = insert_archive_pinned_service(&db, "late-pinned-pg", source.id).await;
        let (_temp, service) = linked_cloud_service(db.clone());

        let error = service
            .remove_managed_backup_source()
            .await
            .expect_err("a pinned destination is kept");

        assert!(
            matches!(
                &error,
                CloudServiceError::ManagedBackupDestinationArchivePinned { service_ids, .. }
                    if service_ids == &vec![service_id]
            ),
            "{error:?}"
        );
        assert!(temps_entities::s3_sources::Entity::find_by_id(source.id)
            .one(db.as_ref())
            .await
            .expect("source reads")
            .is_some());
    }

    /// Backups that name no destination use the default. Removing the
    /// managed default must leave another source as the default.
    #[tokio::test]
    async fn removing_the_default_managed_destination_promotes_another_source() {
        let Some(database) = test_database("the default promotion on disconnect").await else {
            return;
        };
        let db = database.db.clone();
        let managed = insert_s3_source(&db, MANAGED_BACKUP_SOURCE_NAME, true, true).await;
        let operator = insert_s3_source(&db, "operator bucket", false, false).await;
        let (_temp, service) = linked_cloud_service(db.clone());

        let removed = service
            .remove_managed_backup_source()
            .await
            .expect("an unreferenced destination is removed");

        assert!(removed);
        assert!(temps_entities::s3_sources::Entity::find_by_id(managed.id)
            .one(db.as_ref())
            .await
            .expect("source reads")
            .is_none());
        let promoted = temps_entities::s3_sources::Entity::find_by_id(operator.id)
            .one(db.as_ref())
            .await
            .expect("source reads")
            .expect("the operator's source is kept");
        assert!(
            promoted.is_default,
            "the remaining source became the default"
        );
    }

    /// SECURITY: disconnecting must not report success while the managed
    /// console-access provider — and every session it issued — is still
    /// live. If revocation fails, the link stays intact so the operator sees
    /// the failure and can retry, rather than being told the instance is
    /// disconnected while Cloud identities keep console access.
    #[tokio::test]
    async fn disconnect_fails_when_the_managed_console_provider_cannot_be_revoked() {
        // The service's own DB: no pinned archive, and one lookup for the
        // managed backup source, which finds nothing, so schedule release is
        // a no-op.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<
                    std::collections::BTreeMap<String, sea_orm::Value>,
                >::new()])
                .append_query_results(vec![Vec::<temps_entities::s3_sources::Model>::new()])
                .into_connection(),
        );
        let (_temp, service) = linked_cloud_service(db);

        // The auth DB fails the moment revocation touches it.
        let oidc_db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_errors(vec![sea_orm::DbErr::Custom(
                    "connection reset while revoking the managed provider".to_string(),
                )])
                .into_connection(),
        );
        let oidc = Arc::new(temps_auth::oidc_service::OidcService::new(
            oidc_db.clone(),
            Arc::new(EncryptionService::new_from_password("oidc-revocation-test")),
            Arc::new(temps_auth::UserService::new(
                oidc_db,
                Arc::new(
                    temps_core::EncryptionService::new(&"7a".repeat(32))
                        .expect("fixed test key must be valid"),
                ),
            )),
        ));
        service.set_oidc_service(oidc);

        let error = service
            .disconnect(BackupScheduleAuthority::InstanceAdmin)
            .await
            .expect_err("a failed console-provider revocation must fail the disconnect");
        assert!(
            matches!(error, CloudServiceError::ConsoleOidcProvisioning(_)),
            "expected the revocation failure to surface, got {error}"
        );
        assert!(
            service.link.is_linked(),
            "the link must stay intact so the operator can retry the disconnect"
        );
    }
}

/// [`CloudService::apply_bootstrap_backend_url`] -- in particular that its
/// already-linked decision and its write happen together, so an operator
/// enrollment that lands mid-flight can never leave `cloud.backend_url`
/// naming a backend the persisted credential does not belong to.
#[cfg(test)]
mod bootstrap_backend_url_tests {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::{extract::State, routing::post, Json, Router};
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use temps_cloud_client::CloudLink;
    use temps_cloud_protocol::EnrollRequest;
    use temps_config::AppSettings;

    use super::*;

    /// Some other Cloud than the one the settings row names, so "was this
    /// written?" is unambiguous.
    const BOOTSTRAP_URL: &str = "http://127.0.0.1:65000";

    /// A managed backend that answers any enrollment immediately, except a
    /// code starting with `SLOW-`, which it parks until the test releases it.
    /// That park is the enrollment round-trip the bootstrap must not be able
    /// to slip a settings write into.
    #[derive(Clone, Default)]
    struct Stub {
        parked: Arc<AtomicUsize>,
        release: Arc<tokio::sync::Notify>,
    }

    /// `None` when the sandbox refuses the bind, matching the convention in
    /// `temps-cloud-client`'s enrollment tests: a test that cannot listen
    /// skips rather than failing the suite for an environment reason.
    async fn serve(stub: Stub) -> Option<String> {
        let app = Router::new()
            .route(
                "/v1/enroll",
                post(
                    |State(stub): State<Stub>, Json(request): Json<EnrollRequest>| async move {
                        if request.enrollment_code.starts_with("SLOW-") {
                            stub.parked.fetch_add(1, Ordering::SeqCst);
                            stub.release.notified().await;
                        }
                        Json(serde_json::json!({
                            "tenant_id": Uuid::new_v5(
                                &Uuid::NAMESPACE_OID,
                                request.enrollment_code.as_bytes(),
                            ),
                            "instance_token": format!("inst_{}", request.enrollment_code),
                        }))
                    },
                ),
            )
            .with_state(stub);
        let listener = match tokio::net::TcpListener::bind::<SocketAddr>(
            "127.0.0.1:0".parse().expect("loopback address must parse"),
        )
        .await
        {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping bootstrap backend URL race test: sandbox denied TCP bind");
                return None;
            }
            Err(error) => panic!("test backend must bind: {error}"),
        };
        let address = listener.local_addr().expect("test backend has an address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Some(format!("http://{address}"))
    }

    fn settings_row(backend_url: &str) -> temps_entities::settings::Model {
        let mut settings = AppSettings::default();
        settings.cloud.backend_url = backend_url.to_string();
        let now = chrono::Utc::now();
        temps_entities::settings::Model {
            id: 1,
            data: settings.to_json(),
            created_at: now,
            updated_at: now,
        }
    }

    fn config_service(db: Arc<DatabaseConnection>) -> Arc<ConfigService> {
        Arc::new(ConfigService::new(
            Arc::new(
                temps_config::ServerConfig::new(
                    "127.0.0.1:3000".to_string(),
                    "postgresql://test".to_string(),
                    None,
                    Some("127.0.0.1:8000".to_string()),
                )
                .expect("ServerConfig::new"),
            ),
            db,
        ))
    }

    fn service(link: Arc<CloudLink>, db: Arc<DatabaseConnection>) -> Arc<CloudService> {
        Arc::new(CloudService::new(
            link,
            config_service(db),
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            Arc::new(EncryptionService::new_from_password("bootstrap-test")),
            true,
        ))
    }

    fn unlinked_link() -> (Arc<CloudLink>, tempfile::TempDir) {
        let directory = tempfile::tempdir().expect("temporary state directory");
        let link = Arc::new(CloudLink::load_for_loopback_development(
            directory.path().to_path_buf(),
            "bootstrap-test",
        ));
        (link, directory)
    }

    #[tokio::test]
    async fn settings_only_enrollment_requires_disabled_backups_and_no_managed_source() {
        let Some(backend) = serve(Stub::default()).await else {
            return;
        };
        for (enabled, existing) in [(false, false), (false, true), (true, false)] {
            let (link, _directory) = unlinked_link();
            let mut settings = AppSettings::default();
            settings.cloud.backend_url = backend.clone();
            settings.cloud.backups_enabled = enabled;
            let row = temps_entities::settings::Model {
                data: settings.to_json(),
                ..settings_row(&backend)
            };
            let config = config_service(Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![row]])
                    .into_connection(),
            ));
            let count = std::collections::BTreeMap::from([(
                "num_items".to_string(),
                sea_orm::Value::BigInt(Some(i64::from(existing))),
            )]);
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![count]])
                    .into_connection(),
            );
            let service = CloudService::new(
                Arc::clone(&link),
                config,
                db,
                Arc::new(EncryptionService::new_from_password("enrollment-test")),
                true,
            );
            let result = service
                .enroll_link("test-enrollment", BackupScheduleAuthority::Scoped)
                .await;
            if existing || enabled {
                assert!(matches!(
                    result,
                    Err(CloudServiceError::ManagedBackupAdminRequired)
                ));
                assert!(!link.is_linked());
            } else {
                result.expect("linking without managed backups remains available");
                assert!(link.is_linked());
            }
        }
    }

    #[tokio::test]
    async fn a_refused_enrollment_for_another_organization_leaves_the_link_generation_alone() {
        // Every enrollment points the link at the configured backend before
        // the code is redeemed. With the backend unchanged that used to move
        // the link to a new generation anyway, so a code for another
        // organization, refused once redeemed, still aborted a running
        // activation job as "destination changed".
        let Some(backend) = serve(Stub::default()).await else {
            return;
        };
        let (link, _directory) = unlinked_link();
        let config = config_service(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![settings_row(&backend)], vec![settings_row(&backend)]])
                .into_connection(),
        ));
        let service = CloudService::new(
            Arc::clone(&link),
            config,
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            Arc::new(EncryptionService::new_from_password("enrollment-test")),
            true,
        );
        service
            .enroll_link("organization-a", BackupScheduleAuthority::InstanceAdmin)
            .await
            .expect("the first enrollment links the instance");
        let generation = link.mirror_generation();
        let credential = link.credential_issued_at();

        let refused = service
            .enroll_link("organization-b", BackupScheduleAuthority::InstanceAdmin)
            .await;

        assert!(
            matches!(
                refused,
                Err(CloudServiceError::Client(
                    temps_cloud_client::CloudError::LinkedToDifferentOrganization { .. }
                ))
            ),
            "{refused:?}"
        );
        assert_eq!(
            link.mirror_generation(),
            generation,
            "the link did not move"
        );
        assert_eq!(link.credential_issued_at(), credential);
        assert!(link.is_linked());
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..2_000 {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        false
    }

    #[tokio::test]
    async fn an_unlinked_instance_persists_the_bootstrap_backend_url() {
        let (link, _directory) = unlinked_link();
        // Two rows: the locked read inside the write, then the row the
        // Postgres `UPDATE ... RETURNING` hands back.
        let row = settings_row("https://app.temps.sh");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![row.clone()], vec![row]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );

        let outcome = service(link, db)
            .apply_bootstrap_backend_url(BOOTSTRAP_URL)
            .await
            .expect("a valid URL on an unlinked instance must be persisted");

        assert_eq!(outcome, BootstrapBackendUrlOutcome::Applied);
    }

    #[tokio::test]
    async fn an_invalid_bootstrap_backend_url_is_rejected_before_anything_is_written() {
        let (link, _directory) = unlinked_link();
        // Deliberately no query or exec results: any attempt to touch the
        // settings row would surface as a database error instead of the
        // validation error asserted below.
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());

        let error = service(link, db)
            .apply_bootstrap_backend_url("not a url")
            .await
            .expect_err("an unparsable backend URL must be refused");

        assert!(
            matches!(error, CloudServiceError::InvalidBackend { .. }),
            "expected a validation error, got {error}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_enrollment_that_lands_mid_flight_makes_the_bootstrap_a_no_op() {
        // The race: the instance is unlinked when the unattended bootstrap
        // starts, an operator enrollment is already in flight against the
        // backend the settings row names, and it completes before the
        // bootstrap's write. If the bootstrap wrote anyway, the settings row
        // would name one backend and the persisted credential another, and
        // the next boot would refuse to reconcile them.
        let stub = Stub::default();
        let Some(backend) = serve(stub.clone()).await else {
            return;
        };
        let (link, _directory) = unlinked_link();
        // A single row for the enrollment's settings read, and no exec
        // results at all: if the bootstrap ever attempted its write, it would
        // fail with a database error rather than returning `AlreadyLinked`.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![settings_row(&backend)]])
                .into_connection(),
        );
        let service = service(Arc::clone(&link), db);

        let operator = tokio::spawn({
            let service = Arc::clone(&service);
            async move {
                service
                    .enroll_link("SLOW-operator-code", BackupScheduleAuthority::InstanceAdmin)
                    .await
            }
        });
        assert!(
            wait_until(|| stub.parked.load(Ordering::SeqCst) == 1).await,
            "the operator enrollment must be in flight before the bootstrap runs"
        );

        let bootstrap = tokio::spawn({
            let service = Arc::clone(&service);
            async move { service.apply_bootstrap_backend_url(BOOTSTRAP_URL).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !bootstrap.is_finished(),
            "the bootstrap must not be able to decide 'unlinked' and write while an \
             enrollment is redeeming a code"
        );

        stub.release.notify_one();
        let kind = operator
            .await
            .expect("the operator enrollment task must not panic")
            .expect("the operator enrollment must succeed against the stub");
        assert_eq!(kind.kind, temps_cloud_client::EnrollmentKind::First);
        assert!(link.is_linked());

        let outcome = tokio::time::timeout(Duration::from_secs(5), bootstrap)
            .await
            .expect("the bootstrap must proceed once the enrollment releases the lock")
            .expect("the bootstrap task must not panic")
            .expect("losing to an operator's link is an outcome, not an error");

        assert_eq!(
            outcome,
            BootstrapBackendUrlOutcome::AlreadyLinked,
            "the established link's backend must stand, with nothing written"
        );
    }
}
