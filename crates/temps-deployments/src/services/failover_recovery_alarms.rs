// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An alarm for every failover recovery redeploy that fails.
//!
//! Node failover (and the replica restore after a node comes back) queues a
//! recovery redeploy and moves on; the deployment then runs like any other.
//! When it failed, nothing told the operator: the failover alarm had already
//! said the environment was being redeployed, and the environment stayed down.
//!
//! This listens for `DeploymentFailed` events, and for a deployment whose
//! trigger is `failover_recovery` raises a critical `DeploymentFailed` alarm
//! naming the environment, the deployment it replaced and why it failed. A
//! later successful deployment of the environment closes it. The same
//! success closes the environment's node failover alarms ("can't fail
//! over", "below its replica count") only when it restored the replica
//! count: the environment serves that deployment, with at least as many
//! running replicas as it was deployed with. Anything else leaves them for
//! the next deployment or for an operator to resolve.
//!
//! The alarms [`super::DeploymentFailureAlarms`] raised for the environment's
//! other failed deployments are left to that listener, which closes only those
//! of deployments no newer than the one that succeeded.
//!
//! Event-driven on purpose: a periodic scan for failed recoveries would read
//! the deployments table every tick with no index to bound it. One lookup per
//! failed deployment is O(changes). Database failures are retried a few times
//! with backoff; an event missed while the listener lags is logged, and the
//! deployment itself still shows as failed.

use std::sync::Arc;

use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, DbErr, EntityTrait, PaginatorTrait, QueryFilter,
};
use temps_core::retry::RetryConfig;
use temps_core::{DeploymentFailedJob, DeploymentSucceededJob, Job, JobQueue, QueueError};
use temps_entities::{deployment_containers, deployments, environments, projects};
use temps_monitoring::alarm_service::{
    AlarmError, AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest,
};
use tracing::{debug, error, info, warn};

use super::deployment_failure_alarms::{
    newer_successful_deployment, next_open_alarms, not_raised_by_failure_alarms, RESOLVE_BATCH,
};
use super::failure_classifier::describe_failure;

/// `context_vars.trigger` of a deployment queued by failover recovery.
const FAILOVER_RECOVERY_TRIGGER: &str = "failover_recovery";

/// Attempts per event: a database blip must not lose an alarm, and a
/// database that stays down must not hold up the events behind it for long
/// (at most about 7 s with the default backoff).
const MAX_ATTEMPTS: u32 = 4;

#[derive(Debug, thiserror::Error)]
pub enum FailoverRecoveryAlarmError {
    #[error("Failed to load {what} for deployment {deployment_id}: {source}")]
    Database {
        deployment_id: i32,
        what: &'static str,
        #[source]
        source: DbErr,
    },

    #[error(
        "Failed to raise the alarm for failed failover recovery deployment {deployment_id}: \
         {source}"
    )]
    Fire {
        deployment_id: i32,
        #[source]
        source: AlarmError,
    },

    #[error(
        "Failed to close the failover alarms of environment {environment_id} (project \
         {project_id}) after deployment {deployment_id} succeeded: {source}"
    )]
    Resolve {
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
        #[source]
        source: AlarmError,
    },
}

impl FailoverRecoveryAlarmError {
    /// Whether trying again may succeed: a database or alarm-store failure.
    /// Every variant is one today; an alarm error that is not about storage
    /// (validation, a missing alarm) is not.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Database { .. } => true,
            Self::Fire { source, .. } | Self::Resolve { source, .. } => {
                matches!(source, AlarmError::Database { .. })
            }
        }
    }
}

/// Raises an alarm for failed failover recovery deployments; see the module
/// documentation.
pub struct FailoverRecoveryAlarms {
    db: Arc<DatabaseConnection>,
    alarm_service: Arc<AlarmService>,
    retry: RetryConfig,
}

/// The deployment a failover recovery replaced, when `deployment` is one.
pub(crate) fn recovery_of(deployment: &deployments::Model) -> Option<Option<i64>> {
    let context = deployment.context_vars.as_ref()?;
    if context.get("trigger").and_then(serde_json::Value::as_str) != Some(FAILOVER_RECOVERY_TRIGGER)
    {
        return None;
    }
    Some(
        context
            .get("recovery_of_deployment_id")
            .and_then(serde_json::Value::as_i64),
    )
}

