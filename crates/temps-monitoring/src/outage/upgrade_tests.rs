// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A process that starts with incidents and alarms another one left open: the
//! state right after an upgrade, on a real database.

use super::tests::NoopJobQueue;
use super::*;
use std::sync::Mutex;
use temps_core::notifications::{EmailMessage, NotificationError};
use temps_entities::{alarms, status_incident_updates};

#[derive(Default)]
pub(super) struct Sent(Mutex<Vec<NotificationData>>);

#[async_trait::async_trait]
impl NotificationService for Sent {
    async fn send_notification(&self, sent: NotificationData) -> Result<(), NotificationError> {
        self.0.lock().unwrap().push(sent);
        Ok(())
    }
    async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }
}

pub(super) struct Installation {
    _database: temps_test_utils::TestDatabase,
    pub(super) db: Arc<DatabaseConnection>,
    sent: Arc<Sent>,
    pub(super) service: Arc<OutageDetectionService>,
    project_id: i32,
    environment_id: i32,
    pub(super) deployment_id: i32,
    old_deployment_id: i32,
    pub(super) monitor_id: i32,
}

const REFUSED: &str =
    "Temps answered HTTP 403 itself, so the application was not checked: an access rule refused \
     the check";
const HTTP_403: &str = "HTTP 403 Forbidden (after 1 attempts)";

