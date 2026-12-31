// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who hears of a recovery whose resolver does not say: the registered
//! [`RecoveryAudiencePolicy`] decides, for a single alarm and for a batch.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sea_orm::{DatabaseBackend, MockDatabase};
use temps_core::jobs::QueueError;
use temps_core::notifications::{
    EmailMessage, NotificationData, NotificationError, NotificationService,
};
use temps_core::{Job, JobQueue};
use temps_entities::alarms;

use super::{AlarmService, AlarmType, RecoveryAudience, RecoveryAudiencePolicy, RecoveryAudiences};

/// Records each notification's title with the provider kinds it left out.
#[derive(Default)]
struct SentTo(Mutex<Vec<(String, Vec<String>)>>);

impl SentTo {
    fn sent(&self) -> Vec<(String, Vec<String>)> {
        self.0.lock().expect("sent lock").clone()
    }
}

#[async_trait]
impl NotificationService for SentTo {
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
        self.0.lock().expect("sent lock").push((
            notification.title,
            excluded_provider_kinds
                .iter()
                .map(|kind| kind.to_string())
                .collect(),
        ));
        Ok(())
    }
    async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }
}

/// Counts the `AlarmResolved` jobs emitted.
#[derive(Default)]
struct ResolvedJobs(Mutex<Vec<i32>>);

#[async_trait]
impl JobQueue for ResolvedJobs {
    async fn send(&self, job: Job) -> Result<(), QueueError> {
        if let Job::AlarmResolved(resolved) = job {
            self.0.lock().expect("jobs lock").push(resolved.alarm_id);
        }
        Ok(())
    }
    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        unimplemented!("these tests never subscribe")
    }
}

/// Decides by the alarm's `audience` metadata, and records each batch it
/// was asked about.
#[derive(Default)]
struct ByMetadata(Mutex<Vec<Vec<i32>>>);

impl RecoveryAudiencePolicy for ByMetadata {
    fn recovery_audiences<'a>(&'a self, alarms: &'a [&'a alarms::Model]) -> RecoveryAudiences<'a> {
        Box::pin(async move {
            self.0
                .lock()
                .expect("asked lock")
                .push(alarms.iter().map(|alarm| alarm.id).collect());
            alarms
                .iter()
                .map(|alarm| {
                    let audience = alarm
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.get("audience"))
                        .and_then(serde_json::Value::as_str);
                    match audience {
                        Some("without_slack") => {
                            Some(RecoveryAudience::RoutedExcept(vec!["slack"]))
                        }
                        Some("nobody") => Some(RecoveryAudience::Nobody),
                        _ => None,
                    }
                })
                .collect()
        })
    }
}

fn alarm(id: i32, audience: Option<&str>) -> alarms::Model {
    let now = chrono::Utc::now();
    alarms::Model {
        id,
        project_id: None,
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: None,
        alarm_type: "deployment_failed".to_string(),
        severity: "warning".to_string(),
        status: "firing".to_string(),
        title: format!("alarm {id}"),
        message: None,
        metadata: audience.map(|audience| serde_json::json!({ "audience": audience })),
        fired_at: now,
        acknowledged_at: None,
        acknowledged_by: None,
        resolved_at: None,
        silenced_until: None,
        created_at: now,
        updated_at: now,
    }
}

struct Fixture {
    service: AlarmService,
    notifications: Arc<SentTo>,
    jobs: Arc<ResolvedJobs>,
    policy: Arc<ByMetadata>,
}

fn fixture(mock: MockDatabase) -> Fixture {
    let notifications = Arc::new(SentTo::default());
    let jobs = Arc::new(ResolvedJobs::default());
    let policy = Arc::new(ByMetadata::default());
    let service = AlarmService::new(
        Arc::new(mock.into_connection()),
        notifications.clone(),
        jobs.clone(),
    );
    service.set_recovery_audience_policy(policy.clone());
    Fixture {
        service,
        notifications,
        jobs,
        policy,
    }
}

/// An operator resolving an alarm in the console does not know the settings
/// it was raised under: the recovery goes to whoever its raiser says, as
/// those settings are now. It used to go to every routed provider, a channel
/// the operator had turned off included.
#[tokio::test]
async fn a_resolution_by_hand_goes_to_the_audience_the_alarms_raiser_decides() {
    let alarms = [
        alarm(1, Some("without_slack")),
        alarm(2, Some("nobody")),
        alarm(3, None),
    ];
    // Per alarm: the read, then the write that decides who resolved it.
    let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
    for alarm in &alarms {
        mock = mock
            .append_query_results([vec![alarm.clone()]])
            .append_query_results([vec![alarm.clone()]]);
    }
    let fixture = fixture(mock);

    for alarm in &alarms {
        fixture
            .service
            .resolve_alarm(alarm.id, None)
            .await
            .expect("the alarm resolves");
    }

    assert_eq!(
        fixture.notifications.sent(),
        [
            ("Resolved: alarm 1".to_string(), vec!["slack".to_string()]),
            // Alarm 2 tells nobody; nobody has a say over alarm 3.
            ("Resolved: alarm 3".to_string(), Vec::new()),
        ]
    );
    assert_eq!(
        *fixture.jobs.0.lock().expect("jobs lock"),
        [1, 2, 3],
        "AlarmResolved is emitted whoever is told"
    );
}

/// A batch asks once for all its alarms, so that settings are read once,
/// and each alarm gets its own answer.
#[tokio::test]
async fn a_batch_asks_the_raiser_once_for_all_its_alarms() {
    let alarms = vec![
        alarm(1, Some("nobody")),
        alarm(2, None),
        alarm(3, Some("without_slack")),
    ];
    let closed_row = |id: i32| maplit::btreemap! { "id" => sea_orm::Value::from(id) };
    let fixture = fixture(
        MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![
            closed_row(1),
            closed_row(2),
            closed_row(3),
        ]]),
    );

    let closed = fixture
        .service
        .resolve_open_alarms(alarms, AlarmType::DeploymentFailed)
        .await
        .expect("the batch resolves");

    assert_eq!(closed, [1, 2, 3]);
    assert_eq!(
        *fixture.policy.0.lock().expect("asked lock"),
        [vec![1, 2, 3]]
    );
    assert_eq!(
        fixture.notifications.sent(),
        [
            ("Resolved: alarm 2".to_string(), Vec::new()),
            ("Resolved: alarm 3".to_string(), vec!["slack".to_string()]),
        ]
    );
}

/// A caller that names the recipients itself is not second-guessed: the
/// raiser's own recoveries already follow its settings.
#[tokio::test]
async fn a_caller_that_names_the_recipients_does_not_ask_the_raiser() {
    let closed_row = |id: i32| maplit::btreemap! { "id" => sea_orm::Value::from(id) };
    let fixture = fixture(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![closed_row(1)]])
            .append_query_results([vec![closed_row(2)]]),
    );

    fixture
        .service
        .resolve_open_alarms_excluding(
            vec![alarm(1, Some("nobody"))],
            AlarmType::DeploymentFailed,
            &["email"],
        )
        .await
        .expect("the alarm resolves");
    fixture
        .service
        .resolve_open_alarms_silent(vec![alarm(2, None)], AlarmType::DeploymentFailed)
        .await
        .expect("the alarm resolves");

    assert!(fixture.policy.0.lock().expect("asked lock").is_empty());
    assert_eq!(
        fixture.notifications.sent(),
        [("Resolved: alarm 1".to_string(), vec!["email".to_string()])]
    );
}