/// The alarm for a failed recovery deployment. It names the classified
/// cause and its fix, never the raw reason: that can hold container output
/// or a probed URL, and credentials in them.
pub(crate) fn failed_recovery_alarm(
    deployment: &deployments::Model,
    replaced_deployment_id: Option<i64>,
    project_slug: &str,
    environment_name: &str,
    event_reason: Option<&str>,
) -> FireAlarmRequest {
    let label = format!("{project_slug}/{environment_name}");
    let reason = deployment
        .cancelled_reason
        .as_deref()
        .or(event_reason)
        .filter(|reason| !reason.trim().is_empty());
    let cause = match describe_failure(reason, Some(deployment.project_id)) {
        Some(failure) => format!(
            ": {}. {}",
            failure.title.trim_end_matches('.'),
            failure.remediation
        ),
        None => "; no reason was recorded.".to_string(),
    };
    let replaced = replaced_deployment_id
        .map(|id| format!(" to replace deployment {id}"))
        .unwrap_or_default();
    FireAlarmRequest {
        project_id: Some(deployment.project_id),
        environment_id: Some(deployment.environment_id),
        deployment_id: Some(deployment.id),
        container_id: None,
        service_id: None,
        alarm_type: AlarmType::DeploymentFailed,
        severity: AlarmSeverity::Critical,
        title: format!("Failover recovery of {label} failed"),
        message: format!(
            "A node went offline and Temps redeployed {label}{replaced}, but the recovery \
             deployment {id} failed{cause} Nothing retries it: {label} may have no running \
             replica until it is redeployed. Read the full error in the deployment's logs at \
             /projects/{project_slug}/deployments/{id}, fix the cause (for example a placement \
             that only allows offline nodes), then redeploy.",
            id = deployment.id,
        ),
        metadata: Some(serde_json::json!({
            "trigger": FAILOVER_RECOVERY_TRIGGER,
            "recovery_of_deployment_id": replaced_deployment_id,
            "deployment_path": format!("/projects/{project_slug}/deployments/{}", deployment.id),
        })),
    }
}

impl FailoverRecoveryAlarms {
    pub fn new(db: Arc<DatabaseConnection>, alarm_service: Arc<AlarmService>) -> Self {
        Self {
            db,
            alarm_service,
            retry: RetryConfig::new(MAX_ATTEMPTS),
        }
    }

    /// [`Self::on_deployment_failed`], retrying transient failures.
    pub async fn on_deployment_failed_retrying(
        &self,
        event: &DeploymentFailedJob,
    ) -> Result<bool, FailoverRecoveryAlarmError> {
        self.retry
            .retry_if(
                || self.on_deployment_failed(event),
                FailoverRecoveryAlarmError::is_transient,
            )
            .await
    }

    /// [`Self::on_deployment_succeeded`], retrying transient failures.
    pub async fn on_deployment_succeeded_retrying(
        &self,
        event: &DeploymentSucceededJob,
    ) -> Result<(), FailoverRecoveryAlarmError> {
        self.retry
            .retry_if(
                || self.on_deployment_succeeded(event),
                FailoverRecoveryAlarmError::is_transient,
            )
            .await
    }

    /// Listen for deployment outcomes for as long as the process runs.
    pub fn spawn(self: Arc<Self>, queue: Arc<dyn JobQueue>) -> tokio::task::JoinHandle<()> {
        let mut receiver = queue.subscribe();
        tokio::spawn(async move {
            debug!("Failover recovery alarms are listening for deployment outcomes");
            loop {
                match receiver.recv().await {
                    Ok(Job::DeploymentFailed(event)) => {
                        if let Err(e) = self.on_deployment_failed_retrying(&event).await {
                            error!(
                                deployment_id = event.deployment_id,
                                project_id = event.project_id,
                                environment_id = event.environment_id,
                                "{e}"
                            );
                        }
                    }
                    Ok(Job::DeploymentSucceeded(event)) => {
                        if let Err(e) = self.on_deployment_succeeded_retrying(&event).await {
                            warn!(deployment_id = event.deployment_id, "{e}");
                        }
                    }
                    Ok(_) => {}
                    Err(QueueError::ChannelClosed) => {
                        info!("Job queue closed; failover recovery alarms stopped listening");
                        return;
                    }
                    Err(e) => {
                        // Lagging behind the queue loses events; say so, the
                        // failed deployment itself is still recorded.
                        warn!(
                            "Failover recovery alarms could not read a deployment event; a \
                             failed recovery in it raises no alarm: {e}"
                        );
                    }
                }
            }
        })
    }