/// An environment with a replaced deployment, a current one and a monitor.
/// `None` without a container runtime.
pub(super) async fn installation() -> Option<Installation> {
    let database = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping: Docker runtime unavailable");
            return None;
        }
        Err(error) => panic!("Could not create an isolated test database: {error}"),
    };
    let db = database.connection_arc();
    let now = Utc::now();
    let project = projects::ActiveModel {
        name: Set("app".into()),
        slug: Set("app".into()),
        repo_owner: Set("owner".into()),
        repo_name: Set("app".into()),
        main_branch: Set("main".into()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        directory: Set("/".into()),
        created_at: Set(now),
        updated_at: Set(now),
        is_deleted: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("production".into()),
        slug: Set("production".into()),
        host: Set("app.example.com".into()),
        subdomain: Set("app".into()),
        upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let mut deployment_ids = Vec::new();
    for slug in ["app-1", "app-2"] {
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(slug.into()),
            state: Set("completed".into()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        deployment_ids.push(deployment.id);
    }
    environments::ActiveModel {
        id: Set(environment.id),
        current_deployment_id: Set(Some(deployment_ids[1])),
        ..Default::default()
    }
    .update(db.as_ref())
    .await
    .unwrap();
    let monitor = status_monitors::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(Some(environment.id)),
        name: Set("app".into()),
        monitor_type: Set("web".into()),
        check_interval_seconds: Set(60),
        is_active: Set(true),
        is_managed: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let sent = Arc::new(Sent::default());
    let service = started(&db, &sent);
    Some(Installation {
        _database: database,
        service,
        sent,
        project_id: project.id,
        environment_id: environment.id,
        deployment_id: deployment_ids[1],
        old_deployment_id: deployment_ids[0],
        monitor_id: monitor.id,
        db,
    })
}

/// A process that just started: it remembers nothing.
fn started(db: &Arc<DatabaseConnection>, sent: &Arc<Sent>) -> Arc<OutageDetectionService> {
    Arc::new(OutageDetectionService::new(
        db.clone(),
        sent.clone(),
        Arc::new(AlarmService::new(
            db.clone(),
            sent.clone(),
            Arc::new(NoopJobQueue),
        )),
    ))
}

impl Installation {
    /// Another process on the same database, as after a restart.
    pub(super) fn restarted(&self) -> Arc<OutageDetectionService> {
        started(&self.db, &self.sent)
    }

    async fn incident(&self, status: &str, message: Option<&str>, hours_ago: i64) -> i32 {
        let started = Utc::now() - Duration::hours(hours_ago);
        status_incidents::ActiveModel {
            project_id: Set(self.project_id),
            environment_id: Set(Some(self.environment_id)),
            monitor_id: Set(Some(self.monitor_id)),
            title: Set(format!("app is {status}")),
            description: Set(message.map(str::to_string)),
            severity: Set(if status == "down" { "major" } else { "minor" }.into()),
            status: Set("investigating".into()),
            started_at: Set(started),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .unwrap()
        .id
    }

    pub(super) async fn alarm(&self, deployment_id: i32, message: &str, hours_ago: i64) -> i32 {
        let fired = Utc::now() - Duration::hours(hours_ago);
        alarms::ActiveModel {
            project_id: Set(Some(self.project_id)),
            environment_id: Set(Some(self.environment_id)),
            deployment_id: Set(Some(deployment_id)),
            alarm_type: Set("outage".into()),
            severity: Set("warning".into()),
            status: Set("firing".into()),
            title: Set("app is degraded".into()),
            message: Set(Some(format!(
                "Monitor 'app' status changed from operational to degraded.\n\n{message}"
            ))),
            metadata: Set(Some(serde_json::json!({ "monitor_id": self.monitor_id }))),
            fired_at: Set(fired),
            created_at: Set(fired),
            updated_at: Set(fired),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .unwrap()
        .id
    }

    /// Save a check of the monitor's current target, as the scheduler does.
    pub(super) async fn check(
        &self,
        status: &str,
        message: Option<&str>,
        minutes_ago: i64,
    ) -> SavedStatusCheck {
        let monitor = status_monitors::Entity::find_by_id(self.monitor_id)
            .one(self.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        let saved = status_checks::ActiveModel {
            checked_subject: Set(Some(monitor.checked_subject())),
            monitor_id: Set(self.monitor_id),
            status: Set(status.into()),
            checked_at: Set(Utc::now() - Duration::minutes(minutes_ago)),
            error_message: Set(message.map(str::to_string)),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .unwrap();
        SavedStatusCheck {
            id: saved.id,
            checked_at: saved.checked_at,
        }
    }

    /// A check as the scheduler reports it, through the event loop.
    pub(super) async fn report(&self, status: &str, message: Option<&str>) {
        struct OneJob(Option<Job>);
        #[async_trait::async_trait]
        impl JobReceiver for OneJob {
            async fn recv(&mut self) -> Result<Job, temps_core::QueueError> {
                match self.0.take() {
                    Some(job) => Ok(job),
                    None => std::future::pending().await,
                }
            }
        }
        let job = Job::StatusCheckCompleted(temps_core::StatusCheckCompletedJob {
            monitor_id: self.monitor_id,
            status: status.into(),
            error_message: message.map(str::to_string),
            check: None,
        });
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            self.service
                .clone()
                .start_monitoring(Box::new(OneJob(Some(job)))),
        )
        .await;
    }

    async fn incident_row(&self, id: i32) -> status_incidents::Model {
        status_incidents::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await
            .unwrap()
            .unwrap()
    }

    pub(super) async fn alarm_row(&self, id: i32) -> alarms::Model {
        alarms::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await
            .unwrap()
            .unwrap()
    }

    async fn updates(&self, incident_id: i32) -> Vec<status_incident_updates::Model> {
        status_incident_updates::Entity::find()
            .filter(status_incident_updates::Column::IncidentId.eq(incident_id))
            .all(self.db.as_ref())
            .await
            .unwrap()
    }

    pub(super) async fn open_incidents(&self) -> usize {
        self.service.get_active_incidents().await.unwrap().len()
    }

    pub(super) fn sent(&self) -> Vec<NotificationData> {
        self.sent.0.lock().unwrap().clone()
    }

    /// What a route filtered by project, environment or source matches on:
    /// the monitor's project and environment, from uptime monitoring.
    fn assert_routed_as_uptime(&self, sent: &NotificationData) {
        assert_eq!(sent.project_id, Some(self.project_id), "{sent:?}");
        assert_eq!(sent.environment_id, Some(self.environment_id), "{sent:?}");
        assert_eq!(sent.source, Some(NotificationSource::Uptime), "{sent:?}");
        assert!(sent.extra_sources.is_empty(), "{sent:?}");
    }
}

/// An outage and its recovery say which project and environment they are
/// about and that they come from uptime monitoring, so a route narrowed to
/// either, or to that source, receives them and another project's does not.
#[tokio::test]
async fn an_outage_and_its_recovery_carry_what_a_route_filters_by() {
    let Some(i) = installation().await else {
        return;
    };
    i.report(
        "major_outage",
        Some("HTTP 503 Service Unavailable (after 4 attempts)"),
    )
    .await;
    // The outage message, and the alarm raised with it.
    let down = i.sent();
    assert!(
        down.iter()
            .any(|sent| sent.metadata.contains_key("incident_id")),
        "{down:?}"
    );
    assert!(down.iter().all(|sent| sent.title.contains("is down")));

    i.report("operational", None).await;
    let sent = i.sent();
    assert_eq!(sent.len(), down.len() + 1, "{sent:?}");
    assert!(sent[down.len()].title.contains("back online"), "{sent:?}");
    for sent in &sent {
        i.assert_routed_as_uptime(sent);
    }
}

/// An application that answers 401 was degraded, with an incident and an
/// alarm for each deployment since. The first check after the upgrade finds
/// it healthy and closes all of it, with one message.
#[tokio::test]
async fn the_first_operational_check_closes_what_was_left_open() {
    let Some(i) = installation().await else {
        return;
    };
    let message = "HTTP 401 Unauthorized (after 1 attempts)";
    // Earlier restarts and a change of severity left more than one open.
    let older = i.incident("down", Some("Connection failed"), 50).await;
    let incident = i.incident("degraded", Some(message), 5).await;
    let old_alarm = i.alarm(i.old_deployment_id, message, 50).await;
    let alarm = i.alarm(i.deployment_id, message, 5).await;
    i.check("degraded", Some(message), 60).await;

    i.report("operational", Some("Returning HTTP 401")).await;

    for id in [older, incident] {
        let row = i.incident_row(id).await;
        assert_eq!(row.status, "resolved");
        assert!(row.resolved_at.is_some());
        // Nothing is published about it.
        assert!(i.updates(id).await.is_empty());
    }
    for id in [old_alarm, alarm] {
        let row = i.alarm_row(id).await;
        assert_eq!(row.status, "resolved");
        assert_eq!(row.metadata.unwrap()["resolution"], "monitor_recovered");
    }
    let sent = i.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].title.contains("back online"), "{}", sent[0].title);
    assert!(sent[0].message.contains("Returning HTTP 401"));

    // Nothing is left to say, here or in the next process.
    i.report("operational", Some("Returning HTTP 401")).await;
    let restarted = started(&i.db, &i.sent);
    restarted
        .process_check(i.monitor_id, None, MonitorStatus::Operational, None)
        .await
        .unwrap();
    assert_eq!(i.sent().len(), 1);
}

/// Pausing a deployment resolves its incident, not its alarm.
#[tokio::test]
async fn an_alarm_left_without_its_incident_is_closed_too() {
    let Some(i) = installation().await else {
        return;
    };
    let alarm = i.alarm(i.deployment_id, HTTP_403, 5).await;
    i.report("operational", None).await;
    assert_eq!(i.alarm_row(alarm).await.status, "resolved");
    assert_eq!(i.sent().len(), 1);
}

#[tokio::test]
async fn a_healthy_monitor_with_nothing_open_says_nothing() {
    let Some(i) = installation().await else {
        return;
    };
    i.report("operational", None).await;
    assert!(i.sent().is_empty());
}

/// The outage goes on: it is the same one, so no second incident, alarm or
/// message, and its end closes it.
#[tokio::test]
async fn an_outage_that_outlives_the_upgrade_is_not_opened_again() {
    let Some(i) = installation().await else {
        return;
    };
    let message = "HTTP 503 Service Unavailable (after 4 attempts)";
    let incident = i.incident("down", Some(message), 5).await;
    i.check("major_outage", Some(message), 60).await;

    i.report("major_outage", Some(message)).await;
    assert_eq!(i.open_incidents().await, 1);
    assert!(i.sent().is_empty());

    i.report("operational", None).await;
    assert_eq!(i.incident_row(incident).await.status, "resolved");
    assert_eq!(i.sent().len(), 1);
}

/// What an operator created or edited is theirs.
#[tokio::test]
async fn manual_and_edited_incidents_are_never_touched() {
    let Some(i) = installation().await else {
        return;
    };
    let with_update = i.incident("degraded", Some(HTTP_403), 5).await;
    status_incident_updates::ActiveModel {
        incident_id: Set(with_update),
        status: Set("investigating".into()),
        message: Set("Looking into it".into()),
        is_public: Set(false),
        is_system: Set(false),
        ..Default::default()
    }
    .insert(i.db.as_ref())
    .await
    .unwrap();
    let identified = i.incident("degraded", Some(HTTP_403), 5).await;
    let titled = i.incident("degraded", Some(HTTP_403), 5).await;
    let manual = i.incident("degraded", Some(HTTP_403), 5).await;
    for (id, change) in [
        (
            identified,
            status_incidents::ActiveModel {
                status: Set("identified".into()),
                ..Default::default()
            },
        ),
        (
            titled,
            status_incidents::ActiveModel {
                public_title: Set(Some("Some requests fail".into())),
                ..Default::default()
            },
        ),
        (
            manual,
            status_incidents::ActiveModel {
                title: Set("Database migration".into()),
                ..Default::default()
            },
        ),
    ] {
        status_incidents::ActiveModel {
            id: Set(id),
            ..change
        }
        .update(i.db.as_ref())
        .await
        .unwrap();
    }
    i.check("degraded", Some(HTTP_403), 60).await;

    i.report("unknown", Some(REFUSED)).await;
    i.report("operational", None).await;

    for id in [with_update, identified, titled, manual] {
        assert_ne!(i.incident_row(id).await.status, "resolved", "{id}");
    }
    assert!(i.sent().is_empty());
}

/// Opened and kept open only by Temps' own refusal, which is now unverified:
/// resolved, without claiming that the application recovered.
#[tokio::test]
async fn what_only_a_refusal_opened_is_resolved_as_unverified() {
    let Some(i) = installation().await else {
        return;
    };
    let incident = i.incident("degraded", Some(HTTP_403), 5).await;
    let alarm = i.alarm(i.deployment_id, HTTP_403, 5).await;
    i.check("operational", None, 6 * 60).await;
    i.check("degraded", Some(HTTP_403), 300).await;
    i.check("degraded", Some(HTTP_403), 60).await;
    i.check("unknown", Some(REFUSED), 1).await;

    i.report("unknown", Some(REFUSED)).await;

    assert_eq!(i.incident_row(incident).await.status, "resolved");
    let expected = format!(
        "Resolved: Temps could not verify this application; it was not shown to be down. {REFUSED}"
    );
    let updates = i.updates(incident).await;
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].message, expected);
    assert_eq!(updates[0].status, "resolved");
    // Never published: a status page only shows the incident as resolved.
    assert!(!updates[0].is_public && updates[0].is_system);
    let metadata = {
        let row = i.alarm_row(alarm).await;
        assert_eq!(row.status, "resolved");
        row.metadata.unwrap()
    };
    assert_eq!(metadata["resolution"], "could_not_verify");
    assert_eq!(metadata["resolution_detail"], expected);
    let sent = i.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].message.contains(&expected));
    i.assert_routed_as_uptime(&sent[0]);
    for text in [&sent[0].title, &sent[0].message] {
        assert!(!text.contains("online") && !text.contains("recovered"));
    }

    // Once.
    i.report("unknown", Some(REFUSED)).await;
    assert_eq!(i.sent().len(), 1);
    assert_eq!(i.updates(incident).await.len(), 1);
    // And the application's next good check is no recovery.
    i.report("operational", None).await;
    assert_eq!(i.sent().len(), 1);
}

