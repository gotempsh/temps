// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An alarm, and with it a notification, for every failed deployment.
//!
//! Every failure publishes `DeploymentFailed`, but only project webhooks and
//! the failover recovery alarm listened for it, so a failed build or deploy
//! reached no configured notification provider and the "Deployment failures"
//! and "Build errors" preferences decided nothing.
//!
//! This listens for `DeploymentFailed` and raises a `DeploymentFailed` alarm
//! naming the project, the environment, the deployment and the classified
//! cause of the failure, with how to fix it and where its logs are. The raw
//! failure reason stays out of the alarm: it can carry command lines and
//! container output, and with them credentials, that must not reach a
//! notification channel. The alarm service sends the alarm to the
//! notification providers the routes select and lists it with the project's
//! alarms. Which preference applies depends on the stage the failure is
//! classified in: a failed build or dependency install is a build error,
//! anything else a deployment failure. A preference that is off raises
//! nothing; a minimum severity above warning stores the alarm without
//! notifying. The "Email notifications" and "Slack notifications" switches
//! decide whether the email and Slack providers the routes select get the
//! notification; providers of another kind are not theirs to turn off. The
//! recovery notification of a closed alarm follows the preferences as they
//! are when it closes, and an alarm nobody was told about closes unannounced.
//! That holds whoever closes it: an operator resolving it in the console
//! asks [`FailedDeploymentRecoveryAudience`], which the listener registers
//! with the alarm service.
//!
//! An alarm is about an environment that exists. A failure handled after its
//! environment was deleted (a preview whose branch is gone) raises nothing,
//! and deleting an environment closes the alarms raised here for it, without
//! a recovery notification: nothing recovered, and no later deployment of
//! that environment could close them. Deleting a project deletes its
//! environments' rows with it, which leaves the alarms open and naming
//! neither: those are closed the same way once the project is gone.
//!
//! A failover recovery redeploy is left to [`super::FailoverRecoveryAlarms`],
//! which raises its own critical alarm for it. A later successful deployment
//! of the environment closes either alarm (see
//! [`super::FailoverRecoveryAlarms::on_deployment_succeeded`]). This listener
//! closes the alarms it raised itself too, after the failures queued before
//! the success: the failover listener runs on its own, and could handle the
//! success while this one is still writing (or retrying) an earlier
//! failure's alarm, which would then stay open after the environment
//! recovered.
//!
//! Event-driven, like the failover listener: two lookups and one preference
//! read per failed deployment, and one preference read per success that has
//! alarms to close. Database failures are retried a few times with
//! backoff; an event missed while the listener lags is logged, and the
//! deployment itself still shows as failed.

use std::sync::Arc;

use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect,
};
use temps_core::retry::RetryConfig;
use temps_core::{
    DeploymentFailedJob, DeploymentSucceededJob, EnvironmentDeletedJob, Job, JobQueue,
    ProjectDeletedJob, QueueError,
};
use temps_entities::{alarms, deployments, environments, projects};
use temps_monitoring::alarm_service::{
    stored_silently, AlarmError, AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest,
    RecoveryAudience, RecoveryAudiencePolicy, RecoveryAudiences,
};
use temps_notifications::types::NotificationSeverity;
use temps_notifications::{
    provider_types_on, NotificationChannel, NotificationPreferences, NotificationPreferencesError,
    NotificationPreferencesService,
};
use tracing::{debug, error, info, warn};

use super::failover_recovery_alarms::recovery_of;
use super::failure_classifier::{
    describe_failure, failed_job_id, is_compose_build_failure, DeploymentFailureInfo,
    DeploymentFailureStage,
};

/// Attempts per event, as for the failover recovery alarm: a database blip
/// must not lose a notification, and a database that stays down must not
/// hold up the events behind it for long.
const MAX_ATTEMPTS: u32 = 4;

/// Open alarms a success reads and closes at a time: an environment that
/// kept failing can have any number of them.
pub(crate) const RESOLVE_BATCH: u64 = 100;

#[derive(Debug, thiserror::Error)]
pub enum DeploymentFailureAlarmError {
    #[error("Failed to load {what} for failed deployment {deployment_id}: {source}")]
    Database {
        deployment_id: i32,
        what: &'static str,
        #[source]
        source: DbErr,
    },

