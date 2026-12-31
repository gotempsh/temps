// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use sea_orm::{DatabaseBackend, MockDatabase};
use std::collections::BTreeMap;
use std::sync::Mutex;
use temps_core::notifications::{
    EmailMessage, NotificationData, NotificationError, NotificationService,
};
use temps_entities::{alarms, notification_preferences};
use temps_monitoring::alarm_service::STORED_SILENTLY_KEY;

/// Records every notification the alarm service sends and, next to it, the
/// kinds of provider it was to leave out.
#[derive(Default)]
struct RecordingNotifications(Mutex<Vec<NotificationData>>, Mutex<Vec<Vec<String>>>);

impl RecordingNotifications {
    /// The provider kinds each notification left out, in the order sent.
    fn left_out(&self) -> Vec<Vec<String>> {
        self.1.lock().expect("exclusions lock").clone()
    }
}

#[async_trait::async_trait]
impl NotificationService for RecordingNotifications {
    async fn send_notification(
        &self,
        notification: NotificationData,
    ) -> Result<(), NotificationError> {
        self.send_notification_excluding(notification, &[]).await
    }
    async fn send_notification_excluding(
        &self,
        notification: NotificationData,
        excluded_provider_kinds: &[&str],
    ) -> Result<(), NotificationError> {
        self.0
            .lock()
            .expect("notifications lock")
            .push(notification);
        self.1.lock().expect("exclusions lock").push(
            excluded_provider_kinds
                .iter()
                .map(|kind| kind.to_string())
                .collect(),
        );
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

fn stored_preferences(preferences: &NotificationPreferences) -> notification_preferences::Model {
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
    /// The provider kinds each notification left out.
    left_out: Vec<Vec<String>>,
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
    let left_out = notifications.left_out();
    let notifications = std::mem::take(&mut *notifications.0.lock().expect("lock"));
    Handled {
        outcome,
        sql: format!("{log:?}"),
        jobs,
        notifications,
        left_out,
    }
}

/// What the check that a failed deployment's environment still exists reads
/// for one that does: its name.
fn live_environment(name: &str) -> BTreeMap<&'static str, sea_orm::Value> {
    BTreeMap::from([("name", sea_orm::Value::from(name))])
}

/// The queries a raised alarm runs after the preferences: no newer completed
/// deployment, the environment (it still exists), the project, the cooldown
/// check, the insert, then the project and environment the notification
/// names.
fn raising(mock: MockDatabase) -> MockDatabase {
    mock.append_query_results([Vec::<deployments::Model>::new()])
        .append_query_results([vec![live_environment("production")]])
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
    let alarm = failed_deployment_alarm(&deployment(42, None, None), "shop", "production", None);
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

/// A Compose service that exits at startup has its log tail appended to
/// the failure. What the application printed there, the Compose build
/// diagnostic included, does not make it a build error: with "Build errors"
/// off and "Deployment failures" on, this failure must still alert.
#[test]
fn a_compose_log_tail_does_not_choose_the_build_preference() {
    for separator in ["\n", "\\n"] {
        let reason = format!(
            "Required job 'deploy_compose' failed: Compose deploy failed: Compose stack 'app' \
             did not become ready within 300s: service 'api' exited{separator}{separator}\
             Container logs for unhealthy/stopped services:{separator}{separator}--- app-api-1 \
             (service 'api', state=exited, health=n/a) ---{separator}entrypoint: docker compose \
             build failed: retry later"
        );
        let failure = describe_failure(Some(&reason), Some(3));
        assert_eq!(
            failure.as_ref().map(|failure| failure.stage),
            Some(DeploymentFailureStage::Runtime),
            "{reason}"
        );
        assert_eq!(
            FailureKind::of_failure(Some(&reason), failure.as_ref()),
            FailureKind::Deployment,
            "{reason}"
        );
    }
}

/// A failure event can outlive the failure: a cancellation that raced the
/// deploy error leaves the deployment cancelled. Nothing is left to fix,
/// and no later success would close the alarm.
#[tokio::test]
async fn a_failure_event_for_a_deployment_that_is_no_longer_failed_raises_nothing() {
    for state in ["cancelled", "running", "completed"] {
        let mut row = deployment(42, None, Some("Cancelled by user"));
        row.state = state.to_string();
        let handled = handle(
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![row]]),
            failed_event(42),
        )
        .await;
        assert_eq!(
            handled.outcome,
            DeploymentFailureAlarmOutcome::NotFailed,
            "{state}"
        );
        assert!(!handled.sql.contains("INSERT INTO"), "{}", handled.sql);
        assert!(handled.jobs.is_empty(), "{state}");
        assert!(handled.notifications.is_empty(), "{state}");
    }
}

