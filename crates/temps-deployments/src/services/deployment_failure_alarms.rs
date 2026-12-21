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
//! notifying.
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
//! read per failed deployment. Database failures are retried a few times with
//! backoff; an event missed while the listener lags is logged, and the
//! deployment itself still shows as failed.

use std::sync::Arc;

use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect,
};
use temps_core::retry::RetryConfig;
use temps_core::{DeploymentFailedJob, DeploymentSucceededJob, Job, JobQueue, QueueError};
use temps_entities::{alarms, deployments, projects};
use temps_monitoring::alarm_service::{
    AlarmError, AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest,
};
use temps_notifications::types::NotificationSeverity;
use temps_notifications::{
    NotificationPreferences, NotificationPreferencesError, NotificationPreferencesService,
};
use tracing::{debug, error, info, warn};

use super::failover_recovery_alarms::recovery_of;
use super::failure_classifier::{
    describe_failure, failed_job_id, DeploymentFailureInfo, DeploymentFailureStage,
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
}

impl DeploymentFailureAlarmError {
    /// Whether trying again may succeed: a database or alarm-store failure.
    /// Stored preferences that do not parse stay unparseable.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Database { .. } => true,
            Self::Preferences { source, .. } => {
                matches!(source, NotificationPreferencesError::Database { .. })
            }
            Self::Fire { source, .. } | Self::Resolve { source, .. } => {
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
    pub fn of_failure(reason: Option<&str>, failure: Option<&DeploymentFailureInfo>) -> Self {
        if reason.and_then(failed_job_id) == Some("build_image")
            || reason.is_some_and(|reason| reason.contains(COMPOSE_BUILD_FAILED))
        {
            return Self::Build;
        }
        Self::of(failure.map_or(DeploymentFailureStage::Unknown, |failure| failure.stage))
    }

    fn enabled_in(self, preferences: &NotificationPreferences) -> bool {
        match self {
            Self::Build => preferences.build_errors_enabled,
            Self::Deployment => preferences.deployment_failures_enabled,
        }
    }
}

/// What a failed `docker compose build` says, whichever stage the rest of
/// its output is classified in.
const COMPOSE_BUILD_FAILED: &str = "docker compose build failed";

/// Whether an alarm of `severity` reaches the notification channels under
/// the operator's minimum severity. A minimum that does not parse (the API
/// validates it on write) notifies, so a failure is never silenced by
/// accident.
fn notifies_at(severity: NotificationSeverity, preferences: &NotificationPreferences) -> bool {
    NotificationSeverity::from_str(&preferences.minimum_severity)
        .is_none_or(|minimum| severity >= minimum)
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
/// resumed one. A promoted deployment is still `running` until the proxy
/// confirms its routes.
const SUCCEEDED_STATES: [&str; 2] = ["completed", "deployed"];

/// Metadata key marking an alarm stored without a notification, so its
/// resolution sends none either.
const SILENT_KEY: &str = "stored_silently";

/// Whether `alarm` was stored without a notification.
fn stored_silently(alarm: &alarms::Model) -> bool {
    alarm
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(SILENT_KEY))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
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
    alarms::Entity::find()
        .filter(alarms::Column::ProjectId.eq(event.project_id))
        .filter(alarms::Column::EnvironmentId.eq(event.environment_id))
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
    pub fn new(
        db: Arc<DatabaseConnection>,
        alarm_service: Arc<AlarmService>,
        preferences: Arc<NotificationPreferencesService>,
    ) -> Self {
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

    /// Handle one job from the queue, in the order the queue delivers them:
    /// a success is handled only after every failure queued before it has
    /// raised its alarm, so it closes that alarm.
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

        // The success of a newer deployment can be published, and handled,
        // before this failure is: the environment then already runs again.
        // Any newer deployment of the environment that completed counts, not
        // only the current one: promotion makes a still newer deployment
        // current before the proxy confirms its routes, and if that one rolls
        // back, the completed one runs again without publishing another
        // success. A newer deployment that is only promoted does not count on
        // its own: it can still fail and roll back.
        let completed_newer = deployments::Entity::find()
            .filter(deployments::Column::EnvironmentId.eq(deployment.environment_id))
            .filter(deployments::Column::Id.gt(deployment.id))
            .filter(deployments::Column::State.is_in(SUCCEEDED_STATES))
            .one(self.db.as_ref())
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

        let project_slug = projects::Entity::find_by_id(deployment.project_id)
            .one(self.db.as_ref())
            .await
            .map_err(database("the project"))?
            .map(|project| project.slug)
            .unwrap_or_else(|| format!("project-{}", deployment.project_id));
        let mut request =
            failed_deployment_alarm(&deployment, &project_slug, &event.environment_name, reason);
        let notify = notifies_at(NotificationSeverity::Warning, &preferences);
        if !notify {
            // Only on an alarm nobody is told about: notification channels
            // render every metadata key.
            if let Some(fields) = request
                .metadata
                .as_mut()
                .and_then(serde_json::Value::as_object_mut)
            {
                fields.insert(SILENT_KEY.into(), true.into());
            }
        }
        let fired = if notify {
            self.alarm_service.fire_alarm(request).await
        } else {
            self.alarm_service.fire_alarm_silent(request).await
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
            // An alarm nobody was told about closes without a recovery
            // notification either.
            let (silent, notified): (Vec<_>, Vec<_>) = open.into_iter().partition(stored_silently);
            closed += self
                .alarm_service
                .resolve_open_alarms(notified, AlarmType::DeploymentFailed)
                .await
                .map_err(resolve_error)?
                .len();
            closed += self
                .alarm_service
                .resolve_open_alarms_silent(silent, AlarmType::DeploymentFailed)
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use temps_core::notifications::{
        EmailMessage, NotificationData, NotificationError, NotificationService,
    };
    use temps_entities::{alarms, notification_preferences};

    /// Records every notification the alarm service sends.
    #[derive(Default)]
    struct RecordingNotifications(Mutex<Vec<NotificationData>>);

    #[async_trait::async_trait]
    impl NotificationService for RecordingNotifications {
        async fn send_notification(
            &self,
            notification: NotificationData,
        ) -> Result<(), NotificationError> {
            self.0
                .lock()
                .expect("notifications lock")
                .push(notification);
            Ok(())
        }
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
    }

    #[derive(Default)]
    struct RecordingQueue(Mutex<Vec<Job>>);

    #[async_trait::async_trait]
    impl JobQueue for RecordingQueue {
        async fn send(&self, job: Job) -> Result<(), QueueError> {
            self.0.lock().expect("queue lock").push(job);
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("not needed for these tests")
        }
    }

    const BUILD_FAILURE: &str = "Required job 'build_image' failed: Failed to build image: \
                                 Build failed: process \"/bin/sh -c npm run build\" did not \
                                 complete successfully: exit code: 1";
    const IMAGE_PULL_FAILURE: &str = "Required job 'pull_external_image' failed: Failed to pull \
                                      image registry.example.test/team/app:missing: manifest \
                                      unknown";

    fn deployment(
        id: i32,
        context: Option<serde_json::Value>,
        reason: Option<&str>,
    ) -> deployments::Model {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "project_id": 3,
            "environment_id": 7,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "slug": format!("shop-{id}"),
            "state": "failed",
            "context_vars": context,
            "cancelled_reason": reason,
            "docker_socket_mounted": false,
        }))
        .expect("deployment fixture matches the entity")
    }