    #[error(
        "Failed to read the notification preferences for failed deployment {deployment_id}: \
         {source}"
    )]
    Preferences {
        deployment_id: i32,
        #[source]
        source: NotificationPreferencesError,
    },

    #[error(
        "Failed to read the notification preferences to close the failed-deployment alarms of \
         environment {environment_id} (project {project_id}) after deployment {deployment_id} \
         succeeded: {source}"
    )]
    RecoveryPreferences {
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
        #[source]
        source: NotificationPreferencesError,
    },

    #[error("Failed to raise the alarm for failed deployment {deployment_id}: {source}")]
    Fire {
        deployment_id: i32,
        #[source]
        source: AlarmError,
    },

    #[error(
        "Failed to close the failed-deployment alarms of environment {environment_id} \
         (project {project_id}) after deployment {deployment_id} succeeded: {source}"
    )]
    Resolve {
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
        #[source]
        source: AlarmError,
    },

    #[error(
        "Failed to close the failed-deployment alarms of deleted environment {environment_id} \
         (project {project_id}): {source}"
    )]
    ResolveDeleted {
        project_id: i32,
        environment_id: i32,
        #[source]
        source: AlarmError,
    },

    #[error(
        "Failed to close the failed-deployment alarms left without a project or an \
         environment after project {project_id} was deleted: {source}"
    )]
    ResolveOrphaned {
        project_id: i32,
        #[source]
        source: AlarmError,
    },
}

impl DeploymentFailureAlarmError {
    /// Whether trying again may succeed: a database or alarm-store failure.
    /// Stored preferences that do not parse stay unparseable.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Database { .. } => true,
            Self::Preferences { source, .. } | Self::RecoveryPreferences { source, .. } => {
                matches!(source, NotificationPreferencesError::Database { .. })
            }
            Self::Fire { source, .. }
            | Self::Resolve { source, .. }
            | Self::ResolveDeleted { source, .. }
            | Self::ResolveOrphaned { source, .. } => {
                matches!(source, AlarmError::Database { .. })
            }
        }
    }
}

/// What became of one `DeploymentFailed` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentFailureAlarmOutcome {
    /// The alarm was handed to the alarm service, which notifies unless an
    /// identical alarm fired within its cooldown.
    Raised,
    /// The alarm was stored without a notification: the operator's minimum
    /// severity is above the alarm's.
    RaisedWithoutNotification,
    /// The operator turned off notifications for this kind of failure.
    TurnedOff(FailureKind),
    /// A failover recovery redeploy; its own listener raises the alarm.
    FailoverRecovery,
    /// The deployment no longer exists.
    DeploymentGone,
    /// The deployment's environment was deleted: nobody can fix it there,
    /// and no later deployment of it would close the alarm.
    EnvironmentGone,
    /// The deployment is not failed (any more): the event is stale. A
    /// cancellation that raced the failure left it cancelled, or it was
    /// started again.
    NotFailed,
    /// A newer deployment of the environment already completed: it runs
    /// again, so the alarm would only stay open with nothing to fix. Its
    /// success may have been handled before this failure was published. A
    /// newer deployment that is only promoted (still waiting for its routes
    /// to be confirmed) does not count on its own: it can still fail and
    /// roll back.
    Superseded,
}

/// The notification preference a failed deployment falls under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// "Build errors": the build or its dependency install failed.
    Build,
    /// "Deployment failures": every other stage.
    Deployment,
}

impl FailureKind {
    /// Every stage is named, so a new stage has to pick a preference.
    pub const fn of(stage: DeploymentFailureStage) -> Self {
        use DeploymentFailureStage as S;
        match stage {
            S::Build | S::DependencyInstall => Self::Build,
            S::Source
            | S::Configuration
            | S::Image
            | S::Deploy
            | S::Runtime
            | S::HealthCheck
            | S::Resource
            | S::Platform
            | S::Unknown => Self::Deployment,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Deployment => "deployment",
        }
    }

    /// The preference a failure with `reason`, classified as `failure`,
    /// falls under. A failed image build is a build error whatever the cause
    /// (a full disk, say, is classified as a resource failure): a required
    /// `build_image` job that failed, or a `docker compose build` that did,
    /// whose job is `deploy_compose`. Otherwise the classified stage decides.
    ///
    /// The Compose diagnostic counts where Compose wrote it, not in the log
    /// tail of a service that failed to start: what an application prints
    /// must not choose the preference.
    pub fn of_failure(reason: Option<&str>, failure: Option<&DeploymentFailureInfo>) -> Self {
        if reason.and_then(failed_job_id) == Some("build_image")
            || reason.is_some_and(is_compose_build_failure)
        {
            return Self::Build;
        }
        Self::of(failure.map_or(DeploymentFailureStage::Unknown, |failure| failure.stage))
    }