/// The "Email notifications" and "Slack notifications" switches decide
/// whether the email and Slack providers get a failed deployment's
/// notification. Email is every provider that sends one: with the switch
/// off a Cloudflare Email route is left out like an SMTP one. Both are on
/// until the operator turns one off: a Slack provider set up and nothing
/// else touched gets the failure.
#[tokio::test]
async fn a_channel_that_is_turned_off_is_left_out_of_the_failure_notification() {
    let slack_off = NotificationPreferences {
        slack_enabled: false,
        ..Default::default()
    };
    let email_off = NotificationPreferences {
        email_enabled: false,
        ..Default::default()
    };
    let both_off = NotificationPreferences {
        email_enabled: false,
        slack_enabled: false,
        ..Default::default()
    };
    let cases: [(NotificationPreferences, &[&str]); 4] = [
        (NotificationPreferences::default(), &[]),
        (slack_off, &["slack"]),
        (email_off, &["email", "cloudflare"]),
        (both_off, &["email", "cloudflare", "slack"]),
    ];
    for (preferences, left_out) in cases {
        let handled = handle(
            raising(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![deployment(42, None, Some(BUILD_FAILURE))]])
                    .append_query_results([vec![stored_preferences(&preferences)]]),
            ),
            failed_event(42),
        )
        .await;
        assert_eq!(handled.outcome, DeploymentFailureAlarmOutcome::Raised);
        assert_eq!(handled.notifications.len(), 1, "{left_out:?}");
        assert_eq!(handled.left_out, [left_out], "the provider kinds left out");
    }
}

fn succeeded_event(deployment_id: i32) -> DeploymentSucceededJob {
    DeploymentSucceededJob {
        deployment_id,
        project_id: 3,
        environment_id: 7,
        environment_name: "production".to_string(),
        commit_sha: None,
        url: None,
        health_check_path: None,
    }
}

/// An open alarm of a failed build (`"build"`) or of another failure
/// (`"deployment"`), as this listener stores it when it notifies.
fn open_alarm(id: i32, kind: &str) -> alarms::Model {
    let mut alarm = inserted_alarm(id);
    alarm.title = format!("failure {id}");
    alarm.metadata = Some(serde_json::json!({ "failure_kind": kind }));
    alarm
}

/// Closes `open` with a success under `preferences` and returns the titles
/// of the recovery notifications sent, with the provider kinds each left
/// out.
async fn recoveries_under(
    preferences: &NotificationPreferences,
    open: Vec<alarms::Model>,
    announced: &[i32],
) -> Vec<(String, Vec<String>)> {
    let closed_rows = |ids: Vec<i32>| {
        ids.into_iter()
            .map(|id| BTreeMap::from([("id", sea_orm::Value::from(id))]))
            .collect::<Vec<_>>()
    };
    let quiet: Vec<i32> = open
        .iter()
        .map(|alarm| alarm.id)
        .filter(|id| !announced.contains(id))
        .collect();
    let total = open.len();
    let mut mock = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([open])
        .append_query_results([vec![stored_preferences(preferences)]]);
    if !announced.is_empty() {
        // The announced alarms close, then the project and environment
        // their recovery notifications name are read once.
        mock = mock
            .append_query_results([closed_rows(announced.to_vec())])
            .append_query_results([vec![project()]])
            .append_query_results([Vec::<temps_entities::environments::Model>::new()]);
    }
    if !quiet.is_empty() {
        mock = mock.append_query_results([closed_rows(quiet)]);
    }
    let notifications = Arc::new(RecordingNotifications::default());
    let listener = listener(
        Arc::new(mock.into_connection()),
        notifications.clone(),
        Arc::new(RecordingQueue::default()),
    );
    let closed = listener
        .on_deployment_succeeded(&succeeded_event(43))
        .await
        .expect("resolved");
    assert_eq!(closed, total, "every open alarm closes, announced or not");
    let titles: Vec<String> = notifications
        .0
        .lock()
        .expect("lock")
        .iter()
        .map(|notification| notification.title.clone())
        .collect();
    titles.into_iter().zip(notifications.left_out()).collect()
}