/// The IP list's own explanation, as recorded before and after the upgrade,
/// and a check that could not be run.
#[tokio::test]
async fn a_known_reason_is_enough_whatever_the_status() {
    let Some(i) = installation().await else {
        return;
    };
    let blocked =
        "Blocked by this project's IP access list: Temps' uptime monitor connects from 127.0.0.1";
    let no_listener = "Managed HTTPS health URL has no configured local TLS proxy listener; \
                       application health is unverified";
    let first = i.incident("degraded", Some(blocked), 5).await;
    i.check("degraded", Some(blocked), 60).await;
    i.report("unknown", Some(blocked)).await;
    assert_eq!(i.incident_row(first).await.status, "resolved");

    let second = i.incident("degraded", Some(no_listener), 3).await;
    i.check("partial_outage", Some(no_listener), 30).await;
    i.report("unknown", Some(no_listener)).await;
    assert_eq!(i.incident_row(second).await.status, "resolved");
    assert_eq!(i.sent().len(), 2, "one per incident");
}

/// An outage, or anything that cannot be told from one, stays open while
/// Temps cannot see the application.
#[tokio::test]
async fn a_genuine_or_unclear_outage_stays_open_while_unverified() {
    let Some(i) = installation().await else {
        return;
    };
    let down = "HTTP 503 Service Unavailable (after 4 attempts)";
    /// The case, the message it was opened with, and the failing checks since.
    type Case<'a> = (&'a str, Option<&'a str>, &'a [Option<&'a str>]);
    let cases: [Case; 9] = [
        ("opened by a 5xx", Some(down), &[Some(HTTP_403)]),
        ("a 5xx since", Some(HTTP_403), &[Some(HTTP_403), Some(down)]),
        (
            "a timeout since",
            Some(HTTP_403),
            &[
                Some(HTTP_403),
                Some("Health check timeout after 4 attempts"),
            ],
        ),
        (
            "a refused connection since",
            Some(HTTP_403),
            &[
                Some(HTTP_403),
                Some("Connection failed: refused (after 1 attempts)"),
            ],
        ),
        (
            "a DNS failure since",
            Some(HTTP_403),
            &[Some(HTTP_403), Some("DNS resolution failed: no such host")],
        ),
        (
            "another status, which Temps does not answer now",
            Some("HTTP 401 Unauthorized (after 1 attempts)"),
            &[Some("HTTP 401 Unauthorized (after 1 attempts)")],
        ),
        (
            "a failure without a message",
            Some(HTTP_403),
            &[Some(HTTP_403), None],
        ),
        ("no opening message", None, &[Some(HTTP_403)]),
        ("no history", Some(HTTP_403), &[]),
    ];
    for (case, opening, failures) in cases {
        status_checks::Entity::delete_many()
            .exec(i.db.as_ref())
            .await
            .unwrap();
        for failure in failures {
            i.check("degraded", *failure, 60).await;
        }
        let incident = i.incident("degraded", opening, 5).await;
        let alarm = i.alarm(i.deployment_id, opening.unwrap_or(""), 5).await;
        // A new process, so nothing is remembered between cases.
        let service = started(&i.db, &i.sent);
        let resolved = service
            .resolve_never_shown_down(i.monitor_id, REFUSED)
            .await
            .unwrap();
        assert!(!resolved, "{case}");
        assert_eq!(
            i.incident_row(incident).await.status,
            "investigating",
            "{case}"
        );
        assert_eq!(i.alarm_row(alarm).await.status, "firing", "{case}");
        status_incidents::Entity::delete_by_id(incident)
            .exec(i.db.as_ref())
            .await
            .unwrap();
        alarms::Entity::delete_by_id(alarm)
            .exec(i.db.as_ref())
            .await
            .unwrap();
    }
    // Older than the checks that are kept: its history cannot be read.
    i.check("degraded", Some(HTTP_403), 60).await;
    let ancient = i.incident("degraded", Some(HTTP_403), 24 * 86).await;
    i.report("unknown", Some(REFUSED)).await;
    assert_eq!(i.incident_row(ancient).await.status, "investigating");
    assert!(i.sent().is_empty());
}

/// Two open incidents of one monitor are judged each on its own history.
#[tokio::test]
async fn an_old_outage_does_not_keep_a_later_refusal_open() {
    let Some(i) = installation().await else {
        return;
    };
    let down = "HTTP 503 Service Unavailable (after 4 attempts)";
    let outage = i.incident("down", Some(down), 50).await;
    i.check("major_outage", Some(down), 50 * 60).await;
    let refusal = i.incident("degraded", Some(HTTP_403), 5).await;
    i.check("degraded", Some(HTTP_403), 60).await;

    i.report("unknown", Some(REFUSED)).await;

    assert_eq!(i.incident_row(outage).await.status, "investigating");
    assert_eq!(i.incident_row(refusal).await.status, "resolved");
    assert_eq!(i.sent().len(), 1);
}

/// More kinds of failure than are read keep open only what they belong to.
#[tokio::test]
async fn an_outage_of_many_messages_does_not_keep_a_later_refusal_open() {
    let Some(i) = installation().await else {
        return;
    };
    let outage = i.incident("degraded", Some(HTTP_403), 50).await;
    let outage_alarm = i.alarm(i.deployment_id, HTTP_403, 50).await;
    for minute in 0..250 {
        let message = format!("Connection failed: attempt {minute} (after 4 attempts)");
        i.check("major_outage", Some(&message), 40 * 60 + minute)
            .await;
    }
    let refusal = i.incident("degraded", Some(HTTP_403), 5).await;
    let refusal_alarm = i.alarm(i.deployment_id, HTTP_403, 5).await;
    i.check("degraded", Some(HTTP_403), 60).await;

    i.report("unknown", Some(REFUSED)).await;

    assert_eq!(i.incident_row(outage).await.status, "investigating");
    assert_eq!(i.alarm_row(outage_alarm).await.status, "firing");
    assert_eq!(i.incident_row(refusal).await.status, "resolved");
    assert_eq!(i.alarm_row(refusal_alarm).await.status, "resolved");
}

/// A failed write is tried again by the next check, and nothing of it is
/// announced meanwhile.
#[tokio::test]
async fn a_failed_resolution_is_tried_again() {
    let Some(i) = installation().await else {
        return;
    };
    let incident = i.incident("degraded", Some(HTTP_403), 5).await;
    let alarm = i.alarm(i.deployment_id, HTTP_403, 5).await;
    i.check("degraded", Some(HTTP_403), 60).await;
    i.db.execute_unprepared(
        "CREATE FUNCTION refuse_alarm_update() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse BEFORE UPDATE ON alarms \
         FOR EACH ROW EXECUTE FUNCTION refuse_alarm_update()",
    )
    .await
    .unwrap();
    i.report("unknown", Some(REFUSED)).await;
    assert_eq!(i.incident_row(incident).await.status, "investigating");
    assert_eq!(i.alarm_row(alarm).await.status, "firing");
    assert!(i.sent().is_empty());

    i.db.execute_unprepared("DROP TRIGGER refuse ON alarms")
        .await
        .unwrap();
    i.report("unknown", Some(REFUSED)).await;
    assert_eq!(i.incident_row(incident).await.status, "resolved");
    assert_eq!(i.alarm_row(alarm).await.status, "resolved");
    assert_eq!(i.sent().len(), 1);
}

#[tokio::test]
async fn an_environment_with_no_address_resolves_nothing() {
    let Some(i) = installation().await else {
        return;
    };
    let incident = i.incident("degraded", Some(HTTP_403), 5).await;
    i.check("degraded", Some(HTTP_403), 60).await;
    i.report("no_address", Some(REFUSED)).await;
    assert_eq!(i.incident_row(incident).await.status, "investigating");
}