    /// The kind [`failed_deployment_alarm`] recorded on `alarm`.
    fn of_alarm(alarm: &alarms::Model) -> Self {
        let kind = alarm
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("failure_kind"))
            .and_then(serde_json::Value::as_str);
        if kind == Some(Self::Build.as_str()) {
            Self::Build
        } else {
            Self::Deployment
        }
    }

    fn enabled_in(self, preferences: &NotificationPreferences) -> bool {
        match self {
            Self::Build => preferences.build_errors_enabled,
            Self::Deployment => preferences.deployment_failures_enabled,
        }
    }
}

/// Whether an alarm of `severity` reaches the notification channels under
/// the operator's minimum severity. A minimum that does not parse (the API
/// validates it on write) notifies, so a failure is never silenced by
/// accident.
fn notifies_at(severity: NotificationSeverity, preferences: &NotificationPreferences) -> bool {
    NotificationSeverity::from_str(&preferences.minimum_severity)
        .is_none_or(|minimum| severity >= minimum)
}

/// The kinds of notification provider the operator's channel switches keep
/// a failed deployment's notifications away from: every provider that
/// delivers email while "Email notifications" is off (SMTP and Cloudflare
/// Email alike, as [`provider_types_on`] lists them), the Slack providers
/// while "Slack notifications" is. Providers of every other kind follow
/// their routes.
fn channels_turned_off(preferences: &NotificationPreferences) -> Vec<&'static str> {
    [
        (NotificationChannel::Email, preferences.email_enabled),
        (NotificationChannel::Slack, preferences.slack_enabled),
    ]
    .into_iter()
    .filter(|(_, enabled)| !enabled)
    .flat_map(|(channel, _)| provider_types_on(channel))
    .collect()
}

/// Whether the recovery of `alarm`, raised here, is announced under
/// `preferences` as they are now: only while warnings notify and its kind of
/// failure still does, and never for an alarm nobody was told about.
fn announces_recovery(alarm: &alarms::Model, preferences: &NotificationPreferences) -> bool {
    notifies_at(NotificationSeverity::Warning, preferences)
        && !stored_silently(alarm)
        && FailureKind::of_alarm(alarm).enabled_in(preferences)
}

/// Whether [`failed_deployment_alarm`] raised `alarm`: it names the kind of
/// failure, which a failover recovery's alarm does not. The same test as
/// [`raised_by_failure_alarms`], on a row already read.
fn raised_here(alarm: &alarms::Model) -> bool {
    alarm.alarm_type == AlarmType::DeploymentFailed.as_str()
        && alarm
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("failure_kind"))
            .is_some_and(|kind| !kind.is_null())
}

/// Who hears that an alarm raised here resolved when something else than a
/// successful deployment closes it: an operator in the console, or a sweep.
/// The preferences decide as they do for
/// [`DeploymentFailureAlarms::on_deployment_succeeded`], as they are when
/// the alarm closes: the channel switches, the minimum severity and whether
/// its kind of failure still notifies. Alarms of any other origin are not
/// this policy's to decide.
pub struct FailedDeploymentRecoveryAudience {
    preferences: Arc<NotificationPreferencesService>,
}

impl FailedDeploymentRecoveryAudience {
    pub fn new(preferences: Arc<NotificationPreferencesService>) -> Self {
        Self { preferences }
    }
}

impl RecoveryAudiencePolicy for FailedDeploymentRecoveryAudience {
    fn recovery_audiences<'a>(&'a self, alarms: &'a [&'a alarms::Model]) -> RecoveryAudiences<'a> {
        Box::pin(async move {
            // Read once, and only when an alarm raised here is among them.
            if !alarms.iter().any(|alarm| raised_here(alarm)) {
                return vec![None; alarms.len()];
            }
            let preferences = match self.preferences.get_preferences().await {
                Ok(preferences) => Some(preferences),
                Err(error) => {
                    // The alarm is already resolved. A recovery nobody
                    // hears of is the lesser harm than one sent to a
                    // channel the operator may have turned off.
                    warn!(
                        %error,
                        "Could not read the notification preferences for the recovery of a \
                         failed-deployment alarm; no recovery notification is sent"
                    );
                    None
                }
            };
            alarms
                .iter()
                .map(|alarm| {
                    raised_here(alarm).then(|| match &preferences {
                        Some(preferences) if announces_recovery(alarm, preferences) => {
                            RecoveryAudience::RoutedExcept(channels_turned_off(preferences))
                        }
                        Some(_) | None => RecoveryAudience::Nobody,
                    })
                })
                .collect()
        })
    }
}