    /// Raise the alarm when `event` is about a failover recovery deployment,
    /// unless a newer deployment of its environment already succeeded: a
    /// rejected recovery announces its failure only after its own cleanup,
    /// which can be after the redeploy that fixed the environment succeeded
    /// and closed the alarms open then. An alarm raised after that would say
    /// the environment may have no running replica while it runs, and no
    /// later success would be due to close it. Returns whether it raised one.
    pub async fn on_deployment_failed(
        &self,
        event: &DeploymentFailedJob,
    ) -> Result<bool, FailoverRecoveryAlarmError> {
        let deployment_id = event.deployment_id;
        let database = |what| {
            move |source| FailoverRecoveryAlarmError::Database {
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
            return Ok(false);
        };
        let Some(replaced) = recovery_of(&deployment) else {
            return Ok(false);
        };
        // Read when the alarm is about to be raised, not when the failure
        // was recorded: what matters is what the environment runs now.
        let newer = newer_successful_deployment(self.db.as_ref(), &deployment)
            .await
            .map_err(database("a newer successful deployment of the environment"))?;
        if let Some(newer) = newer {
            info!(
                deployment_id,
                environment_id = deployment.environment_id,
                newer_deployment_id = newer.id,
                "Failover recovery deployment failed after a newer deployment of the \
                 environment succeeded; no alarm raised"
            );
            return Ok(false);
        }
        let project_slug = projects::Entity::find_by_id(deployment.project_id)
            .one(self.db.as_ref())
            .await
            .map_err(database("the project"))?
            .map(|project| project.slug)
            .unwrap_or_else(|| format!("project-{}", deployment.project_id));

        let request = failed_recovery_alarm(
            &deployment,
            replaced,
            &project_slug,
            &event.environment_name,
            event.error_message.as_deref(),
        );
        self.alarm_service
            .fire_alarm(request)
            .await
            .map_err(|source| FailoverRecoveryAlarmError::Fire {
                deployment_id,
                source,
            })?;
        warn!(
            deployment_id,
            project_id = deployment.project_id,
            environment_id = deployment.environment_id,
            recovery_of_deployment_id = ?replaced,
            "Failover recovery deployment failed; alarm raised"
        );
        Ok(true)
    }

    /// The open failed-recovery alarms of the environment `event` names:
    /// its `DeploymentFailed` alarms that [`super::DeploymentFailureAlarms`]
    /// did not raise. That listener closes its own, only up to the
    /// deployment that succeeded; this one handles the events on its own
    /// schedule, and could otherwise close a newer deployment's failure with
    /// an older success. Returns how many it closed.
    async fn resolve_recovery_alarms(
        &self,
        event: &DeploymentSucceededJob,
    ) -> Result<usize, AlarmError> {
        let mut closed = 0;
        let mut after_id = 0;
        loop {
            let owned = Condition::all().add(not_raised_by_failure_alarms());
            let open = next_open_alarms(self.db.as_ref(), event, owned, after_id).await?;
            let Some(last) = open.last() else { break };
            after_id = last.id;
            let last_batch = (open.len() as u64) < RESOLVE_BATCH;
            closed += self
                .alarm_service
                .resolve_open_alarms(open, AlarmType::DeploymentFailed)
                .await?
                .len();
            if last_batch {
                break;
            }
        }
        Ok(closed)
    }

    /// Whether the environment of `event` serves its deployment with at
    /// least as many running replicas as it was deployed with: what a
    /// successful deployment must show to close the environment's node
    /// failover alarms. A deployment the environment no longer serves (a
    /// rollback or another deployment replaced it before this event was
    /// read) proves nothing about the replica count now.
    async fn replica_count_restored(
        &self,
        event: &DeploymentSucceededJob,
    ) -> Result<bool, FailoverRecoveryAlarmError> {
        let deployment_id = event.deployment_id;
        let database = |what| {
            move |source| FailoverRecoveryAlarmError::Database {
                deployment_id,
                what,
                source,
            }
        };
        let serving = environments::Entity::find_by_id(event.environment_id)
            .one(self.db.as_ref())
            .await
            .map_err(database("the environment"))?
            .and_then(|environment| environment.current_deployment_id);
        if serving != Some(deployment_id) {
            return Ok(false);
        }
        let Some(deployment) = deployments::Entity::find_by_id(deployment_id)
            .one(self.db.as_ref())
            .await
            .map_err(database("the deployment"))?
        else {
            return Ok(false);
        };
        let wanted = deployment
            .deployment_config
            .as_ref()
            .map_or(1, |config| config.replicas)
            .max(1);
        let running = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .filter(
                Condition::any()
                    .add(deployment_containers::Column::Status.eq("running"))
                    .add(deployment_containers::Column::Status.is_null()),
            )
            .count(self.db.as_ref())
            .await
            .map_err(database("the running replicas"))?;
        Ok(running >= u64::from(wanted.unsigned_abs()))
    }

    /// A successful deployment ends the environment's failed-recovery alarm:
    /// it runs again. Its node failover alarms close only when the
    /// deployment also restored the replica count
    /// ([`Self::replica_count_restored`]).
    pub async fn on_deployment_succeeded(
        &self,
        event: &DeploymentSucceededJob,
    ) -> Result<(), FailoverRecoveryAlarmError> {
        let mut alarm_types = vec![AlarmType::DeploymentFailed];
        if self.replica_count_restored(event).await? {
            alarm_types.push(AlarmType::NodeFailover);
        } else {
            info!(
                project_id = event.project_id,
                environment_id = event.environment_id,
                deployment_id = event.deployment_id,
                "Deployment succeeded, but the environment does not serve it with its full \
                 replica count; its node failover alarms stay open"
            );
        }
        for alarm_type in alarm_types {
            let closed = match alarm_type {
                AlarmType::DeploymentFailed => self.resolve_recovery_alarms(event).await,
                _ => self
                    .alarm_service
                    .resolve_environment_alarms(event.project_id, event.environment_id, alarm_type)
                    .await
                    .map(|closed| closed.len()),
            }
            .map_err(|source| FailoverRecoveryAlarmError::Resolve {
                project_id: event.project_id,
                environment_id: event.environment_id,
                deployment_id: event.deployment_id,
                source,
            })?;
            if closed > 0 {
                info!(
                    project_id = event.project_id,
                    environment_id = event.environment_id,
                    deployment_id = event.deployment_id,
                    alarm_type = alarm_type.as_str(),
                    closed,
                    "Environment deployed successfully; closed its failover alarms"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Mutex;
    use temps_entities::alarms;

    struct NoNotifications;

    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for NoNotifications {
        async fn send_notification(
            &self,
            _notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn send_email(
            &self,
            _message: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(false)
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

    fn deployment(id: i32, context: Option<serde_json::Value>) -> deployments::Model {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "project_id": 3,
            "environment_id": 7,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "slug": format!("shop-{id}"),
            "state": "failed",
            "context_vars": context,
            "cancelled_reason": "No node can run this deployment: node 'worker-2' is listed in \
                                 target_nodes but is offline",
            "docker_socket_mounted": false,
        }))
        .expect("deployment fixture matches the entity")
    }

    fn project() -> projects::Model {
        let mut project = crate::jobs::temps_yaml::test_support::uploaded_source_project(3);
        project.slug = "shop".to_string();
        project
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
            severity: "critical".to_string(),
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

    /// Runs `on_deployment_failed` against `mock` and returns whether it was
    /// a recovery, the SQL it ran and the jobs it queued.
    async fn failed(mock: MockDatabase, deployment_id: i32) -> (bool, String, Vec<Job>) {
        let db = Arc::new(mock.into_connection());
        let queue = Arc::new(RecordingQueue::default());
        let alarms = Arc::new(AlarmService::new(
            db.clone(),
            Arc::new(NoNotifications),
            queue.clone(),
        ));
        let listener = FailoverRecoveryAlarms::new(db.clone(), alarms);
        let recovery = listener
            .on_deployment_failed(&failed_event(deployment_id))
            .await
            .expect("handled");
        drop(listener);
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log();
        let jobs = std::mem::take(&mut *queue.0.lock().expect("queue lock"));
        (recovery, format!("{log:?}"), jobs)
    }

    #[tokio::test]
    async fn a_failed_recovery_redeploy_raises_an_alarm_naming_why() {
        let context = serde_json::json!({
            "trigger": "failover_recovery",
            "source": "docker_image",
            "recovery_of_deployment_id": 41,
        });
        let (recovery, sql, jobs) = failed(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![deployment(42, Some(context))]])
                // No newer deployment of the environment succeeded.
                .append_query_results([Vec::<deployments::Model>::new()])
                .append_query_results([vec![project()]])
                // Cooldown: no recent alarm.
                .append_query_results([Vec::<alarms::Model>::new()])
                .append_query_results([vec![inserted_alarm(5)]]),
            42,
        )
        .await;
        assert!(recovery);
        assert!(sql.contains("INSERT INTO"), "{sql}");
        assert!(sql.contains("deployment_failed"), "{sql}");
        assert!(
            sql.contains("Failover recovery of shop/production failed"),
            "{sql}"
        );
        assert!(sql.contains("to replace deployment 41"), "{sql}");
        let failure = describe_failure(deployment(42, None).cancelled_reason.as_deref(), Some(3))
            .expect("classified");
        assert!(sql.contains(&failure.title), "the classified cause: {sql}");
        assert!(
            !sql.contains("worker-2"),
            "the raw reason stays in the logs: {sql}"
        );
        assert!(
            jobs.iter().any(|job| matches!(job, Job::AlarmFired(_))),
            "the alarm reaches notifications and webhooks"
        );
    }

    /// A rejected recovery announces its failure after its cleanup; by then
    /// the redeploy that fixed the environment may have succeeded, and its
    /// success closed the alarms open at the time. The late failure must not
    /// open a critical alarm nothing would close. A replacement an operator
    /// has paused since still proves the environment recovered.
    #[tokio::test]
    async fn a_failed_recovery_announced_after_a_newer_success_raises_nothing() {
        for newer_state in ["completed", "deployed", "paused"] {
            let context = serde_json::json!({
                "trigger": "failover_recovery",
                "recovery_of_deployment_id": 41,
            });
            let mut newer = deployment(43, Some(serde_json::json!({ "trigger": "manual" })));
            newer.state = newer_state.to_string();
            newer.cancelled_reason = None;
            let (raised, sql, jobs) = failed(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![deployment(42, Some(context))]])
                    .append_query_results([vec![newer]]),
                42,
            )
            .await;
            assert!(!raised, "a newer {newer_state} deployment");
            assert!(!sql.contains("INSERT INTO"), "{newer_state}: {sql}");
            assert!(jobs.is_empty(), "{newer_state}: nothing is announced");
            // The guard asks about this environment's newer deployments that
            // ended well, and nothing else.
            assert!(
                sql.contains(r#"\"deployments\".\"environment_id\" = "#),
                "{sql}"
            );
            assert!(sql.contains(r#"\"deployments\".\"id\" > "#), "{sql}");
            assert!(sql.contains(r#"\"deployments\".\"state\" IN "#), "{sql}");
        }
    }

    #[tokio::test]
    async fn an_ordinary_failed_deployment_raises_nothing() {
        let (recovery, sql, jobs) = failed(
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![deployment(
                42,
                Some(serde_json::json!({ "trigger": "git_push" })),
            )]]),
            42,
        )
        .await;
        assert!(!recovery);
        assert!(!sql.contains("alarms"), "{sql}");
        assert!(jobs.is_empty());
    }

    #[tokio::test]
    async fn a_deployment_that_is_gone_raises_nothing() {
        let (recovery, _, jobs) = failed(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<deployments::Model>::new()]),
            42,
        )
        .await;
        assert!(!recovery);
        assert!(jobs.is_empty());
    }

    #[tokio::test]
    async fn a_database_error_names_the_deployment() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("connection lost".into())])
                .into_connection(),
        );
        let alarms = Arc::new(AlarmService::new(
            db.clone(),
            Arc::new(NoNotifications),
            Arc::new(RecordingQueue::default()),
        ));
        let error = FailoverRecoveryAlarms::new(db, alarms)
            .on_deployment_failed(&failed_event(42))
            .await
            .expect_err("a database error is returned");
        let message = error.to_string();
        assert!(message.contains("deployment 42"), "{message}");
        assert!(message.contains("connection lost"), "{message}");
    }

    #[tokio::test]
    async fn a_database_blip_is_retried_and_the_alarm_still_raised() {
        let context = serde_json::json!({ "trigger": "failover_recovery" });
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("connection reset".into())])
                .append_query_results([vec![deployment(42, Some(context))]])
                .append_query_results([Vec::<deployments::Model>::new()])
                .append_query_results([vec![project()]])
                .append_query_results([Vec::<alarms::Model>::new()])
                .append_query_results([vec![inserted_alarm(5)]])
                .into_connection(),
        );
        let alarms = Arc::new(AlarmService::new(
            db.clone(),
            Arc::new(NoNotifications),
            Arc::new(RecordingQueue::default()),
        ));
        let mut listener = FailoverRecoveryAlarms::new(db, alarms);
        listener.retry = RetryConfig::new(MAX_ATTEMPTS)
            .with_base_delay(std::time::Duration::from_millis(1))
            .with_max_delay(std::time::Duration::from_millis(1));
        assert!(listener
            .on_deployment_failed_retrying(&failed_event(42))
            .await
            .expect("the second attempt succeeds"));
    }

    #[test]
    fn only_storage_failures_are_retried() {
        let database = FailoverRecoveryAlarmError::Database {
            deployment_id: 1,
            what: "the deployment",
            source: DbErr::Custom("gone".into()),
        };
        assert!(database.is_transient());
        let fire = |source| FailoverRecoveryAlarmError::Fire {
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
    fn the_alarm_falls_back_to_the_event_reason_and_never_quotes_it() {
        let mut failed = deployment(42, None);
        failed.cancelled_reason = None;
        let event_reason = "Required job 'pull_external_image' failed: Failed to pull image \
                            registry.example.test/team/app:missing: manifest unknown";
        let alarm = failed_recovery_alarm(&failed, None, "shop", "production", Some(event_reason));
        let failure = describe_failure(Some(event_reason), Some(3)).expect("classified");
        assert!(alarm.message.contains(&failure.title), "{}", alarm.message);
        assert!(
            !alarm.message.contains("manifest unknown"),
            "{}",
            alarm.message
        );
        assert!(!alarm.message.contains("to replace deployment"));

        let alarm = failed_recovery_alarm(&failed, None, "shop", "production", Some("  "));
        assert!(
            alarm.message.contains("no reason was recorded"),
            "{}",
            alarm.message
        );
        assert_eq!(alarm.deployment_id, Some(42));
        assert_eq!(alarm.environment_id, Some(7));
    }

    /// Container output or a probed URL in the failure reason can carry a
    /// credential the masking does not know; the critical notification
    /// never quotes the reason.
    #[test]
    fn a_credential_in_the_failure_reason_never_reaches_the_recovery_alarm() {
        let secret = "s3cr3t-T0ken-value";
        for reason in [
            format!(
                "Required job 'deploy_compose' failed: service web is not ready: container \
                 exited (1); last output:\n{secret}\nlistening failed"
            ),
            format!(
                "Required job 'deploy_container' failed: health check timed out probing \
                 /ready?token={secret}"
            ),
        ] {
            let mut failed = deployment(42, None);
            failed.cancelled_reason = Some(reason.clone());
            let alarm =
                failed_recovery_alarm(&failed, Some(41), "shop", "production", Some(&reason));
            let metadata = alarm.metadata.expect("metadata").to_string();
            for text in [&alarm.title, &alarm.message, &metadata] {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }

    #[test]
    fn only_the_failover_recovery_trigger_counts() {
        assert_eq!(recovery_of(&deployment(1, None)), None);
        assert_eq!(
            recovery_of(&deployment(
                1,
                Some(serde_json::json!({ "trigger": "node_drain" }))
            )),
            None
        );
        assert_eq!(
            recovery_of(&deployment(
                1,
                Some(serde_json::json!({ "trigger": "failover_recovery" }))
            )),
            Some(None),
            "a source-bundle recovery may carry no source id"
        );
    }

    /// Open recovery alarms are read a batch at a time, without the other
    /// listener's alarms: this listener may handle an older success after a
    /// newer deployment's failure. A batch someone else closed meanwhile
    /// does not stop or repeat the walk.
    #[tokio::test]
    async fn a_success_reads_only_recovery_alarms_and_in_batches() {
        let batch = i32::try_from(RESOLVE_BATCH).expect("a small batch");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // The environment: gone, so it serves nothing.
                .append_query_results([Vec::<temps_entities::environments::Model>::new()])
                .append_query_results([(1001..=1000 + batch)
                    .map(inserted_alarm)
                    .collect::<Vec<_>>()])
                // None of the first batch was still open when it was closed.
                .append_query_results([Vec::<alarms::Model>::new()])
                .append_query_results([vec![inserted_alarm(1001 + batch)]])
                .append_query_results([vec![std::collections::BTreeMap::from([(
                    "id",
                    sea_orm::Value::from(1001 + batch),
                )])]])
                // The resolved notification's project and environment
                // lookups.
                .append_query_results([Vec::<alarms::Model>::new()])
                .append_query_results([Vec::<alarms::Model>::new()])
                .into_connection(),
        );
        let queue = Arc::new(RecordingQueue::default());
        let alarms = Arc::new(AlarmService::new(
            db.clone(),
            Arc::new(NoNotifications),
            queue.clone(),
        ));
        FailoverRecoveryAlarms::new(db.clone(), alarms)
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
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert_eq!(
            sql.matches("metadata->>'failure_kind' IS NULL").count(),
            2,
            "{sql}"
        );
        assert!(
            sql.contains(&format!("Int(Some({}))", 1000 + batch)),
            "the second batch starts after the first one's last alarm: {sql}"
        );
        assert!(
            sql.contains(&format!("WHERE id IN ({})", 1001 + batch)),
            "{sql}"
        );
        assert_eq!(queue.0.lock().expect("queue lock").len(), 1);
    }

    /// The success of a deployment the environment does not serve (here no
    /// longer exists) closes its failed-recovery alarm, but not its node
    /// failover alarms: it says nothing about the replica count. What closes
    /// those is tested against Postgres in the node health check's
    /// `capacity_alarm_lifecycle`.
    #[tokio::test]
    async fn a_successful_deployment_closes_the_failed_recovery_alarm() {
        let mut open = inserted_alarm(5);
        open.status = "firing".to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // The environment: gone, so it serves nothing.
                .append_query_results([Vec::<temps_entities::environments::Model>::new()])
                .append_query_results([vec![open]])
                .append_query_results([vec![std::collections::BTreeMap::from([(
                    "id",
                    sea_orm::Value::from(5),
                )])]])
                // The resolved notification's project and environment
                // lookups.
                .append_query_results([Vec::<alarms::Model>::new()])
                .append_query_results([Vec::<alarms::Model>::new()])
                .into_connection(),
        );
        let queue = Arc::new(RecordingQueue::default());
        let alarms = Arc::new(AlarmService::new(
            db.clone(),
            Arc::new(NoNotifications),
            queue.clone(),
        ));
        FailoverRecoveryAlarms::new(db.clone(), alarms)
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
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert!(sql.contains("deployment_failed"), "{sql}");
        assert!(!sql.contains("node_failover"), "{sql}");
        assert!(sql.contains("WHERE id IN (5)"), "{sql}");
        assert!(queue
            .0
            .lock()
            .expect("queue lock")
            .iter()
            .any(|job| matches!(job, Job::AlarmResolved(_))));
    }
}