/// The recovery of an alarm that opened with a notification follows the
/// preferences as they are when it closes: raising the minimum severity
/// above warning, or turning its kind of failure off, after the failure
/// keeps the recovery off the notification channels too. The alarm still
/// closes.
#[tokio::test]
async fn a_recovery_follows_the_preferences_as_they_are_when_it_closes() {
    let open = || vec![open_alarm(11, "build"), open_alarm(12, "deployment")];
    let none_left_out = Vec::<String>::new();

    let unchanged = recoveries_under(&NotificationPreferences::default(), open(), &[11, 12]).await;
    assert_eq!(
        unchanged,
        [
            ("Resolved: failure 11".to_string(), none_left_out.clone()),
            ("Resolved: failure 12".to_string(), none_left_out.clone()),
        ]
    );

    let critical_only = NotificationPreferences {
        minimum_severity: "critical".to_string(),
        ..Default::default()
    };
    assert_eq!(recoveries_under(&critical_only, open(), &[]).await, []);

    let builds_off = NotificationPreferences {
        build_errors_enabled: false,
        ..Default::default()
    };
    assert_eq!(
        recoveries_under(&builds_off, open(), &[12]).await,
        [("Resolved: failure 12".to_string(), none_left_out)]
    );
}

/// A channel turned off when the alarm closes is left out of the recovery
/// notification, as it is of the failure's: with email off, the SMTP and
/// the Cloudflare Email providers alike.
#[tokio::test]
async fn a_channel_that_is_turned_off_is_left_out_of_the_recovery_notification() {
    let email_off = NotificationPreferences {
        email_enabled: false,
        ..Default::default()
    };
    assert_eq!(
        recoveries_under(&email_off, vec![open_alarm(11, "deployment")], &[11]).await,
        [(
            "Resolved: failure 11".to_string(),
            vec!["email".to_string(), "cloudflare".to_string()]
        )]
    );
    let slack_off = NotificationPreferences {
        slack_enabled: false,
        ..Default::default()
    };
    assert_eq!(
        recoveries_under(&slack_off, vec![open_alarm(11, "deployment")], &[11]).await,
        [(
            "Resolved: failure 11".to_string(),
            vec!["slack".to_string()]
        )]
    );
    assert_eq!(
        recoveries_under(
            &NotificationPreferences::default(),
            vec![open_alarm(11, "deployment")],
            &[11]
        )
        .await,
        [("Resolved: failure 11".to_string(), Vec::new())]
    );
}

/// The preferences a success needs are read before anything is closed: a
/// failed read leaves the alarms open for the retry, and names the
/// environment.
#[tokio::test]
async fn a_recovery_preferences_read_error_is_retried_with_the_alarms_still_open() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![open_alarm(11, "deployment")]])
            .append_query_errors([DbErr::Custom("connection reset".to_string())])
            .into_connection(),
    );
    let listener = listener(
        db.clone(),
        Arc::new(RecordingNotifications::default()),
        Arc::new(RecordingQueue::default()),
    );
    let error = listener
        .on_deployment_succeeded(&succeeded_event(43))
        .await
        .expect_err("the preferences could not be read");
    assert!(error.is_transient(), "{error}");
    let message = error.to_string();
    assert!(
        message.contains("environment 7")
            && message.contains("project 3")
            && message.contains("deployment 43"),
        "{message}"
    );
    drop(listener);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    assert!(!format!("{log:?}").contains("UPDATE"), "{log:?}");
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
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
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
            (STORED_SILENTLY_KEY): true,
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
            // The preferences, read once for every batch.
            .append_query_results([Vec::<notification_preferences::Model>::new()])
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
    assert_eq!(sql.matches(" ASC LIMIT ").count(), 2, "two pages: {sql}");
    assert_eq!(
        sql.matches(" LIMIT ").count(),
        3,
        "and the preferences, read once rather than once per page: {sql}"
    );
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
    let ordinary = serde_json::json!({ "failure_kind": "deployment", (STORED_SILENTLY_KEY): true });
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