/// The alarm for an ordinary failed deployment. It names the classified
/// cause and its fix, never the raw reason: that can hold a failing command
/// line or container output, and credentials in them.
pub(crate) fn failed_deployment_alarm(
    deployment: &deployments::Model,
    project_slug: &str,
    environment_name: &str,
    reason: Option<&str>,
) -> FireAlarmRequest {
    let label = format!("{project_slug}/{environment_name}");
    let id = deployment.id;
    let deployment_path = format!("/projects/{project_slug}/deployments/{id}");
    let failure: Option<DeploymentFailureInfo> =
        describe_failure(reason, Some(deployment.project_id));
    let kind = FailureKind::of_failure(reason, failure.as_ref());
    let title = match kind {
        FailureKind::Build => format!("Build of {label} failed (deployment {id})"),
        FailureKind::Deployment => format!("Deployment {id} of {label} failed"),
    };
    let (cause, remediation) = match &failure {
        Some(failure) => (
            format!(": {}.", failure.title.trim_end_matches('.')),
            format!(" {}", failure.remediation),
        ),
        None => ("; no reason was recorded.".to_string(), String::new()),
    };
    // Notification channels render every key, so an unclassified failure
    // carries no stage or code rather than a literal `null`.
    let mut metadata = serde_json::json!({
        "deployment_path": deployment_path,
        "failure_kind": kind.as_str(),
    });
    if let (Some(failure), Some(fields)) = (&failure, metadata.as_object_mut()) {
        fields.insert("failure_stage".into(), failure.stage.as_str().into());
        fields.insert("failure_code".into(), failure.code.as_str().into());
    }
    FireAlarmRequest {
        project_id: Some(deployment.project_id),
        environment_id: Some(deployment.environment_id),
        deployment_id: Some(id),
        container_id: None,
        service_id: None,
        alarm_type: AlarmType::DeploymentFailed,
        severity: AlarmSeverity::Warning,
        title,
        message: format!(
            "Deployment {id} of {label} failed{cause}{remediation} Read the full error in the \
             deployment's logs at {deployment_path}, fix the cause, then redeploy."
        ),
        metadata: Some(metadata),
    }
}

/// The states of a deployment that finished successfully: `deployed` is a
/// resumed one, and `paused` one an operator paused, which only a deployment
/// that had succeeded can be. A promoted deployment is still `running` until
/// the proxy confirms its routes.
const SUCCEEDED_STATES: [&str; 3] = ["completed", "deployed", "paused"];

/// A deployment of `deployment`'s environment that is newer than it and
/// succeeded, if there is one: the environment ran again after `deployment`
/// was started, so an alarm for its failure would open with nothing to fix
/// and no later success to close it.
///
/// The success of a newer deployment can be published, and handled, before
/// the failure of an older one is: a rejected deployment announces its
/// failure only after its own cleanup. Any newer deployment that succeeded
/// counts, not only the current one: promotion makes a still newer
/// deployment current before the proxy confirms its routes, and if that one
/// rolls back, the successful one runs again without publishing another
/// success. A newer deployment that is only promoted does not count on its
/// own: it can still fail and roll back.
///
/// A newer deployment that succeeded and was torn down since (replaced, or
/// its environment stopped) is `stopped`, and still counts. `stopped` alone
/// proves nothing: a deployment replaced before it ever ran is `stopped`
/// too. `ready_at` does: it is written only by the completion that makes a
/// deployment `completed`, and never cleared. A deployment completed another
/// way has none, and once torn down it does not count.
pub(crate) async fn newer_successful_deployment(
    db: &DatabaseConnection,
    deployment: &deployments::Model,
) -> Result<Option<deployments::Model>, DbErr> {
    deployments::Entity::find()
        .filter(deployments::Column::EnvironmentId.eq(deployment.environment_id))
        .filter(deployments::Column::Id.gt(deployment.id))
        .filter(
            Condition::any()
                .add(deployments::Column::State.is_in(SUCCEEDED_STATES))
                .add(
                    Condition::all()
                        .add(deployments::Column::State.eq("stopped"))
                        .add(deployments::Column::ReadyAt.is_not_null()),
                ),
        )
        .one(db)
        .await
}

/// SQL for an alarm [`failed_deployment_alarm`] raised: it names the kind of
/// failure, which a failover recovery's alarm does not.
pub(crate) fn raised_by_failure_alarms() -> SimpleExpr {
    Expr::cust("metadata->>'failure_kind' IS NOT NULL")
}

/// SQL for an alarm [`failed_deployment_alarm`] did not raise.
pub(crate) fn not_raised_by_failure_alarms() -> SimpleExpr {
    Expr::cust("metadata->>'failure_kind' IS NULL")
}

/// The next [`RESOLVE_BATCH`] open failed-deployment alarms of the
/// environment `event` names that match `owned`, in ID order after
/// `after_id`. Continuing after the last alarm read, whether or not it was
/// closed, ends the walk and skips none.
pub(crate) async fn next_open_alarms(
    db: &DatabaseConnection,
    event: &DeploymentSucceededJob,
    owned: Condition,
    after_id: i32,
) -> Result<Vec<alarms::Model>, DbErr> {
    next_open_alarms_of(db, event.project_id, event.environment_id, owned, after_id).await
}