    fn project() -> projects::Model {
        let mut project = crate::jobs::temps_yaml::test_support::uploaded_source_project(3);
        project.slug = "shop".to_string();
        project
    }

    fn stored_preferences(
        preferences: &NotificationPreferences,
    ) -> notification_preferences::Model {
        let now = chrono::Utc::now();
        notification_preferences::Model {
            id: 1,
            preferences: serde_json::to_string(preferences).expect("preferences serialize"),
            created_at: now,
            updated_at: now,
        }
    }

    fn inserted_alarm(id: i32) -> alarms::Model {
        let now = chrono::Utc::now();
        alarms::Model {
            id,
            project_id: Some(3),
            environment_id: Some(7),
            deployment_id: Some(42),
            container_id: None,
            service_id: None,
            alarm_type: "deployment_failed".to_string(),
            severity: "warning".to_string(),
            status: "firing".to_string(),
            title: String::new(),
            message: None,
            metadata: None,
            fired_at: now,
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn failed_event(deployment_id: i32) -> DeploymentFailedJob {
        DeploymentFailedJob {
            deployment_id,
            project_id: 3,
            environment_id: 7,
            environment_name: "production".to_string(),
            error_message: None,
        }
    }

    struct Handled {
        outcome: DeploymentFailureAlarmOutcome,
        sql: String,
        jobs: Vec<Job>,
        notifications: Vec<NotificationData>,
    }

    fn listener(
        db: Arc<DatabaseConnection>,
        notifications: Arc<RecordingNotifications>,
        queue: Arc<RecordingQueue>,
    ) -> DeploymentFailureAlarms {
        let alarms = Arc::new(AlarmService::new(db.clone(), notifications, queue));
        DeploymentFailureAlarms::new(
            db.clone(),
            alarms,
            Arc::new(NotificationPreferencesService::new(db)),
        )
    }

    /// Runs `on_deployment_failed` for `event` against `mock`.
    async fn handle(mock: MockDatabase, event: DeploymentFailedJob) -> Handled {
        let db = Arc::new(mock.into_connection());
        let queue = Arc::new(RecordingQueue::default());
        let notifications = Arc::new(RecordingNotifications::default());
        let listener = listener(db.clone(), notifications.clone(), queue.clone());
        let outcome = listener
            .on_deployment_failed(&event)
            .await
            .expect("handled");
        drop(listener);
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log();
        let jobs = std::mem::take(&mut *queue.0.lock().expect("queue lock"));
        let notifications = std::mem::take(&mut *notifications.0.lock().expect("lock"));
        Handled {
            outcome,
            sql: format!("{log:?}"),
            jobs,
            notifications,
        }
    }

    /// The queries a raised alarm runs after the preferences: the project,
    /// the cooldown check, the insert, then the project and environment the
    /// notification names.
    fn raising(mock: MockDatabase) -> MockDatabase {
        mock.append_query_results([Vec::<deployments::Model>::new()])
            .append_query_results([vec![project()]])
            .append_query_results([Vec::<alarms::Model>::new()])
            .append_query_results([vec![inserted_alarm(5)]])
            .append_query_results([vec![project()]])
            .append_query_results([Vec::<temps_entities::environments::Model>::new()])
    }

    /// Issue 2452: a failed deployment reached no notification provider.
    #[tokio::test]
    async fn a_failed_image_pull_notifies_with_the_project_environment_and_reason() {
        let handled = handle(
            raising(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![deployment(
                        42,
                        Some(serde_json::json!({ "trigger": "manual" })),
                        Some(IMAGE_PULL_FAILURE),
                    )]])
                    // No stored preferences: the defaults, every kind on.
                    .append_query_results([Vec::<notification_preferences::Model>::new()]),
            ),
            failed_event(42),
        )
        .await;
        assert_eq!(handled.outcome, DeploymentFailureAlarmOutcome::Raised);
        assert!(handled.sql.contains("INSERT INTO"), "{}", handled.sql);
        assert!(handled.sql.contains("deployment_failed"), "{}", handled.sql);
        assert!(
            handled
                .jobs
                .iter()
                .any(|job| matches!(job, Job::AlarmFired(_))),
            "the alarm reaches webhooks and the dashboard"
        );
        let [notification] = handled.notifications.as_slice() else {
            panic!("one notification: {:?}", handled.notifications);
        };
        assert_eq!(
            notification.title,
            "Deployment 42 of shop/production failed"
        );
        let failure = describe_failure(Some(IMAGE_PULL_FAILURE), Some(3)).expect("classified");
        assert!(
            notification.message.contains(&failure.title),
            "the classified cause: {}",
            notification.message
        );
        assert!(
            !notification.message.contains("manifest unknown"),
            "the raw reason stays in the logs: {}",
            notification.message
        );
        assert!(
            notification
                .message
                .contains("/projects/shop/deployments/42"),
            "{}",
            notification.message
        );
        assert_eq!(notification.severity.as_deref(), Some("warning"));
        assert_eq!(
            notification
                .metadata
                .get("failure_kind")
                .map(String::as_str),
            Some("deployment")
        );
    }