/// A replacement an operator paused had succeeded first: only a completed
/// or resumed deployment can be paused. Its success closed the alarms open
/// then, and resuming it publishes no other, so an older deployment's
/// failure announced while it is paused must not open an alarm either.
#[tokio::test]
async fn a_failure_after_a_newer_deployment_that_is_now_paused_raises_no_alarm() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_project, environment, failed) = failed_deployment_in(&db).await;
    current_deployment(&db, &environment, "shop-paused", "paused").await;

    let notifications = Arc::new(RecordingNotifications::default());
    let outcome = listener(
        db.clone(),
        notifications.clone(),
        Arc::new(RecordingQueue::default()),
    )
    .on_deployment_failed(&failed_event_of(&failed, &environment))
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

/// A failed row outlives its environment. A failure handled after the
/// environment was deleted (a preview whose branch is gone) raises nothing:
/// no deployment of that environment could ever close the alarm.
#[tokio::test]
async fn a_failure_in_an_environment_that_is_gone_raises_nothing() {
    let handled = handle(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![deployment(42, None, Some(IMAGE_PULL_FAILURE))]])
            .append_query_results([Vec::<notification_preferences::Model>::new()])
            .append_query_results([Vec::<deployments::Model>::new()])
            // Soft-deleted, or deleted with its project.
            .append_query_results([Vec::<BTreeMap<&'static str, sea_orm::Value>>::new()]),
        failed_event(42),
    )
    .await;
    assert_eq!(
        handled.outcome,
        DeploymentFailureAlarmOutcome::EnvironmentGone
    );
    assert!(!handled.sql.contains("INSERT INTO"), "{}", handled.sql);
    assert!(handled.jobs.is_empty());
    assert!(handled.notifications.is_empty());
}