/// [`next_open_alarms`] for the environment `environment_id` of project
/// `project_id`.
async fn next_open_alarms_of(
    db: &DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    owned: Condition,
    after_id: i32,
) -> Result<Vec<alarms::Model>, DbErr> {
    alarms::Entity::find()
        .filter(alarms::Column::ProjectId.eq(project_id))
        .filter(alarms::Column::EnvironmentId.eq(environment_id))
        .filter(alarms::Column::AlarmType.eq(AlarmType::DeploymentFailed.as_str()))
        .filter(alarms::Column::Status.is_in(["firing", "acknowledged"]))
        .filter(owned)
        .filter(alarms::Column::Id.gt(after_id))
        .order_by_asc(alarms::Column::Id)
        .limit(RESOLVE_BATCH)
        .all(db)
        .await
}

/// Raises an alarm for every failed deployment the notification preferences
/// ask about; see the module documentation.
pub struct DeploymentFailureAlarms {
    db: Arc<DatabaseConnection>,
    alarm_service: Arc<AlarmService>,
    preferences: Arc<NotificationPreferencesService>,
    retry: RetryConfig,
}

impl DeploymentFailureAlarms {
    /// Also registers with `alarm_service` who hears of the recovery of an
    /// alarm raised here that something else resolves
    /// ([`FailedDeploymentRecoveryAudience`]), so that wherever these
    /// alarms are raised, resolving one by hand follows the preferences too.
    pub fn new(
        db: Arc<DatabaseConnection>,
        alarm_service: Arc<AlarmService>,
        preferences: Arc<NotificationPreferencesService>,
    ) -> Self {
        alarm_service.set_recovery_audience_policy(Arc::new(
            FailedDeploymentRecoveryAudience::new(preferences.clone()),
        ));
        Self {
            db,
            alarm_service,
            preferences,
            retry: RetryConfig::new(MAX_ATTEMPTS),
        }
    }

    /// [`Self::on_deployment_failed`], retrying transient failures.
    pub async fn on_deployment_failed_retrying(
        &self,
        event: &DeploymentFailedJob,
    ) -> Result<DeploymentFailureAlarmOutcome, DeploymentFailureAlarmError> {
        self.retry
            .retry_if(
                || self.on_deployment_failed(event),
                DeploymentFailureAlarmError::is_transient,
            )
            .await
    }

    /// [`Self::on_deployment_succeeded`], retrying transient failures.
    pub async fn on_deployment_succeeded_retrying(
        &self,
        event: &DeploymentSucceededJob,
    ) -> Result<usize, DeploymentFailureAlarmError> {
        self.retry
            .retry_if(
                || self.on_deployment_succeeded(event),
                DeploymentFailureAlarmError::is_transient,
            )
            .await
    }

    /// [`Self::on_environment_deleted`], retrying transient failures.
    pub async fn on_environment_deleted_retrying(
        &self,
        event: &EnvironmentDeletedJob,
    ) -> Result<usize, DeploymentFailureAlarmError> {
        self.retry
            .retry_if(
                || self.on_environment_deleted(event),
                DeploymentFailureAlarmError::is_transient,
            )
            .await
    }

    /// [`Self::on_project_deleted`], retrying transient failures.
    pub async fn on_project_deleted_retrying(
        &self,
        event: &ProjectDeletedJob,
    ) -> Result<usize, DeploymentFailureAlarmError> {
        self.retry
            .retry_if(
                || self.on_project_deleted(event),
                DeploymentFailureAlarmError::is_transient,
            )
            .await
    }

    /// Handle one job from the queue, in the order the queue delivers them:
    /// a success is handled only after every failure queued before it has
    /// raised its alarm, so it closes that alarm, and so does the deletion
    /// of the environment.
    pub async fn on_job(&self, job: &Job) {
        match job {
            Job::DeploymentFailed(event) => {
                if let Err(e) = self.on_deployment_failed_retrying(event).await {
                    error!(
                        deployment_id = event.deployment_id,
                        project_id = event.project_id,
                        environment_id = event.environment_id,
                        "{e}"
                    );
                }
            }
            Job::DeploymentSucceeded(event) => {
                if let Err(e) = self.on_deployment_succeeded_retrying(event).await {
                    warn!(
                        deployment_id = event.deployment_id,
                        project_id = event.project_id,
                        environment_id = event.environment_id,
                        "{e}"
                    );
                }
            }
            Job::EnvironmentDeleted(event) => {
                if let Err(e) = self.on_environment_deleted_retrying(event).await {
                    warn!(
                        project_id = event.project_id,
                        environment_id = event.environment_id,
                        "{e}"
                    );
                }
            }
            Job::ProjectDeleted(event) => {
                if let Err(e) = self.on_project_deleted_retrying(event).await {
                    warn!(project_id = event.project_id, "{e}");
                }
            }
            _ => {}
        }
    }