    #[tokio::test]
    async fn a_failed_build_is_a_build_error() {
        let handled = handle(
            raising(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![deployment(42, None, Some(BUILD_FAILURE))]])
                    .append_query_results([Vec::<notification_preferences::Model>::new()]),
            ),
            failed_event(42),
        )
        .await;
        assert_eq!(handled.outcome, DeploymentFailureAlarmOutcome::Raised);
        let [notification] = handled.notifications.as_slice() else {
            panic!("one notification: {:?}", handled.notifications);
        };
        assert_eq!(
            notification.title,
            "Build of shop/production failed (deployment 42)"
        );
        assert_eq!(
            notification
                .metadata
                .get("failure_kind")
                .map(String::as_str),
            Some("build")
        );
    }

    #[tokio::test]
    async fn turning_build_errors_off_silences_builds_but_not_other_failures() {
        let preferences = NotificationPreferences {
            build_errors_enabled: false,
            ..Default::default()
        };
        let build = handle(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![deployment(42, None, Some(BUILD_FAILURE))]])
                .append_query_results([vec![stored_preferences(&preferences)]]),
            failed_event(42),
        )
        .await;
        assert_eq!(
            build.outcome,
            DeploymentFailureAlarmOutcome::TurnedOff(FailureKind::Build)
        );
        assert!(!build.sql.contains("INSERT INTO"), "{}", build.sql);
        assert!(build.jobs.is_empty());
        assert!(build.notifications.is_empty());

        let pull = handle(
            raising(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![deployment(43, None, Some(IMAGE_PULL_FAILURE))]])
                    .append_query_results([vec![stored_preferences(&preferences)]]),
            ),
            failed_event(43),
        )
        .await;
        assert_eq!(pull.outcome, DeploymentFailureAlarmOutcome::Raised);
        assert_eq!(pull.notifications.len(), 1);
    }

    #[tokio::test]
    async fn turning_deployment_failures_off_silences_them() {
        let preferences = NotificationPreferences {
            deployment_failures_enabled: false,
            ..Default::default()
        };
        let handled = handle(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![deployment(42, None, Some(IMAGE_PULL_FAILURE))]])
                .append_query_results([vec![stored_preferences(&preferences)]]),
            failed_event(42),
        )
        .await;
        assert_eq!(
            handled.outcome,
            DeploymentFailureAlarmOutcome::TurnedOff(FailureKind::Deployment)
        );
        assert!(handled.notifications.is_empty());
        assert!(!handled.sql.contains("INSERT INTO"), "{}", handled.sql);
    }

    /// The failover recovery listener raises its own, critical alarm; a
    /// second one here would notify twice.
    #[tokio::test]
    async fn a_failover_recovery_is_left_to_its_own_alarm() {
        let handled = handle(
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![deployment(
                42,
                Some(serde_json::json!({ "trigger": "failover_recovery" })),
                Some(IMAGE_PULL_FAILURE),
            )]]),
            failed_event(42),
        )
        .await;
        assert_eq!(
            handled.outcome,
            DeploymentFailureAlarmOutcome::FailoverRecovery
        );
        assert!(handled.notifications.is_empty());
        assert!(
            !handled.sql.contains("notification_preferences"),
            "{}",
            handled.sql
        );
    }

    #[tokio::test]
    async fn a_deployment_that_is_gone_raises_nothing() {
        let handled = handle(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<deployments::Model>::new()]),
            failed_event(42),
        )
        .await;
        assert_eq!(
            handled.outcome,
            DeploymentFailureAlarmOutcome::DeploymentGone
        );
        assert!(handled.jobs.is_empty());
        assert!(handled.notifications.is_empty());
    }

    #[tokio::test]
    async fn the_event_reason_is_used_when_the_row_has_none() {
        let mut event = failed_event(42);
        event.error_message = Some(IMAGE_PULL_FAILURE.to_string());
        let handled = handle(
            raising(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![deployment(42, None, None)]])
                    .append_query_results([Vec::<notification_preferences::Model>::new()]),
            ),
            event,
        )
        .await;
        let [notification] = handled.notifications.as_slice() else {
            panic!("one notification: {:?}", handled.notifications);
        };
        // The event's reason is the one classified: "no reason was
        // recorded" would mean the row's empty reason won.
        assert!(
            notification.message.contains("Image or tag not found")
                && !notification.message.contains("manifest unknown"),
            "{}",
            notification.message
        );
    }

    #[tokio::test]
    async fn a_preferences_read_error_names_the_deployment_and_is_retried() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![deployment(42, None, Some(BUILD_FAILURE))]])
                .append_query_errors([DbErr::Custom("connection lost".into())])
                .into_connection(),
        );
        let error = listener(
            db,
            Arc::new(RecordingNotifications::default()),
            Arc::new(RecordingQueue::default()),
        )
        .on_deployment_failed(&failed_event(42))
        .await
        .expect_err("a preferences read error is returned");
        let message = error.to_string();
        assert!(message.contains("deployment 42"), "{message}");
        assert!(message.contains("connection lost"), "{message}");
        assert!(error.is_transient());
    }

    #[tokio::test]
    async fn a_database_blip_is_retried_and_the_notification_still_sent() {
        let db = Arc::new(
            raising(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_errors([DbErr::Custom("connection reset".into())])
                    .append_query_results([vec![deployment(42, None, Some(BUILD_FAILURE))]])
                    .append_query_results([Vec::<notification_preferences::Model>::new()]),
            )
            .into_connection(),
        );
        let notifications = Arc::new(RecordingNotifications::default());
        let mut listener = listener(
            db,
            notifications.clone(),
            Arc::new(RecordingQueue::default()),
        );
        listener.retry = RetryConfig::new(MAX_ATTEMPTS)
            .with_base_delay(std::time::Duration::from_millis(1))
            .with_max_delay(std::time::Duration::from_millis(1));
        assert_eq!(
            listener
                .on_deployment_failed_retrying(&failed_event(42))
                .await
                .expect("the second attempt succeeds"),
            DeploymentFailureAlarmOutcome::Raised
        );
        assert_eq!(notifications.0.lock().expect("lock").len(), 1);
    }

    #[test]
    fn unparseable_preferences_are_not_retried() {
        let error = DeploymentFailureAlarmError::Preferences {
            deployment_id: 1,
            source: NotificationPreferencesError::Serialization {
                operation: "deserialize",
                source: serde_json::from_str::<NotificationPreferences>("{").expect_err("not json"),
            },
        };
        assert!(!error.is_transient());
        let fire = |source| DeploymentFailureAlarmError::Fire {
            deployment_id: 1,
            source,
        };
        assert!(fire(AlarmError::Database {
            operation: "insert".into(),
            reason: "gone".into(),
        })
        .is_transient());
        assert!(!fire(AlarmError::NotFound {
            alarm_id: 1,
            project_id: None,
        })
        .is_transient());
    }

    #[test]
    fn only_build_and_dependency_install_failures_are_build_errors() {
        use DeploymentFailureStage as S;
        for stage in [S::Build, S::DependencyInstall] {
            assert_eq!(FailureKind::of(stage), FailureKind::Build, "{stage:?}");
        }
        for stage in [
            S::Source,
            S::Configuration,
            S::Image,
            S::Deploy,
            S::Runtime,
            S::HealthCheck,
            S::Resource,
            S::Platform,
            S::Unknown,
        ] {
            assert_eq!(FailureKind::of(stage), FailureKind::Deployment, "{stage:?}");
        }
    }

    #[test]
    fn a_failure_without_a_reason_still_says_so_and_how_to_find_out() {
        let alarm =
            failed_deployment_alarm(&deployment(42, None, None), "shop", "production", None);
        assert_eq!(alarm.title, "Deployment 42 of shop/production failed");
        assert!(
            alarm.message.contains("no reason was recorded"),
            "{}",
            alarm.message
        );
        assert!(
            alarm.message.contains("/projects/shop/deployments/42"),
            "{}",
            alarm.message
        );
        assert_eq!(alarm.deployment_id, Some(42));
        assert_eq!(alarm.environment_id, Some(7));
        assert_eq!(alarm.severity, AlarmSeverity::Warning);
        let metadata = alarm.metadata.expect("metadata");
        assert!(metadata.get("failure_stage").is_none(), "{metadata}");

        let alarm = failed_deployment_alarm(
            &deployment(42, None, None),
            "shop",
            "production",
            Some("Required job 'deploy_container' failed: port 3000 is in use. "),
        );
        assert!(
            !alarm.message.contains("port 3000") && !alarm.message.contains(".."),
            "the classified cause, one full stop after it: {}",
            alarm.message
        );
    }

    /// A failing command line or container output can carry a credential
    /// the build-secret masking does not know; the alarm, and with it every
    /// notification channel, never sees the raw reason.
    #[test]
    fn a_credential_in_the_failure_reason_never_reaches_the_alarm() {
        let secret = "s3cr3t-T0ken-value";
        for reason in [
            format!(
                "Required job 'build_image' failed: Build failed: process \"/bin/sh -c curl -H \
                 'Authorization: Bearer {secret}' https://example.test\" did not complete"
            ),
            format!(
                "Required job 'deploy_compose' failed: service web is not ready: container \
                 exited (1); last output:\n{secret}\nlistening failed"
            ),
        ] {
            let alarm = failed_deployment_alarm(
                &deployment(42, None, Some(&reason)),
                "shop",
                "production",
                Some(&reason),
            );
            let metadata = alarm.metadata.expect("metadata").to_string();
            for text in [&alarm.title, &alarm.message, &metadata] {
                assert!(!text.contains(secret), "{text}");
            }
            assert!(
                alarm.message.contains("/projects/shop/deployments/42"),
                "{}",
                alarm.message
            );
        }
    }

    /// A `docker compose build` that ran out of disk is classified as a
    /// resource failure, but it is still a failed build.
    #[test]
    fn a_failed_compose_build_is_a_build_error_whatever_its_cause() {
        let reason = "Required job 'deploy_compose' failed: Compose prepare/pull failed: Docker \
                      Compose command failed for project 'app': docker compose build failed: \
                      failed to solve: write /var/lib/docker/tmp/layer: no space left on device";
        let failure = describe_failure(Some(reason), Some(3)).expect("classified");
        assert_eq!(failure.stage, DeploymentFailureStage::Resource);
        assert_eq!(
            FailureKind::of_failure(Some(reason), Some(&failure)),
            FailureKind::Build
        );
    }

    /// "Critical only" keeps a warning off the notification channels; the
    /// failure is still listed with the project's alarms.
    #[tokio::test]
    async fn a_minimum_severity_above_warning_stores_the_alarm_without_notifying() {
        let preferences = NotificationPreferences {
            minimum_severity: "critical".to_string(),
            ..Default::default()
        };
        let handled = handle(
            raising(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![deployment(42, None, Some(IMAGE_PULL_FAILURE))]])
                    .append_query_results([vec![stored_preferences(&preferences)]]),
            ),
            failed_event(42),
        )
        .await;
        assert_eq!(
            handled.outcome,
            DeploymentFailureAlarmOutcome::RaisedWithoutNotification
        );
        assert!(handled.sql.contains("INSERT INTO"), "{}", handled.sql);
        assert!(
            handled.notifications.is_empty(),
            "{:?}",
            handled.notifications
        );

        for minimum in ["info", "warning"] {
            let preferences = NotificationPreferences {
                minimum_severity: minimum.to_string(),
                ..Default::default()
            };
            assert!(
                notifies_at(NotificationSeverity::Warning, &preferences),
                "{minimum}"
            );
        }
    }

    /// A migrated test database, or `None` (with the reason printed) when no
    /// container runtime is available. Any other setup failure fails the test.
    async fn database_or_skip() -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker unavailable; skipping: {error}");
                None
            }
            Err(error) => panic!("failed to prepare test database: {error}"),
        }
    }

    /// A project, its production environment and a deployment of it that
    /// failed pulling its image, with build-error notifications turned off.
    async fn failed_deployment_in(
        db: &Arc<DatabaseConnection>,
    ) -> (
        projects::Model,
        temps_entities::environments::Model,
        deployments::Model,
    ) {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{environments, preset::Preset, upstream_config::UpstreamList};

        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("Shop".to_string()),
            slug: Set("shop".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            host: Set(String::new()),
            subdomain: Set("shop-production".to_string()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("environment");
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("shop-failed".to_string()),
            state: Set("failed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            cancelled_reason: Set(Some(IMAGE_PULL_FAILURE.to_string())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("deployment");
        NotificationPreferencesService::new(db.clone())
            .update_preferences(NotificationPreferences {
                build_errors_enabled: false,
                ..Default::default()
            })
            .await
            .expect("preferences");
        (project, environment, deployment)
    }

    /// Against the real schema: the stored preferences are read, the alarm
    /// row is written and the notification is sent.
    #[tokio::test]
    async fn a_failed_deployment_raises_a_stored_alarm_and_a_notification() {
        use sea_orm::{ColumnTrait, QueryFilter};

        let Some(test_db) = database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment, deployment) = failed_deployment_in(&db).await;

        let notifications = Arc::new(RecordingNotifications::default());
        let outcome = listener(
            db.clone(),
            notifications.clone(),
            Arc::new(RecordingQueue::default()),
        )
        .on_deployment_failed(&DeploymentFailedJob {
            deployment_id: deployment.id,
            project_id: project.id,
            environment_id: environment.id,
            environment_name: environment.name.clone(),
            error_message: Some(IMAGE_PULL_FAILURE.to_string()),
        })
        .await
        .expect("handled");
        assert_eq!(outcome, DeploymentFailureAlarmOutcome::Raised);

        let alarm = alarms::Entity::find()
            .filter(alarms::Column::DeploymentId.eq(deployment.id))
            .one(db.as_ref())
            .await
            .expect("alarm query")
            .expect("the alarm row");
        assert_eq!(alarm.alarm_type, "deployment_failed");
        assert_eq!(alarm.project_id, Some(project.id));
        assert_eq!(alarm.environment_id, Some(environment.id));
        let notifications = notifications.0.lock().expect("lock");
        let [notification] = notifications.as_slice() else {
            panic!("one notification: {notifications:?}");
        };
        assert_eq!(
            notification.title,
            format!("Deployment {} of shop/production failed", deployment.id)
        );
        assert!(
            notification.message.contains("Image or tag not found")
                && !notification.message.contains("manifest unknown"),
            "{}",
            notification.message
        );
    }
    /// The failover listener handles events on its own, so it can close the
    /// environment's alarms for a success before this listener has written
    /// (or finished retrying) the alarm of a failure queued before it. This
    /// listener handles the success itself, after that failure, and closes
    /// the alarm.
    #[tokio::test]
    async fn a_success_closes_the_alarm_of_a_failure_queued_before_it() {
        use sea_orm::{ColumnTrait, QueryFilter};

        let Some(test_db) = database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment, failed) = failed_deployment_in(&db).await;
        let listener = listener(
            db.clone(),
            Arc::new(RecordingNotifications::default()),
            Arc::new(RecordingQueue::default()),
        );
        let alarm_of_failed = || async {
            alarms::Entity::find()
                .filter(alarms::Column::DeploymentId.eq(failed.id))
                .one(db.as_ref())
                .await
                .expect("alarm query")
                .expect("the alarm row")
        };

        // The failover listener already handled the success: there was no
        // alarm to close yet. This listener then gets both, in order.
        listener
            .on_job(&Job::DeploymentFailed(DeploymentFailedJob {
                deployment_id: failed.id,
                project_id: project.id,
                environment_id: environment.id,
                environment_name: environment.name.clone(),
                error_message: Some(IMAGE_PULL_FAILURE.to_string()),
            }))
            .await;
        assert_eq!(alarm_of_failed().await.status, "firing");

        listener
            .on_job(&Job::DeploymentSucceeded(DeploymentSucceededJob {
                deployment_id: failed.id + 1,
                project_id: project.id,
                environment_id: environment.id,
                environment_name: environment.name.clone(),
                commit_sha: None,
                url: None,
                health_check_path: None,
            }))
            .await;
        assert_eq!(alarm_of_failed().await.status, "resolved");
    }

    /// An alarm stored without a notification (the minimum severity is above
    /// warning) closes without a recovery notification too: the operator
    /// was never told it opened.
    #[tokio::test]
    async fn a_silently_stored_alarm_closes_silently() {
        use sea_orm::{ColumnTrait, QueryFilter};

        let Some(test_db) = database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment, failed) = failed_deployment_in(&db).await;
        NotificationPreferencesService::new(db.clone())
            .update_preferences(NotificationPreferences {
                minimum_severity: "critical".to_string(),
                ..Default::default()
            })
            .await
            .expect("preferences");
        let notifications = Arc::new(RecordingNotifications::default());
        let listener = listener(
            db.clone(),
            notifications.clone(),
            Arc::new(RecordingQueue::default()),
        );

        let outcome = listener
            .on_deployment_failed(&DeploymentFailedJob {
                deployment_id: failed.id,
                project_id: project.id,
                environment_id: environment.id,
                environment_name: environment.name.clone(),
                error_message: Some(IMAGE_PULL_FAILURE.to_string()),
            })
            .await
            .expect("handled");
        assert_eq!(
            outcome,
            DeploymentFailureAlarmOutcome::RaisedWithoutNotification
        );
        let closed = listener
            .on_deployment_succeeded(&DeploymentSucceededJob {
                deployment_id: failed.id + 1,
                project_id: project.id,
                environment_id: environment.id,
                environment_name: environment.name.clone(),
                commit_sha: None,
                url: None,
                health_check_path: None,
            })
            .await
            .expect("resolved");
        assert_eq!(closed, 1);

        let alarm = alarms::Entity::find()
            .filter(alarms::Column::DeploymentId.eq(failed.id))
            .one(db.as_ref())
            .await
            .expect("alarm query")
            .expect("the alarm row");
        assert_eq!(alarm.status, "resolved");
        let sent = notifications.0.lock().expect("lock");
        assert!(sent.is_empty(), "no notification at all: {sent:?}");
    }

    /// A required `build_image` job that failed is a build error whatever the
    /// classifier calls its cause: a full disk is a resource failure, and it
    /// used to fall under "Deployment failures".
    #[test]
    fn a_failed_build_job_is_a_build_error_whatever_its_cause() {
        let reason = "Required job 'build_image' failed: Failed to build image: write \
                      /var/lib/docker/tmp/layer: no space left on device";
        let failure = describe_failure(Some(reason), Some(1));
        assert_ne!(
            failure.as_ref().map(|failure| failure.stage),
            Some(DeploymentFailureStage::Build),
            "classified by its cause"
        );
        assert_eq!(
            FailureKind::of_failure(Some(reason), failure.as_ref()),
            FailureKind::Build
        );
        let alarm = failed_deployment_alarm(
            &deployment(7, None, Some(reason)),
            "shop",
            "production",
            Some(reason),
        );
        assert_eq!(
            alarm.title,
            "Build of shop/production failed (deployment 7)"
        );

        // An image pull is still a deployment failure.
        let pull = describe_failure(Some(IMAGE_PULL_FAILURE), Some(1));
        assert_eq!(
            FailureKind::of_failure(Some(IMAGE_PULL_FAILURE), pull.as_ref()),
            FailureKind::Deployment
        );
    }

    /// An environment that failed many times in a row: its alarms are read
    /// and closed a batch at a time, each batch after the last alarm of the
    /// one before.
    #[tokio::test]
    async fn a_success_closes_many_alarms_in_batches() {
        let silent = |id| {
            let mut alarm = inserted_alarm(id);
            alarm.metadata = Some(serde_json::json!({
                "failure_kind": "deployment",
                (SILENT_KEY): true,
            }));
            alarm
        };
        let closed_row = |id: i32| BTreeMap::from([("id", sea_orm::Value::from(id))]);
        let batch = i32::try_from(RESOLVE_BATCH).expect("a small batch");
        let first: Vec<i32> = (1001..=1000 + batch).collect();
        let last = 1001 + batch;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([first.iter().copied().map(silent).collect::<Vec<_>>()])
                .append_query_results([first.iter().copied().map(closed_row).collect::<Vec<_>>()])
                .append_query_results([vec![silent(last)]])
                .append_query_results([vec![closed_row(last)]])
                .into_connection(),
        );
        let listener = listener(
            db.clone(),
            Arc::new(RecordingNotifications::default()),
            Arc::new(RecordingQueue::default()),
        );
        let closed = listener
            .on_deployment_succeeded(&DeploymentSucceededJob {
                deployment_id: 43,
                project_id: 3,
                environment_id: 7,
                environment_name: "production".to_string(),
                commit_sha: None,
                url: None,
                health_check_path: None,
            })
            .await
            .expect("resolved");
        assert_eq!(closed, first.len() + 1);
        drop(listener);
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert_eq!(sql.matches(" LIMIT ").count(), 2, "{sql}");
        assert!(
            sql.contains(&format!("Int(Some({}))", 1000 + batch)),
            "the second batch starts after the first one's last alarm: {sql}"
        );
    }

    /// Against the real schema: more than a batch of alarms that must stay
    /// open, stored before the ones to close, keeps neither listener from
    /// reaching its own. The failover listener closes its recovery alarm
    /// alone, and this one every alarm of the deployments up to the
    /// succeeded one.
    #[tokio::test]
    async fn alarms_a_success_must_leave_open_never_hide_those_it_closes() {
        use sea_orm::Set;

        let Some(test_db) = database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment, older) = failed_deployment_in(&db).await;
        let newer = current_deployment(&db, &environment, "shop-newer-failed", "failed").await;
        let now = chrono::Utc::now();
        let alarm = |deployment_id: i32, metadata: serde_json::Value| alarms::ActiveModel {
            project_id: Set(Some(project.id)),
            environment_id: Set(Some(environment.id)),
            deployment_id: Set(Some(deployment_id)),
            alarm_type: Set(AlarmType::DeploymentFailed.as_str().to_string()),
            severity: Set("warning".to_string()),
            status: Set("firing".to_string()),
            title: Set("failed".to_string()),
            metadata: Set(Some(metadata)),
            fired_at: Set(now),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let ordinary = serde_json::json!({ "failure_kind": "deployment", (SILENT_KEY): true });
        let recovery = serde_json::json!({ "trigger": "failover_recovery" });
        for (deployment_id, metadata, count) in [
            (newer.id, &ordinary, RESOLVE_BATCH + 1),
            (older.id, &recovery, 1),
            (older.id, &ordinary, RESOLVE_BATCH + 1),
        ] {
            alarms::Entity::insert_many((0..count).map(|_| alarm(deployment_id, metadata.clone())))
                .exec(db.as_ref())
                .await
                .expect("alarms");
        }
        // Open alarms: the newer deployment's, the recovery's and the older
        // deployment's.
        let open = || async {
            let alarms = alarms::Entity::find()
                .filter(alarms::Column::Status.eq("firing"))
                .all(db.as_ref())
                .await
                .expect("alarm query");
            let recovery = alarms
                .iter()
                .filter(|alarm| alarm.metadata.as_ref() == Some(&recovery))
                .count();
            let of_newer = alarms
                .iter()
                .filter(|alarm| alarm.deployment_id == Some(newer.id))
                .count();
            (of_newer, recovery, alarms.len() - of_newer - recovery)
        };
        let many = usize::try_from(RESOLVE_BATCH + 1).expect("a small batch");
        assert_eq!(open().await, (many, 1, many));

        let success = DeploymentSucceededJob {
            deployment_id: older.id,
            project_id: project.id,
            environment_id: environment.id,
            environment_name: environment.name.clone(),
            commit_sha: None,
            url: None,
            health_check_path: None,
        };
        super::super::FailoverRecoveryAlarms::new(
            db.clone(),
            Arc::new(AlarmService::new(
                db.clone(),
                Arc::new(RecordingNotifications::default()),
                Arc::new(RecordingQueue::default()),
            )),
        )
        .on_deployment_succeeded(&success)
        .await
        .expect("recovery alarm resolved");
        assert_eq!(open().await, (many, 0, many));

        let closed = listener(
            db.clone(),
            Arc::new(RecordingNotifications::default()),
            Arc::new(RecordingQueue::default()),
        )
        .on_deployment_succeeded(&success)
        .await
        .expect("failure alarms resolved");
        assert_eq!(closed, many);
        assert_eq!(open().await, (many, 0, 0));
    }

    /// The success of a newer deployment can be published, and handled,
    /// before an older deployment's failure: the failure then raises no
    /// alarm, which no later success would close.
    #[tokio::test]
    async fn a_failure_after_a_newer_deployment_succeeded_raises_no_alarm() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, Set};

        let Some(test_db) = database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment, failed) = failed_deployment_in(&db).await;
        let now = chrono::Utc::now();
        let newer = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("shop-newer".to_string()),
            state: Set("completed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("newer deployment");
        temps_entities::environments::Entity::update_many()
            .col_expr(
                temps_entities::environments::Column::CurrentDeploymentId,
                sea_orm::sea_query::Expr::value(newer.id),
            )
            .filter(temps_entities::environments::Column::Id.eq(environment.id))
            .exec(db.as_ref())
            .await
            .expect("current deployment");

        let notifications = Arc::new(RecordingNotifications::default());
        let outcome = listener(
            db.clone(),
            notifications.clone(),
            Arc::new(RecordingQueue::default()),
        )
        .on_deployment_failed(&DeploymentFailedJob {
            deployment_id: failed.id,
            project_id: project.id,
            environment_id: environment.id,
            environment_name: environment.name.clone(),
            error_message: Some(IMAGE_PULL_FAILURE.to_string()),
        })
        .await
        .expect("handled");
        assert_eq!(outcome, DeploymentFailureAlarmOutcome::Superseded);
        let raised = alarms::Entity::find()
            .filter(alarms::Column::DeploymentId.eq(failed.id))
            .all(db.as_ref())
            .await
            .expect("alarm query");
        assert!(raised.is_empty(), "{raised:?}");
        assert!(notifications.0.lock().expect("lock").is_empty());
    }

    /// Inserts a deployment of `environment` in `state` and makes it the
    /// environment's current one.
    async fn current_deployment(
        db: &Arc<DatabaseConnection>,
        environment: &temps_entities::environments::Model,
        slug: &str,
        state: &str,
    ) -> deployments::Model {
        use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, Set};

        let now = chrono::Utc::now();
        let newer = deployments::ActiveModel {
            project_id: Set(environment.project_id),
            environment_id: Set(environment.id),
            slug: Set(slug.to_string()),
            state: Set(state.to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("newer deployment");
        temps_entities::environments::Entity::update_many()
            .col_expr(
                temps_entities::environments::Column::CurrentDeploymentId,
                sea_orm::sea_query::Expr::value(newer.id),
            )
            .filter(temps_entities::environments::Column::Id.eq(environment.id))
            .exec(db.as_ref())
            .await
            .expect("current deployment");
        newer
    }

    /// Promotion makes a newer deployment current while it still waits for
    /// the proxy to confirm its routes, and it can still fail and roll back
    /// then: an older failure handled in that window raises its alarm.
    #[tokio::test]
    async fn a_failure_while_a_newer_deployment_is_only_promoted_raises_its_alarm() {
        use sea_orm::{ColumnTrait, QueryFilter};

        let Some(test_db) = database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment, failed) = failed_deployment_in(&db).await;
        current_deployment(&db, &environment, "shop-promoted", "running").await;

        let notifications = Arc::new(RecordingNotifications::default());
        let outcome = listener(
            db.clone(),
            notifications.clone(),
            Arc::new(RecordingQueue::default()),
        )
        .on_deployment_failed(&DeploymentFailedJob {
            deployment_id: failed.id,
            project_id: project.id,
            environment_id: environment.id,
            environment_name: environment.name.clone(),
            error_message: Some(IMAGE_PULL_FAILURE.to_string()),
        })
        .await
        .expect("handled");

        assert_eq!(outcome, DeploymentFailureAlarmOutcome::Raised);
        let raised = alarms::Entity::find()
            .filter(alarms::Column::DeploymentId.eq(failed.id))
            .all(db.as_ref())
            .await
            .expect("alarm query");
        assert_eq!(raised.len(), 1, "{raised:?}");
        assert_eq!(notifications.0.lock().expect("lock").len(), 1);
    }

    /// A newer deployment succeeded, then a still newer one was promoted and
    /// waits for its routes: an older failure handled now is still
    /// superseded, since a rollback of the promoted one restores the
    /// succeeded one without publishing another success.
    #[tokio::test]
    async fn a_failure_after_a_newer_success_stays_superseded_while_another_is_promoted() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, Set};

        let Some(test_db) = database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment, failed) = failed_deployment_in(&db).await;
        let now = chrono::Utc::now();
        deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("shop-succeeded".to_string()),
            state: Set("completed".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("succeeded deployment");
        current_deployment(&db, &environment, "shop-promoted", "running").await;

        let notifications = Arc::new(RecordingNotifications::default());
        let outcome = listener(
            db.clone(),
            notifications.clone(),
            Arc::new(RecordingQueue::default()),
        )
        .on_deployment_failed(&DeploymentFailedJob {
            deployment_id: failed.id,
            project_id: project.id,
            environment_id: environment.id,
            environment_name: environment.name.clone(),
            error_message: Some(IMAGE_PULL_FAILURE.to_string()),
        })
        .await
        .expect("handled");

        assert_eq!(outcome, DeploymentFailureAlarmOutcome::Superseded);
        let raised = alarms::Entity::find()
            .filter(alarms::Column::DeploymentId.eq(failed.id))
            .all(db.as_ref())
            .await
            .expect("alarm query");
        assert!(raised.is_empty(), "{raised:?}");
        assert!(notifications.0.lock().expect("lock").is_empty());
    }

    /// A success closes the alarms of its own and older deployments' failures,
    /// not that of a newer deployment that failed after it: the environment
    /// still runs the succeeded deployment, and the newer one needs fixing.
    #[tokio::test]
    async fn a_success_leaves_a_newer_deployments_failure_open() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, Set};

        let Some(test_db) = database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment, older) = failed_deployment_in(&db).await;
        let now = chrono::Utc::now();
        let insert = |slug: &'static str, state: &'static str| {
            deployments::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(environment.id),
                slug: Set(slug.to_string()),
                state: Set(state.to_string()),
                metadata: Set(Some(deployments::DeploymentMetadata::default())),
                cancelled_reason: Set(Some(IMAGE_PULL_FAILURE.to_string())),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db.as_ref())
        };
        // Still deploying while the failures are handled; it completes
        // before its success is published.
        let succeeded = insert("shop-succeeded", "running")
            .await
            .expect("succeeded deployment");
        let newer = insert("shop-newer-failed", "failed")
            .await
            .expect("newer failed deployment");
        assert!(older.id < succeeded.id && succeeded.id < newer.id);
        let listener = listener(
            db.clone(),
            Arc::new(RecordingNotifications::default()),
            Arc::new(RecordingQueue::default()),
        );
        for failed in [&older, &newer] {
            listener
                .on_job(&Job::DeploymentFailed(DeploymentFailedJob {
                    deployment_id: failed.id,
                    project_id: project.id,
                    environment_id: environment.id,
                    environment_name: environment.name.clone(),
                    error_message: Some(IMAGE_PULL_FAILURE.to_string()),
                }))
                .await;
        }
        deployments::ActiveModel {
            id: Set(succeeded.id),
            state: Set("completed".to_string()),
            ..Default::default()
        }
        .update(db.as_ref())
        .await
        .expect("complete the succeeded deployment");

        listener
            .on_job(&Job::DeploymentSucceeded(DeploymentSucceededJob {
                deployment_id: succeeded.id,
                project_id: project.id,
                environment_id: environment.id,
                environment_name: environment.name.clone(),
                commit_sha: None,
                url: None,
                health_check_path: None,
            }))
            .await;

        let statuses: Vec<(Option<i32>, String)> = alarms::Entity::find()
            .filter(alarms::Column::EnvironmentId.eq(environment.id))
            .all(db.as_ref())
            .await
            .expect("alarm query")
            .into_iter()
            .map(|alarm| (alarm.deployment_id, alarm.status))
            .collect();
        assert!(
            statuses.contains(&(Some(older.id), "resolved".to_string())),
            "{statuses:?}"
        );
        assert!(
            statuses.contains(&(Some(newer.id), "firing".to_string())),
            "the newer deployment's failure stays open: {statuses:?}"
        );
    }

    /// A success closes the alarms this listener raised, not a failover
    /// recovery's: that alarm belongs to the failover listener, and the
    /// recovery may have failed after this success.
    #[tokio::test]
    async fn a_success_leaves_a_failover_recovery_alarm_to_its_own_listener() {
        use sea_orm::{ColumnTrait, QueryFilter};

        let Some(test_db) = database_or_skip().await else {
            return;
        };
        let db = test_db.connection_arc();
        let (project, environment, failed) = failed_deployment_in(&db).await;
        let listener = listener(
            db.clone(),
            Arc::new(RecordingNotifications::default()),
            Arc::new(RecordingQueue::default()),
        );
        listener
            .on_job(&Job::DeploymentFailed(DeploymentFailedJob {
                deployment_id: failed.id,
                project_id: project.id,
                environment_id: environment.id,
                environment_name: environment.name.clone(),
                error_message: Some(IMAGE_PULL_FAILURE.to_string()),
            }))
            .await;
        // The failover listener's alarm about a recovery of the environment.
        AlarmService::new(
            db.clone(),
            Arc::new(RecordingNotifications::default()),
            Arc::new(RecordingQueue::default()),
        )
        .fire_alarm(FireAlarmRequest {
            project_id: Some(project.id),
            environment_id: Some(environment.id),
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::DeploymentFailed,
            severity: AlarmSeverity::Critical,
            title: "Failover recovery of shop/production failed".to_string(),
            message: "The recovery deployment failed.".to_string(),
            metadata: Some(serde_json::json!({ "trigger": "failover_recovery" })),
        })
        .await
        .expect("failover alarm");

        listener
            .on_job(&Job::DeploymentSucceeded(DeploymentSucceededJob {
                deployment_id: failed.id + 1,
                project_id: project.id,
                environment_id: environment.id,
                environment_name: environment.name.clone(),
                commit_sha: None,
                url: None,
                health_check_path: None,
            }))
            .await;

        let statuses: Vec<(Option<i32>, String)> = alarms::Entity::find()
            .filter(alarms::Column::EnvironmentId.eq(environment.id))
            .all(db.as_ref())
            .await
            .expect("alarm query")
            .into_iter()
            .map(|alarm| (alarm.deployment_id, alarm.status))
            .collect();
        assert!(
            statuses.contains(&(Some(failed.id), "resolved".to_string())),
            "{statuses:?}"
        );
        assert!(
            statuses.contains(&(None, "firing".to_string())),
            "the failover alarm stays open: {statuses:?}"
        );
    }
}