/// Another failed deployment of `environment`, failed pulling its image.
async fn another_failed_deployment(
    db: &Arc<DatabaseConnection>,
    environment: &temps_entities::environments::Model,
    slug: &str,
) -> deployments::Model {
    use sea_orm::{ActiveModelTrait, Set};

    let now = chrono::Utc::now();
    deployments::ActiveModel {
        project_id: Set(environment.project_id),
        environment_id: Set(environment.id),
        slug: Set(slug.to_string()),
        state: Set("failed".to_string()),
        metadata: Set(Some(deployments::DeploymentMetadata::default())),
        cancelled_reason: Set(Some(IMAGE_PULL_FAILURE.to_string())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("deployment")
}

fn failed_event_of(
    deployment: &deployments::Model,
    environment: &temps_entities::environments::Model,
) -> DeploymentFailedJob {
    DeploymentFailedJob {
        deployment_id: deployment.id,
        project_id: deployment.project_id,
        environment_id: environment.id,
        environment_name: environment.name.clone(),
        error_message: Some(IMAGE_PULL_FAILURE.to_string()),
    }
}

/// Against the real schema: deleting an environment closes the alarms this
/// listener raised for it, and nothing else. The neighbours
/// survive: another environment's alarm, an alarm of another type about the
/// deleted environment, and the failover listener's alarm about it. A
/// deletion event for an environment that still exists closes nothing, and
/// a failure handled after the deletion raises nothing.
#[tokio::test]
async fn deleting_an_environment_closes_only_the_alarms_raised_here_for_it() {
    use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, Set};
    use temps_entities::{environments, upstream_config::UpstreamList};

    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project, preview, failed_preview) = failed_deployment_in(&db).await;
    let now = chrono::Utc::now();
    let staging = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("staging".to_string()),
        slug: Set("staging".to_string()),
        host: Set(String::new()),
        subdomain: Set("shop-staging".to_string()),
        upstreams: Set(UpstreamList::default()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("staging environment");
    let failed_staging = another_failed_deployment(&db, &staging, "shop-staging-failed").await;

    let notifications = Arc::new(RecordingNotifications::default());
    let queue = Arc::new(RecordingQueue::default());
    let alarm_service = Arc::new(AlarmService::new(
        db.clone(),
        notifications.clone(),
        queue.clone(),
    ));
    let listener = DeploymentFailureAlarms::new(
        db.clone(),
        alarm_service.clone(),
        Arc::new(NotificationPreferencesService::new(db.clone())),
    );
    for (deployment, environment) in [(&failed_preview, &preview), (&failed_staging, &staging)] {
        let outcome = listener
            .on_deployment_failed(&failed_event_of(deployment, environment))
            .await
            .expect("handled");
        assert_eq!(outcome, DeploymentFailureAlarmOutcome::Raised);
    }
    // Two alarms about the environment that are not this listener's.
    let about_preview = |alarm_type, title: &str, metadata| FireAlarmRequest {
        project_id: Some(project.id),
        environment_id: Some(preview.id),
        deployment_id: None,
        container_id: None,
        service_id: None,
        alarm_type,
        severity: AlarmSeverity::Critical,
        title: title.to_string(),
        message: "Not raised by the failed-deployment listener.".to_string(),
        metadata,
    };
    for request in [
        about_preview(AlarmType::Outage, "Outage of shop/production", None),
        about_preview(
            AlarmType::DeploymentFailed,
            "Failover recovery of shop/production failed",
            Some(serde_json::json!({ "trigger": "failover_recovery" })),
        ),
    ] {
        alarm_service
            .fire_alarm(request)
            .await
            .expect("neighbour alarm");
    }
    let statuses = || async {
        let mut statuses: Vec<(Option<i32>, String, Option<i32>, String)> = alarms::Entity::find()
            .filter(alarms::Column::ProjectId.eq(project.id))
            .all(db.as_ref())
            .await
            .expect("alarm query")
            .into_iter()
            .map(|alarm| {
                (
                    alarm.environment_id,
                    alarm.alarm_type,
                    alarm.deployment_id,
                    alarm.status,
                )
            })
            .collect();
        statuses.sort();
        statuses
    };
    let firing = |environment: i32, alarm_type: &str, deployment: Option<i32>| {
        (
            Some(environment),
            alarm_type.to_string(),
            deployment,
            "firing".to_string(),
        )
    };
    let everything_open = {
        let mut open = vec![
            firing(preview.id, "deployment_failed", None),
            firing(preview.id, "deployment_failed", Some(failed_preview.id)),
            firing(preview.id, "outage", None),
            firing(staging.id, "deployment_failed", Some(failed_staging.id)),
        ];
        open.sort();
        open
    };
    assert_eq!(statuses().await, everything_open);
    let deleted = EnvironmentDeletedJob {
        environment_id: preview.id,
        environment_name: preview.name.clone(),
        project_id: project.id,
    };

    // The environment still exists (the deletion failed, or it was
    // restored before the event was handled): nothing is closed.
    let closed = listener
        .on_environment_deleted(&deleted)
        .await
        .expect("handled");
    assert_eq!(closed, 0);
    assert_eq!(statuses().await, everything_open);

    let mut gone: environments::ActiveModel = preview.clone().into();
    gone.deleted_at = Set(Some(chrono::Utc::now()));
    gone.update(db.as_ref()).await.expect("soft delete");
    let sent_before = notifications.0.lock().expect("lock").len();
    listener.on_job(&Job::EnvironmentDeleted(deleted)).await;

    let mut expected = vec![
        firing(preview.id, "deployment_failed", None),
        (
            Some(preview.id),
            "deployment_failed".to_string(),
            Some(failed_preview.id),
            "resolved".to_string(),
        ),
        firing(preview.id, "outage", None),
        firing(staging.id, "deployment_failed", Some(failed_staging.id)),
    ];
    expected.sort();
    assert_eq!(statuses().await, expected);
    assert_eq!(
        notifications.0.lock().expect("lock").len(),
        sent_before,
        "nothing recovered, so no recovery notification"
    );
    let resolved_jobs = queue
        .0
        .lock()
        .expect("queue lock")
        .iter()
        .filter(|job| matches!(job, Job::AlarmResolved(_)))
        .count();
    assert_eq!(resolved_jobs, 1, "webhooks still hear that it closed");

    // A failure of the deleted environment handled only now raises nothing.
    let late = another_failed_deployment(&db, &preview, "shop-late-failure").await;
    let outcome = listener
        .on_deployment_failed(&failed_event_of(&late, &preview))
        .await
        .expect("handled");
    assert_eq!(outcome, DeploymentFailureAlarmOutcome::EnvironmentGone);
    assert_eq!(statuses().await, expected);
}

/// An operator resolving a failed-deployment alarm in the console
/// (`AlarmService::resolve_alarm`) follows the notification preferences as
/// they are when the alarm is resolved, like the recovery a successful
/// deployment sends: a channel that is off is left out, and a minimum
/// severity raised since, or a kind of failure turned off since, sends none.
#[tokio::test]
async fn resolving_a_failure_alarm_by_hand_follows_the_preferences_in_force() {
    use sea_orm::{ColumnTrait, QueryFilter};

    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project, environment, first) = failed_deployment_in(&db).await;
    let preferences = NotificationPreferencesService::new(db.clone());
    let notifications = Arc::new(RecordingNotifications::default());
    let alarm_service = Arc::new(AlarmService::new(
        db.clone(),
        notifications.clone(),
        Arc::new(RecordingQueue::default()),
    ));
    let listener = DeploymentFailureAlarms::new(
        db.clone(),
        alarm_service.clone(),
        Arc::new(NotificationPreferencesService::new(db.clone())),
    );

    let slack_off = NotificationPreferences {
        slack_enabled: false,
        ..Default::default()
    };
    let scenarios = [
        // Slack is off when the alarm fires and when it is resolved.
        (
            slack_off.clone(),
            slack_off,
            Some(vec!["slack".to_string()]),
        ),
        // Every channel on: the recovery goes where the routes say.
        (
            NotificationPreferences::default(),
            NotificationPreferences::default(),
            Some(Vec::new()),
        ),
        // The minimum severity was raised after the alarm fired.
        (
            NotificationPreferences::default(),
            NotificationPreferences {
                minimum_severity: "critical".to_string(),
                ..Default::default()
            },
            None,
        ),
        // Deployment failures were turned off after the alarm fired.
        (
            NotificationPreferences::default(),
            NotificationPreferences {
                deployment_failures_enabled: false,
                ..Default::default()
            },
            None,
        ),
        // Email was turned off after the alarm fired: every provider that
        // sends email is left out, a Cloudflare Email route like an SMTP one.
        (
            NotificationPreferences::default(),
            NotificationPreferences {
                email_enabled: false,
                ..Default::default()
            },
            Some(vec!["email".to_string(), "cloudflare".to_string()]),
        ),
    ];
    for (index, (raised_under, resolved_under, recovery_leaves_out)) in
        scenarios.into_iter().enumerate()
    {
        let failed = if index == 0 {
            first.clone()
        } else {
            another_failed_deployment(&db, &environment, &format!("shop-failed-{index}")).await
        };
        preferences
            .update_preferences(raised_under)
            .await
            .expect("preferences");
        let outcome = listener
            .on_deployment_failed(&failed_event_of(&failed, &environment))
            .await
            .expect("handled");
        assert_eq!(
            outcome,
            DeploymentFailureAlarmOutcome::Raised,
            "scenario {index}"
        );
        let alarm = alarms::Entity::find()
            .filter(alarms::Column::DeploymentId.eq(failed.id))
            .one(db.as_ref())
            .await
            .expect("alarm query")
            .expect("the alarm row");
        preferences
            .update_preferences(resolved_under)
            .await
            .expect("preferences");
        let sent_before = notifications.0.lock().expect("lock").len();

        // What the console's Resolve button calls.
        alarm_service
            .resolve_alarm(alarm.id, Some(project.id))
            .await
            .expect("resolved");

        let recoveries: Vec<(String, Vec<String>)> = notifications
            .0
            .lock()
            .expect("lock")
            .iter()
            .zip(notifications.left_out())
            .skip(sent_before)
            .map(|(notification, left_out)| (notification.title.clone(), left_out))
            .collect();
        let expected: Vec<(String, Vec<String>)> = recovery_leaves_out
            .into_iter()
            .map(|left_out| (format!("Resolved: {}", alarm.title), left_out))
            .collect();
        assert_eq!(recoveries, expected, "scenario {index}");
    }
}

mod project_deleted;
mod torn_down_success;
mod unnamed_environment;