    /// Listen for deployment outcomes for as long as the process runs.
    pub fn spawn(self: Arc<Self>, queue: Arc<dyn JobQueue>) -> tokio::task::JoinHandle<()> {
        let mut receiver = queue.subscribe();
        tokio::spawn(async move {
            debug!("Deployment failure alarms are listening for deployment outcomes");
            loop {
                match receiver.recv().await {
                    Ok(job) => self.on_job(&job).await,
                    Err(QueueError::ChannelClosed) => {
                        info!("Job queue closed; deployment failure alarms stopped listening");
                        return;
                    }
                    Err(e) => {
                        // Lagging behind the queue loses events; say so, the
                        // failed deployment itself is still recorded.
                        warn!(
                            "Deployment failure alarms could not read a deployment event; a \
                             failed deployment in it raises no alarm or notification: {e}"
                        );
                    }
                }
            }
        })
    }

    /// Raise the alarm for `event` unless the notification preference for
    /// its kind of failure is off.
    pub async fn on_deployment_failed(
        &self,
        event: &DeploymentFailedJob,
    ) -> Result<DeploymentFailureAlarmOutcome, DeploymentFailureAlarmError> {
        let deployment_id = event.deployment_id;
        let database = |what| {
            move |source| DeploymentFailureAlarmError::Database {
                deployment_id,
                what,
                source,
            }
        };
        let Some(deployment) = deployments::Entity::find_by_id(deployment_id)
            .one(self.db.as_ref())
            .await
            .map_err(database("the deployment"))?
        else {
            debug!(deployment_id, "Failed deployment no longer exists");
            return Ok(DeploymentFailureAlarmOutcome::DeploymentGone);
        };
        // Every publisher marks the deployment failed before it publishes.
        // One that is not failed now was cancelled as it failed, or started
        // again: there is nothing to fix, and no later success would close
        // the alarm of a deployment the operator stopped.
        if deployment.state != "failed" {
            info!(
                deployment_id,
                state = %deployment.state,
                "Deployment is no longer failed; no alarm raised for its failure event"
            );
            return Ok(DeploymentFailureAlarmOutcome::NotFailed);
        }
        if recovery_of(&deployment).is_some() {
            return Ok(DeploymentFailureAlarmOutcome::FailoverRecovery);
        }

        // The stored reason is the one the console shows; the event's is the
        // same text, kept for a row written before the reason was.
        let reason = deployment
            .cancelled_reason
            .as_deref()
            .or(event.error_message.as_deref())
            .filter(|reason| !reason.trim().is_empty());
        let kind = FailureKind::of_failure(
            reason,
            describe_failure(reason, Some(deployment.project_id)).as_ref(),
        );
        let preferences = self.preferences.get_preferences().await.map_err(|source| {
            DeploymentFailureAlarmError::Preferences {
                deployment_id,
                source,
            }
        })?;
        if !kind.enabled_in(&preferences) {
            debug!(
                deployment_id,
                failure_kind = kind.as_str(),
                "Notifications for this kind of deployment failure are turned off"
            );
            return Ok(DeploymentFailureAlarmOutcome::TurnedOff(kind));
        }

        // The environment already runs again when a newer deployment of it
        // succeeded; see `newer_successful_deployment`.
        let completed_newer = newer_successful_deployment(self.db.as_ref(), &deployment)
            .await
            .map_err(database("a newer completed deployment of the environment"))?;
        if let Some(newer) = completed_newer {
            info!(
                deployment_id,
                environment_id = deployment.environment_id,
                newer_deployment_id = newer.id,
                "Deployment failed after a newer deployment of the environment succeeded; no alarm raised"
            );
            return Ok(DeploymentFailureAlarmOutcome::Superseded);
        }

        // A failed row outlives its environment: a preview's branch can be
        // deleted while its failure is still queued. Its deletion closed the
        // alarms raised so far, and would never see one raised now.
        //
        // The alarm names the environment as this row does, not as the event
        // does: a publisher that could not read the environment sends the
        // failure all the same, with no name.
        let Some(environment_name) = environments::Entity::find_by_id(deployment.environment_id)
            .filter(environments::Column::DeletedAt.is_null())
            .select_only()
            .column(environments::Column::Name)
            .into_tuple::<String>()
            .one(self.db.as_ref())
            .await
            .map_err(database("the environment"))?
        else {
            info!(
                deployment_id,
                environment_id = deployment.environment_id,
                "Deployment failed in an environment that was deleted; no alarm raised"
            );
            return Ok(DeploymentFailureAlarmOutcome::EnvironmentGone);
        };

        let project_slug = projects::Entity::find_by_id(deployment.project_id)
            .one(self.db.as_ref())
            .await
            .map_err(database("the project"))?
            .map(|project| project.slug)
            .unwrap_or_else(|| format!("project-{}", deployment.project_id));
        let request =
            failed_deployment_alarm(&deployment, &project_slug, &environment_name, reason);
        let notify = notifies_at(NotificationSeverity::Warning, &preferences);
        let channels_off = channels_turned_off(&preferences);
        let fired = if notify {
            self.alarm_service
                .fire_alarm_excluding(request, &channels_off)
                .await
        } else {
            // Marked as stored silently, so that resolving it, here or in
            // the console, sends no recovery notification either.
            self.alarm_service.fire_alarm_unannounced(request).await
        };
        fired.map_err(|source| DeploymentFailureAlarmError::Fire {
            deployment_id,
            source,
        })?;
        info!(
            deployment_id,
            project_id = deployment.project_id,
            environment_id = deployment.environment_id,
            failure_kind = kind.as_str(),
            notify,
            channels_turned_off = %channels_off.join(","),
            "Deployment failed; alarm raised"
        );
        Ok(if notify {
            DeploymentFailureAlarmOutcome::Raised
        } else {
            DeploymentFailureAlarmOutcome::RaisedWithoutNotification
        })
    }

    /// A successful deployment of the environment closes the open alarms
    /// this listener raised for it and for older deployments: it runs again.
    /// A newer deployment's failure, handled before this success, stays
    /// open. A failover recovery's alarm is left to
    /// [`super::FailoverRecoveryAlarms`], which handles the events in its own
    /// order: this success may precede a recovery that failed after it.
    /// Returns how many it closed.
    ///
    /// The recovery notification follows the preferences as they are now,
    /// not as they were when the alarm opened: it goes out only while this
    /// kind of failure still notifies at warning severity, and not to a
    /// channel that is turned off. An alarm stored without a notification
    /// closes without one whatever the preferences say now.
    pub async fn on_deployment_succeeded(
        &self,
        event: &DeploymentSucceededJob,
    ) -> Result<usize, DeploymentFailureAlarmError> {
        let resolve_error = |source| DeploymentFailureAlarmError::Resolve {
            project_id: event.project_id,
            environment_id: event.environment_id,
            deployment_id: event.deployment_id,
            source,
        };
        let mut closed = 0;
        let mut after_id = 0;
        // Read once, and only when there is an alarm to close.
        let mut preferences: Option<NotificationPreferences> = None;
        loop {
            let owned = Condition::all()
                .add(raised_by_failure_alarms())
                .add(alarms::Column::DeploymentId.lte(event.deployment_id));
            let open = next_open_alarms(self.db.as_ref(), event, owned, after_id)
                .await
                .map_err(|source| resolve_error(AlarmError::from(source)))?;
            let Some(last) = open.last() else { break };
            after_id = last.id;
            let last_batch = (open.len() as u64) < RESOLVE_BATCH;
            let current = match preferences.take() {
                Some(current) => current,
                None => self.preferences.get_preferences().await.map_err(|source| {
                    DeploymentFailureAlarmError::RecoveryPreferences {
                        project_id: event.project_id,
                        environment_id: event.environment_id,
                        deployment_id: event.deployment_id,
                        source,
                    }
                })?,
            };
            let preferences: &NotificationPreferences = preferences.insert(current);
            // An alarm nobody was told about closes without a recovery
            // notification, and so does one whose kind of failure no longer
            // notifies.
            let (announced, quiet): (Vec<_>, Vec<_>) = open
                .into_iter()
                .partition(|alarm| announces_recovery(alarm, preferences));
            closed += self
                .alarm_service
                .resolve_open_alarms_excluding(
                    announced,
                    AlarmType::DeploymentFailed,
                    &channels_turned_off(preferences),
                )
                .await
                .map_err(resolve_error)?
                .len();
            closed += self
                .alarm_service
                .resolve_open_alarms_silent(quiet, AlarmType::DeploymentFailed)
                .await
                .map_err(resolve_error)?
                .len();
            if last_batch {
                break;
            }
        }
        if closed > 0 {
            info!(
                project_id = event.project_id,
                environment_id = event.environment_id,
                deployment_id = event.deployment_id,
                closed,
                "Environment deployed successfully; closed its failed-deployment alarms"
            );
        }
        Ok(closed)
    }

    /// The environment `event` names was deleted: close the open alarms
    /// this listener raised for it, which no later deployment of it can
    /// close. Returns how many it closed.
    ///
    /// Only this listener's alarms of that environment in that project are
    /// read, and each is closed only while the environment is gone, which
    /// the update itself decides: a deletion handled late, after the
    /// environment was restored, closes nothing. No recovery notification
    /// is sent, since nothing recovered; `Job::AlarmResolved` still is.
    pub async fn on_environment_deleted(
        &self,
        event: &EnvironmentDeletedJob,
    ) -> Result<usize, DeploymentFailureAlarmError> {
        let resolve_error = |source| DeploymentFailureAlarmError::ResolveDeleted {
            project_id: event.project_id,
            environment_id: event.environment_id,
            source,
        };
        let mut closed = 0;
        let mut after_id = 0;
        loop {
            let open = next_open_alarms_of(
                self.db.as_ref(),
                event.project_id,
                event.environment_id,
                Condition::all().add(raised_by_failure_alarms()),
                after_id,
            )
            .await
            .map_err(|source| resolve_error(AlarmError::from(source)))?;
            let Some(last) = open.last() else { break };
            after_id = last.id;
            let last_batch = (open.len() as u64) < RESOLVE_BATCH;
            closed += self
                .alarm_service
                .resolve_open_alarms_of_gone_environments_silent(open, AlarmType::DeploymentFailed)
                .await
                .map_err(resolve_error)?
                .len();
            if last_batch {
                break;
            }
        }
        if closed > 0 {
            info!(
                project_id = event.project_id,
                environment_id = event.environment_id,
                closed,
                "Environment deleted; closed its failed-deployment alarms"
            );
        }
        Ok(closed)
    }

    /// The project `event` names was deleted: close the open alarms this
    /// listener raised that are left naming neither a project nor an
    /// environment. Returns how many it closed.
    ///
    /// Deleting a project announces each of its environments as deleted
    /// before its rows are removed, while they still exist, so
    /// [`Self::on_environment_deleted`] closes nothing then; and the delete
    /// clears the project, environment and deployment of the project's
    /// alarms instead of removing them. They would stay firing with no
    /// project to list them under and no deployment that could close them.
    /// This event is sent only after the delete committed, so whichever of
    /// the two is handled first, and whether a failure raised its alarm
    /// before or after the environments were announced, the alarms are
    /// orphaned by the time this runs.
    ///
    /// Nothing is deleted, and nothing is matched by a value the event
    /// carries: the alarms no longer name the project. An alarm is closed
    /// only when this listener raised it (it records the kind of failure,
    /// which no other alarm does) and it names no project and no
    /// environment, which this listener's alarms always do until those rows
    /// are deleted. So every alarm found belongs to a project that is gone,
    /// this one or one whose event was missed; another project's alarms,
    /// alarms of another type and a failover recovery's alarm are not read.
    /// No recovery notification is sent, since nothing recovered;
    /// `Job::AlarmResolved` still is.
    pub async fn on_project_deleted(
        &self,
        event: &ProjectDeletedJob,
    ) -> Result<usize, DeploymentFailureAlarmError> {
        let resolve_error = |source| DeploymentFailureAlarmError::ResolveOrphaned {
            project_id: event.project_id,
            source,
        };
        let mut closed = 0;
        let mut after_id = 0;
        loop {
            let open = alarms::Entity::find()
                .filter(alarms::Column::ProjectId.is_null())
                .filter(alarms::Column::EnvironmentId.is_null())
                .filter(alarms::Column::AlarmType.eq(AlarmType::DeploymentFailed.as_str()))
                .filter(alarms::Column::Status.is_in(["firing", "acknowledged"]))
                .filter(raised_by_failure_alarms())
                .filter(alarms::Column::Id.gt(after_id))
                .order_by_asc(alarms::Column::Id)
                .limit(RESOLVE_BATCH)
                .all(self.db.as_ref())
                .await
                .map_err(|source| resolve_error(AlarmError::from(source)))?;
            let Some(last) = open.last() else { break };
            after_id = last.id;
            let last_batch = (open.len() as u64) < RESOLVE_BATCH;
            closed += self
                .alarm_service
                .resolve_open_alarms_of_gone_environments_silent(open, AlarmType::DeploymentFailed)
                .await
                .map_err(resolve_error)?
                .len();
            if last_batch {
                break;
            }
        }
        if closed > 0 {
            info!(
                project_id = event.project_id,
                closed, "Project deleted; closed the failed-deployment alarms it left behind"
            );
        }
        Ok(closed)
    }
}

#[cfg(test)]
mod tests;
