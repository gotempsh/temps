// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Storing, sending, retrying and giving up on the notifications of alarms.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use sea_orm::{DatabaseConnection, TransactionTrait};
use temps_core::notifications::{EmailMessage, NotificationService};

use super::super::test_support::{alarm_db, AlarmDb, RecordingJobs};
use super::super::{AlarmType, FireAlarmRequest};
use super::*;

/// One attempt the service was asked to make.
#[derive(Debug, Clone)]
struct Sent {
    id: String,
    title: String,
    severity: String,
    environment_id: Option<i32>,
    message: String,
    metadata: HashMap<String, String>,
    only: Option<Vec<String>>,
    cloud_account: Option<String>,
    counted: bool,
}

/// Answers each attempt with the next scripted outcome, `Delivered` by
/// `provider:1` once they run out.
#[derive(Default)]
struct Scripted {
    outcomes: Mutex<VecDeque<Result<AlertOutcome, NotificationError>>>,
    sent: Mutex<Vec<Sent>>,
    /// The linked Temps Cloud account.
    linked: Mutex<Option<String>>,
    /// Never answer, as when the process stops during an attempt.
    hang: std::sync::atomic::AtomicBool,
}

impl Scripted {
    fn sent(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }
    fn titles(&self) -> Vec<String> {
        self.sent().into_iter().map(|sent| sent.title).collect()
    }
}

#[async_trait]
impl NotificationService for Scripted {
    async fn send_notification(&self, _: NotificationData) -> Result<(), NotificationError> {
        panic!("alarms are delivered as alerts")
    }
    async fn deliver_alert(
        &self,
        alert: AlertDelivery<'_>,
    ) -> Result<AlertOutcome, NotificationError> {
        self.sent.lock().unwrap().push(Sent {
            id: alert.notification.id,
            title: alert.notification.title,
            severity: alert.notification.severity.unwrap_or_default(),
            environment_id: alert.notification.environment_id,
            message: alert.notification.message,
            metadata: alert.notification.metadata,
            only: alert.only_destinations.map(<[String]>::to_vec),
            cloud_account: alert.cloud_account.map(str::to_string),
            counted: alert.counted,
        });
        if self.hang.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(delivered_to(&["provider:1"])))
    }
    fn cloud_account(&self) -> Option<String> {
        self.linked.lock().unwrap().clone()
    }
    async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }
}

fn delivered_to(destinations: &[&str]) -> AlertOutcome {
    AlertOutcome::Delivered {
        destinations: destinations.iter().map(ToString::to_string).collect(),
    }
}

fn held_back(accepted: bool) -> Result<AlertOutcome, NotificationError> {
    Ok(AlertOutcome::Throttled {
        until: Utc::now() + Duration::minutes(5),
        accepted,
    })
}

fn refused() -> Result<AlertOutcome, NotificationError> {
    Ok(AlertOutcome::Undelivered {
        reason: "The notification destination (slack) did not accept it".to_string(),
        for_good: false,
    })
}

/// A database, and an alarm service on it whose sends are scripted.
struct Outbox {
    base: AlarmDb,
    service: AlarmService,
    sends: Arc<Scripted>,
}

impl Outbox {
    async fn new(
        test: &str,
        outcomes: impl IntoIterator<Item = Result<AlertOutcome, NotificationError>>,
    ) -> Option<Self> {
        let base = alarm_db(test).await?;
        let sends = Arc::new(Scripted {
            outcomes: Mutex::new(outcomes.into_iter().collect()),
            ..Scripted::default()
        });
        let service = service(&base.db, &sends);
        Some(Self {
            base,
            service,
            sends,
        })
    }

    /// An alarm of the test's environment; `metadata` keeps alarms apart.
    fn request(&self, title: &str, metadata: serde_json::Value) -> FireAlarmRequest {
        FireAlarmRequest {
            project_id: Some(self.base.project_id),
            environment_id: Some(self.base.environment_id),
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::Outage,
            severity: AlarmSeverity::Warning,
            title: title.to_string(),
            message: "It is down.".to_string(),
            metadata: Some(metadata),
        }
    }

    async fn fire(&self, title: &str) -> i32 {
        let request = self.request(title, serde_json::json!({}));
        self.service.fire_alarm(request).await.unwrap().unwrap()
    }

    async fn resolve(&self, alarm: i32) {
        self.service
            .resolve_alarm(alarm, Some(self.base.project_id))
            .await
            .unwrap();
    }

    async fn run(&self, sql: &str) {
        self.base.db.execute_unprepared(sql).await.unwrap();
    }

    /// Let the time until the next attempts pass, then make them.
    async fn deliver_later(&self) {
        self.run("UPDATE alarm_notifications SET next_attempt_at = now() WHERE status = 'pending'")
            .await;
        self.service.deliver_due().await.unwrap();
    }

    /// A destination accepted the notification `id`, and the process stopped
    /// before it could record that.
    async fn accepted_then_stopped(&self, id: &str) {
        self.run(&format!(
            "INSERT INTO notifications (notification_id, title, message, notification_type, \
             priority, batch_key, metadata, sent_at, occurrence_count, created_at, \
             next_allowed_at) VALUES ('{id}', 'Down', '', 'warning', 'normal', 'k', '{{}}', \
             now(), 1, now(), now()); UPDATE alarm_notifications SET claimed_until = now()"
        ))
        .await;
    }

    /// Each stored notification, oldest first.
    async fn stored(&self) -> Vec<alarm_notifications::Model> {
        alarm_notifications::Entity::find()
            .order_by_asc(alarm_notifications::Column::Id)
            .all(self.base.db.as_ref())
            .await
            .unwrap()
    }

    /// Kind and status of each, oldest first.
    async fn outcome(&self) -> Vec<(String, String)> {
        let stored = self.stored().await;
        stored
            .into_iter()
            .map(|row| (row.kind, row.status))
            .collect()
    }
}

fn service(db: &Arc<DatabaseConnection>, sends: &Arc<Scripted>) -> AlarmService {
    AlarmService::new(
        db.clone(),
        sends.clone(),
        Arc::new(RecordingJobs::default()),
    )
    // Tests fire alike alarms one after another.
    .with_cooldown(Duration::zero())
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(kind, status)| (kind.to_string(), status.to_string()))
        .collect()
}

fn attempt(kind: Kind, number: i32) -> Attempt {
    Attempt {
        kind,
        number,
        was_held_back: false,
        created_at: Utc::now(),
    }
}

/// The attempt `claim_due` started at `page`, which fired with `severity`.
fn claimed<'a>(page: &alarm_notifications::Model, severity: &'a str) -> Claimed<'a> {
    Claimed {
        id: page.id,
        claim: page.claim.unwrap(),
        attempt: Attempt {
            created_at: page.created_at,
            ..attempt(Kind::Fired, page.attempts)
        },
        severity,
        named: None,
    }
}

#[test]
fn attempts_are_spaced_further_and_further_apart_and_run_out() {
    let now = Utc::now();
    let mut waits = Vec::new();
    for number in 1..MAX_ATTEMPTS {
        let settled = after(attempt(Kind::Fired, number), refused(), now);
        assert_eq!(settled.status, PENDING);
        assert_eq!(settled.attempts, number);
        waits.push((settled.again_at.unwrap() - now).num_seconds());
    }
    assert_eq!(
        waits,
        [30, 90, 270, 810, 2_430, 7_290, 14_400, 14_400, 14_400]
    );
    let last = after(attempt(Kind::Fired, MAX_ATTEMPTS), refused(), now);
    assert_eq!((last.status, last.again_at), (FAILED, None));
    assert!(last.reason.unwrap().contains("slack"));

    let old = Attempt {
        created_at: now - Duration::hours(MAX_AGE_HOURS),
        ..attempt(Kind::Fired, 2)
    };
    assert_eq!(after(old, refused(), now).status, FAILED);
}

#[tokio::test]
async fn a_page_every_destination_refused_for_good_is_not_sent_again() {
    let test = "a_page_every_destination_refused_for_good_is_not_sent_again";
    let for_good = Ok(AlertOutcome::Undelivered {
        reason: "The notification destination (slack) did not accept it".to_string(),
        for_good: true,
    });
    let Some(outbox) = Outbox::new(test, [for_good]).await else {
        return;
    };
    let alarm = outbox.fire("Down").await;
    let states = outbox.service.notification_states(&[alarm]).await.unwrap();
    assert_eq!(states[&alarm].status, "failed");
    assert!(states[&alarm]
        .last_error
        .as_ref()
        .unwrap()
        .contains("slack"));
    outbox.deliver_later().await;
    assert_eq!(outbox.sends.sent().len(), 1);
}

#[test]
fn an_error_is_retried_without_showing_its_text() {
    let error = NotificationError::SendError("postgres://user:secret@db.internal".to_string());
    let settled = after(attempt(Kind::Fired, 1), Err(error), Utc::now());
    assert_eq!(settled.status, PENDING);
    assert!(!settled.reason.unwrap().contains("secret"));
}

#[test]
fn a_page_held_back_waits_once_and_a_recovery_does_not() {
    let now = Utc::now();
    let until = now + Duration::minutes(5);
    let held = |accepted| Ok(AlertOutcome::Throttled { until, accepted });
    let page = after(attempt(Kind::Fired, 1), held(true), now);
    assert_eq!(
        (page.status, page.again_at, page.attempts),
        (PENDING, Some(until), 0)
    );
    let again = Attempt {
        was_held_back: true,
        ..attempt(Kind::Fired, 1)
    };
    assert_eq!(after(again, held(true), now).status, THROTTLED);
    // What holds it back is still being sent and may reach nobody.
    assert_eq!(after(again, held(false), now).status, PENDING);
    assert_eq!(
        after(attempt(Kind::Resolved, 1), held(true), now).status,
        THROTTLED
    );
}

#[test]
fn a_recovery_goes_to_every_destination_that_received_a_page() {
    let known = serde_json::json!([["provider:2", "provider:1"], ["provider:2"]]);
    assert_eq!(
        recipients(known),
        Some(vec!["provider:1".to_string(), "provider:2".to_string()])
    );
    // One page does not say who received it: the routes decide.
    assert_eq!(recipients(serde_json::json!([["provider:1"], []])), None);
    assert_eq!(recipients(serde_json::json!([])), None);
}

#[tokio::test]
async fn a_refused_page_is_sent_again_under_one_id_until_it_is_delivered() {
    let test = "a_refused_page_is_sent_again_under_one_id_until_it_is_delivered";
    let Some(outbox) = Outbox::new(test, [refused(), refused()]).await else {
        return;
    };
    let alarm = outbox.fire("Down").await;
    assert_eq!(outbox.outcome().await, pairs(&[("fired", "pending")]));
    assert_eq!(
        outbox.service.deliver_due().await.unwrap(),
        0,
        "the next attempt waits"
    );
    let states = outbox.service.notification_states(&[alarm]).await.unwrap();
    assert_eq!(states[&alarm].attempts, 1);
    assert!(states[&alarm].next_attempt_at.is_some());
    assert!(states[&alarm]
        .last_error
        .as_ref()
        .unwrap()
        .contains("slack"));

    outbox.deliver_later().await;
    outbox.deliver_later().await;
    let sent = outbox.sends.sent();
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|attempt| attempt.id == sent[0].id));
    assert!(sent.iter().all(|attempt| attempt.title == "Down"));
    let [row] = outbox.stored().await.try_into().unwrap();
    assert_eq!((row.status.as_str(), row.attempts), ("delivered", 3));
    assert_eq!(row.destinations, serde_json::json!(["provider:1"]));
    assert_eq!((row.last_error, row.claim), (None, None));

    outbox.deliver_later().await;
    assert_eq!(outbox.sends.sent().len(), 3, "delivered once");
}

#[tokio::test]
async fn a_page_nobody_accepts_ends_failed_where_the_alarm_shows_it() {
    let test = "a_page_nobody_accepts_ends_failed_where_the_alarm_shows_it";
    let refusals = (0..MAX_ATTEMPTS).map(|_| refused());
    let Some(outbox) = Outbox::new(test, refusals).await else {
        return;
    };
    let alarm = outbox.fire("Down").await;
    for _ in 0..MAX_ATTEMPTS + 2 {
        outbox.deliver_later().await;
    }
    assert_eq!(
        outbox.sends.sent().len(),
        usize::try_from(MAX_ATTEMPTS).unwrap()
    );
    let states = outbox.service.notification_states(&[alarm]).await.unwrap();
    assert_eq!(states[&alarm].status, "failed");
    assert!(states[&alarm]
        .last_error
        .as_ref()
        .unwrap()
        .contains("slack"));
    assert!(states[&alarm].settled_at.is_some());

    // Nobody was told that it fired, so nobody is told that it resolved.
    outbox.resolve(alarm).await;
    outbox.deliver_later().await;
    assert_eq!(outbox.outcome().await, pairs(&[("fired", "failed")]));
}

#[tokio::test]
async fn what_a_transaction_stored_is_sent_by_the_next_process_and_not_if_it_rolled_back() {
    let test = "what_a_transaction_stored_is_sent_by_the_next_process_and_not_if_it_rolled_back";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    for (title, commits) in [("Lost", false), ("Kept", true)] {
        let tx = outbox.base.db.begin().await.unwrap();
        let request = outbox.request(title, serde_json::json!({}));
        let change = outbox.service.fire_alarm_in(&tx, &request).await.unwrap();
        assert!(change.is_some());
        if commits {
            tx.commit().await.unwrap();
        } else {
            tx.rollback().await.unwrap();
        }
    }
    assert!(outbox.sends.sent().is_empty());
    // The process stopped here; another one starts on the same database.
    let restarted = service(&outbox.base.db, &outbox.sends);
    restarted.deliver_due().await.unwrap();
    assert_eq!(outbox.sends.titles(), ["Kept"]);
    assert_eq!(outbox.outcome().await, pairs(&[("fired", "delivered")]));
}

#[tokio::test]
async fn one_process_sends_at_a_time_and_an_interrupted_attempt_is_taken_over() {
    let test = "one_process_sends_at_a_time_and_an_interrupted_attempt_is_taken_over";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let request = outbox.request("Down", serde_json::json!({}));
    let change = outbox
        .service
        .fire_alarm_in(outbox.base.db.as_ref(), &request)
        .await
        .unwrap();
    assert!(change.is_some());
    let first = outbox.service.claim_due(5).await.unwrap();
    assert_eq!(first.len(), 1);
    let other = service(&outbox.base.db, &outbox.sends);
    assert!(other.claim_due(5).await.unwrap().is_empty());

    outbox
        .run("UPDATE alarm_notifications SET claimed_until = now() - interval '1 second'")
        .await;
    other.deliver_due().await.unwrap();
    assert_eq!(outbox.sends.sent().len(), 1);
    let [row] = outbox.stored().await.try_into().unwrap();
    assert_eq!((row.status.as_str(), row.attempts), ("delivered", 2));

    // The first process comes back late and reports a failure.
    outbox
        .service
        .settle(claimed(&first[0], "warning"), refused())
        .await;
    assert_eq!(outbox.outcome().await, pairs(&[("fired", "delivered")]));
}

#[tokio::test]
async fn an_alarm_resolved_before_its_page_went_out_sends_nothing() {
    let test = "an_alarm_resolved_before_its_page_went_out_sends_nothing";
    let Some(outbox) = Outbox::new(test, [refused()]).await else {
        return;
    };
    let alarm = outbox.fire("Down").await;
    outbox.resolve(alarm).await;
    // Due at once: a later failure must not wait for the next attempt.
    outbox.service.deliver_due().await.unwrap();
    assert_eq!(outbox.sends.sent().len(), 1, "only the refused attempt");
    assert_eq!(
        outbox.outcome().await,
        pairs(&[("fired", "dropped"), ("resolved", "dropped")])
    );
    let states = outbox.service.notification_states(&[alarm]).await.unwrap();
    assert!(states.is_empty(), "{states:?}");
}

#[tokio::test]
async fn a_recovery_goes_to_who_received_the_page_and_waits_for_it() {
    let test = "a_recovery_goes_to_who_received_the_page_and_waits_for_it";
    let Some(outbox) = Outbox::new(test, [Ok(delivered_to(&["provider:7"]))]).await else {
        return;
    };
    let alarm = outbox.fire("Down").await;
    outbox.resolve(alarm).await;
    let sent = outbox.sends.sent();
    assert_eq!(outbox.sends.titles(), ["Down", "Resolved: Down"]);
    assert_eq!(sent[1].only, Some(vec!["provider:7".to_string()]));

    // Resolved while its page is being sent.
    let request = outbox.request("Slow", serde_json::json!({}));
    let change = outbox
        .service
        .fire_alarm_in(outbox.base.db.as_ref(), &request)
        .await
        .unwrap()
        .unwrap();
    let [page] = outbox
        .service
        .claim_due(5)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    outbox.resolve(change.alarm_id()).await;
    outbox.service.deliver_due().await.unwrap();
    assert_eq!(outbox.sends.sent().len(), 2, "the recovery waits");
    outbox
        .service
        .settle(claimed(&page, "warning"), Ok(delivered_to(&["provider:8"])))
        .await;
    outbox.service.deliver_due().await.unwrap();
    let sent = outbox.sends.sent();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[2].title, "Resolved: Slow");
    assert_eq!(sent[2].only, Some(vec!["provider:8".to_string()]));
}

#[tokio::test]
async fn an_alarm_with_no_page_on_record_still_announces_its_recovery() {
    let test = "an_alarm_with_no_page_on_record_still_announces_its_recovery";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let alarm = outbox.fire("Down").await;
    // As a release that kept no record left it.
    outbox.run("DELETE FROM alarm_notifications").await;
    outbox.resolve(alarm).await;
    let sent = outbox.sends.sent();
    assert_eq!(sent[1].title, "Resolved: Down");
    assert_eq!(sent[1].only, None, "whoever the routes select");
}

#[tokio::test]
async fn a_monitors_notifications_keep_their_order_and_hold_back_no_other() {
    let test = "a_monitors_notifications_keep_their_order_and_hold_back_no_other";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let fire = |title: &'static str, monitor: i32| {
        let mut request = outbox.request(title, serde_json::json!({ "cron_monitor_id": monitor }));
        request.alarm_type = AlarmType::CronJobFailed;
        let (service, db) = (&outbox.service, &outbox.base.db);
        async move {
            let change = service.fire_alarm_in(db.as_ref(), &request).await.unwrap();
            change.unwrap().alarm_id()
        }
    };
    outbox
        .run(&format!(
            "INSERT INTO cron_monitors (id, project_id, slug, config, next_expected_at, \
             next_check_at, status) SELECT id, {}, 'job-' || id, '{{}}', now(), now(), 'failing' \
             FROM (VALUES (901), (902)) ids(id)",
            outbox.base.project_id
        ))
        .await;
    let first = fire("First", 901).await;
    let [page] = outbox
        .service
        .claim_due(5)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    // While that is being sent: it recovers and fails again, and so does
    // another monitor.
    let change = outbox
        .service
        .resolve_alarm_in(outbox.base.db.as_ref(), first, Some(outbox.base.project_id))
        .await
        .unwrap();
    assert!(change.is_some());
    fire("Second", 901).await;
    fire("Other", 902).await;
    outbox.service.deliver_due().await.unwrap();
    assert_eq!(outbox.sends.titles(), ["Other"]);

    let outcome = Ok(delivered_to(&["provider:1"]));
    outbox
        .service
        .settle(claimed(&page, "warning"), outcome)
        .await;
    outbox.service.deliver_due().await.unwrap();
    assert_eq!(
        outbox.sends.titles(),
        ["Other", "Resolved: First", "Second"]
    );
}

#[tokio::test]
async fn a_page_waits_while_its_monitor_is_not_failing() {
    let test = "a_page_waits_while_its_monitor_is_not_failing";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    outbox
        .run(&format!(
            "INSERT INTO cron_monitors (id, project_id, slug, config, next_expected_at, \
             next_check_at, status) VALUES (901, {}, 'job', '{{}}', now(), now(), 'ok')",
            outbox.base.project_id
        ))
        .await;
    let request = outbox.request("Down", serde_json::json!({ "cron_monitor_id": 901 }));
    let change = outbox
        .service
        .fire_alarm_in(outbox.base.db.as_ref(), &request)
        .await
        .unwrap();
    assert!(change.is_some());
    outbox.service.deliver_due().await.unwrap();
    assert!(outbox.sends.sent().is_empty());
    let [row] = outbox.stored().await.try_into().unwrap();
    assert_eq!((row.status.as_str(), row.attempts), ("pending", 0));

    outbox
        .run("UPDATE cron_monitors SET status = 'failing' WHERE id = 901")
        .await;
    outbox.deliver_later().await;
    assert_eq!(outbox.sends.titles(), ["Down"]);
}

#[tokio::test]
async fn a_page_that_no_longer_applies_is_dropped() {
    let test = "a_page_that_no_longer_applies_is_dropped";
    let Some(outbox) = Outbox::new(test, [refused(), refused()]).await else {
        return;
    };
    let silenced = outbox.fire("Silenced").await;
    outbox
        .run(&format!(
            "UPDATE alarms SET silenced_until = now() + interval '1 hour' WHERE id = {silenced}"
        ))
        .await;
    let request = FireAlarmRequest {
        alarm_type: AlarmType::HighCpu,
        ..outbox.request("Deleted", serde_json::json!({}))
    };
    outbox.service.fire_alarm(request).await.unwrap().unwrap();
    outbox
        .run("UPDATE environments SET deleted_at = now()")
        .await;
    outbox.deliver_later().await;
    assert_eq!(outbox.sends.sent().len(), 2, "only the refused attempts");
    assert_eq!(
        outbox.outcome().await,
        pairs(&[("fired", "dropped"), ("fired", "dropped")])
    );
}

#[tokio::test]
async fn a_raised_severity_is_announced_once() {
    let test = "a_raised_severity_is_announced_once";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let project = outbox.base.project_id;
    let raise = |alarm: i32, severity: AlarmSeverity| {
        let db = outbox.base.db.clone();
        async move {
            AlarmService::raise_severity_in(db.as_ref(), alarm, project, severity)
                .await
                .unwrap()
        }
    };
    let alarm = outbox.fire("Down").await;
    assert!(!raise(alarm, AlarmSeverity::Info).await, "never lowered");
    assert!(!raise(alarm, AlarmSeverity::Warning).await);
    assert!(raise(alarm, AlarmSeverity::Critical).await);
    assert!(!raise(alarm, AlarmSeverity::Critical).await);
    outbox.service.deliver_due().await.unwrap();
    let severities =
        |sent: Vec<Sent>| -> Vec<String> { sent.into_iter().map(|sent| sent.severity).collect() };
    assert_eq!(severities(outbox.sends.sent()), ["warning", "critical"]);

    // Raised before its page went out: the page says it.
    let request = outbox.request("Later", serde_json::json!({}));
    let change = outbox
        .service
        .fire_alarm_in(outbox.base.db.as_ref(), &request)
        .await
        .unwrap();
    assert!(raise(change.unwrap().alarm_id(), AlarmSeverity::Critical).await);
    outbox.service.deliver_due().await.unwrap();
    assert_eq!(
        severities(outbox.sends.sent()),
        ["warning", "critical", "critical"]
    );
    assert_eq!(
        outbox.outcome().await,
        pairs(&[
            ("fired", "delivered"),
            ("raised", "delivered"),
            ("fired", "delivered"),
            ("raised", "dropped"),
        ])
    );
}

#[tokio::test]
async fn a_digest_is_sent_again_and_decides_the_recoveries_of_its_alarms() {
    let test = "a_digest_is_sent_again_and_decides_the_recoveries_of_its_alarms";
    let Some(outbox) = Outbox::new(test, [refused(), Ok(delivered_to(&["provider:3"]))]).await
    else {
        return;
    };
    let digest = Uuid::new_v4();
    let mut alarm_ids = Vec::new();
    for title in ["Series a", "Series b"] {
        let request = outbox.request(title, serde_json::json!({}));
        let fired = outbox.service.fire_alarm_for_digest(request, digest).await;
        alarm_ids.extend(fired.unwrap());
    }
    assert_eq!(outbox.service.deliver_due().await.unwrap(), 0);
    assert!(outbox.sends.sent().is_empty(), "the digest is not finished");
    outbox
        .service
        .send_digest_notification(AlarmDigest {
            id: digest,
            project_id: outbox.base.project_id,
            environment_id: Some(outbox.base.environment_id),
            severity: AlarmSeverity::Critical,
            title: "2 series".to_string(),
            message: "a, b".to_string(),
            metadata: Some(serde_json::json!({ "rule_id": 5 })),
            alarm_ids: alarm_ids.clone(),
        })
        .await;
    let states = outbox
        .service
        .notification_states(&alarm_ids)
        .await
        .unwrap();
    assert_eq!(states.len(), 2, "every alarm shows it");
    outbox.deliver_later().await;
    let sent = outbox.sends.sent();
    assert_eq!(outbox.sends.titles(), ["2 series", "2 series"]);
    assert_eq!(sent[1].severity, "critical");
    assert_eq!(sent[0].id, sent[1].id);

    outbox.resolve(alarm_ids[1]).await;
    let sent = outbox.sends.sent();
    assert_eq!(sent[2].title, "Resolved: Series b");
    assert_eq!(sent[2].only, Some(vec!["provider:3".to_string()]));
}

#[tokio::test]
async fn the_table_stays_within_its_bounds() {
    let test = "the_table_stays_within_its_bounds";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let open = outbox.fire("Open").await;
    let closed = outbox.fire("Closed").await;
    outbox.resolve(closed).await;
    outbox
        .run("UPDATE alarm_notifications SET settled_at = now() - interval '31 days'")
        .await;
    outbox.service.maintain_outbox().await.unwrap();
    let [kept] = outbox.stored().await.try_into().unwrap();
    assert_eq!(kept.alarm_id, open, "its alarm is still open");

    outbox
        .run(&format!(
            "INSERT INTO alarm_notifications (alarm_id, alarm_ids, kind, order_key, \
             notification_id, severity) SELECT {open}, ARRAY[{open}], 'fired', 'k', \
             'n' || n, 'warning' FROM generate_series(1, {}) n",
            MAX_WAITING + 2
        ))
        .await;
    outbox.service.maintain_outbox().await.unwrap();
    let given_up: Vec<String> = outbox
        .stored()
        .await
        .into_iter()
        .filter(|row| row.status == FAILED)
        .map(|row| row.notification_id)
        .collect();
    assert_eq!(given_up, ["n1", "n2"], "the oldest");
}

/// Three alarms stored without a page each, and the digest that announces
/// them, which listed each in its metadata.
async fn digest_of_three(outbox: &Outbox) -> Vec<i32> {
    let digest = Uuid::new_v4();
    let mut alarm_ids = Vec::new();
    for title in ["Series a", "Series b", "Series c"] {
        let request = outbox.request(title, serde_json::json!({ "series": title }));
        let fired = outbox.service.fire_alarm_for_digest(request, digest).await;
        alarm_ids.extend(fired.unwrap());
    }
    let breaches: Vec<_> = alarm_ids
        .iter()
        .map(|id| serde_json::json!({ "alarm_id": id }))
        .collect();
    outbox
        .service
        .send_digest_notification(AlarmDigest {
            id: digest,
            project_id: outbox.base.project_id,
            environment_id: Some(outbox.base.environment_id),
            severity: AlarmSeverity::Warning,
            title: "3 series".to_string(),
            message: "Series a, Series b, Series c".to_string(),
            metadata: Some(serde_json::json!({ "rule_id": 5, "breaches": breaches })),
            alarm_ids: alarm_ids.clone(),
        })
        .await;
    alarm_ids
}

#[tokio::test]
async fn a_digest_sent_again_names_only_what_is_still_wrong() {
    let test = "a_digest_sent_again_names_only_what_is_still_wrong";
    let Some(outbox) = Outbox::new(test, [refused()]).await else {
        return;
    };
    let alarms = digest_of_three(&outbox).await;
    outbox.resolve(alarms[0]).await;
    outbox.deliver_later().await;
    let sent = outbox.sends.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1].title, "2 alarms: Series b");
    assert_eq!(sent[1].message, "Series b\nSeries c");
    let breaches: serde_json::Value = serde_json::from_str(&sent[1].metadata["breaches"]).unwrap();
    assert_eq!(
        breaches,
        serde_json::json!([{ "alarm_id": alarms[1] }, { "alarm_id": alarms[2] }])
    );

    let states = outbox.service.notification_states(&alarms).await.unwrap();
    assert!(!states.contains_key(&alarms[0]), "nobody was told of it");
    assert_eq!(states[&alarms[1]].status, "delivered");

    // Nobody was told of the first, so only the others have a recovery.
    outbox.resolve(alarms[1]).await;
    outbox.deliver_later().await;
    let titles = outbox.sends.titles();
    assert_eq!(titles[2..], ["Resolved: Series b"]);
}

#[tokio::test]
async fn a_digest_with_one_alarm_left_is_that_alarms_page() {
    let test = "a_digest_with_one_alarm_left_is_that_alarms_page";
    let Some(outbox) = Outbox::new(test, [refused()]).await else {
        return;
    };
    let alarms = digest_of_three(&outbox).await;
    outbox.resolve(alarms[0]).await;
    outbox
        .run(&format!(
            "UPDATE alarms SET silenced_until = now() + interval '1 hour' WHERE id = {}",
            alarms[2]
        ))
        .await;
    outbox.deliver_later().await;
    let sent = outbox.sends.sent();
    assert_eq!(sent[1].title, "Series b");
    assert_eq!(sent[1].message, "It is down.");
}

#[tokio::test]
async fn a_recovery_sent_together_names_only_the_alarms_somebody_was_told_of() {
    let test = "a_recovery_sent_together_names_only_the_alarms_somebody_was_told_of";
    let refusals = (0..MAX_ATTEMPTS).map(|_| refused());
    let outcomes = std::iter::once(Ok(delivered_to(&["provider:4"]))).chain(refusals);
    let Some(outbox) = Outbox::new(test, outcomes).await else {
        return;
    };
    let told = outbox.fire("Told").await;
    let untold = outbox.fire("Untold").await;
    for _ in 0..MAX_ATTEMPTS {
        outbox.deliver_later().await;
    }
    let before = outbox.sends.sent().len();
    // One recovery for both, as a resource that came back owes.
    outbox
        .run(&format!(
            "UPDATE alarms SET status = 'resolved', resolved_at = now() WHERE id IN ({told}, {untold}); \
             INSERT INTO alarm_notifications (alarm_id, alarm_ids, kind, order_key, \
             notification_id, severity) VALUES ({told}, ARRAY[{told}, {untold}], 'resolved', \
             'alarm:{told}', 'both', 'warning')"
        ))
        .await;
    outbox.service.deliver_due().await.unwrap();
    let sent = outbox.sends.sent();
    assert_eq!(sent.len(), before + 1);
    assert_eq!(sent[before].title, "Resolved: Told");
    assert_eq!(sent[before].only, Some(vec!["provider:4".to_string()]));
    assert!(!sent[before].message.contains("Untold"));
}

#[tokio::test]
async fn a_recovery_is_dropped_when_the_same_alarm_is_open_again() {
    let test = "a_recovery_is_dropped_when_the_same_alarm_is_open_again";
    let outcomes = [Ok(delivered_to(&["provider:1"])), refused()];
    let Some(outbox) = Outbox::new(test, outcomes).await else {
        return;
    };
    let first = outbox.fire("Down").await;
    outbox.resolve(first).await;
    outbox.fire("Down").await;
    outbox.fire("Another").await;
    outbox.deliver_later().await;
    assert_eq!(
        outbox.sends.titles(),
        ["Down", "Resolved: Down", "Down", "Another"],
        "no all-clear after the second page"
    );
    assert_eq!(
        outbox.outcome().await[1],
        ("resolved".to_string(), "dropped".to_string())
    );
}

#[tokio::test]
async fn a_raise_says_the_severity_the_alarm_has_when_it_is_sent() {
    let test = "a_raise_says_the_severity_the_alarm_has_when_it_is_sent";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let request = FireAlarmRequest {
        severity: AlarmSeverity::Info,
        ..outbox.request("Down", serde_json::json!({}))
    };
    let alarm = outbox.service.fire_alarm(request).await.unwrap().unwrap();
    for severity in [AlarmSeverity::Warning, AlarmSeverity::Critical] {
        let (db, project) = (outbox.base.db.as_ref(), outbox.base.project_id);
        let raised = AlarmService::raise_severity_in(db, alarm, project, severity).await;
        assert!(raised.unwrap());
    }
    outbox.service.deliver_due().await.unwrap();
    let sent = outbox.sends.sent();
    assert_eq!(sent.len(), 2, "both raises are one notification: {sent:?}");
    assert_eq!(sent[1].severity, "critical");
    assert!(sent[1].message.contains("raised to critical"), "{sent:?}");
    assert!(!sent[1].message.contains("raised to warning"), "{sent:?}");
}

#[tokio::test]
async fn the_notifications_of_a_deleted_project_are_dropped() {
    let test = "the_notifications_of_a_deleted_project_are_dropped";
    let outcomes = [refused(), Ok(delivered_to(&["provider:1"])), refused()];
    let Some(outbox) = Outbox::new(test, outcomes).await else {
        return;
    };
    outbox.fire("Never told").await;
    let told = outbox.fire("Told").await;
    outbox.resolve(told).await;
    assert_eq!(outbox.sends.sent().len(), 3);
    // Deleted for good: the alarms stay, and belong to no project.
    outbox
        .run("UPDATE alarms SET project_id = NULL, environment_id = NULL")
        .await;
    outbox.deliver_later().await;
    assert_eq!(outbox.sends.sent().len(), 3, "nothing more is sent");
    assert_eq!(
        outbox.outcome().await,
        pairs(&[
            ("fired", "dropped"),
            ("fired", "delivered"),
            ("resolved", "dropped")
        ])
    );
}

#[tokio::test]
async fn an_alarm_stays_with_the_cloud_account_it_fired_under() {
    let test = "an_alarm_stays_with_the_cloud_account_it_fired_under";
    let outcomes = [refused(), refused(), Ok(delivered_to(&["temps_cloud"]))];
    let Some(outbox) = Outbox::new(test, outcomes).await else {
        return;
    };
    let link = |account: &str| *outbox.sends.linked.lock().unwrap() = Some(account.to_string());
    let unlinked = outbox.fire("Before any link").await;
    link("first");
    let alarm = outbox.fire("Down").await;
    link("second");
    outbox.deliver_later().await;
    outbox.resolve(alarm).await;
    outbox.deliver_later().await;
    let accounts: Vec<(String, Option<String>)> = outbox
        .sends
        .sent()
        .into_iter()
        .map(|sent| (sent.title, sent.cloud_account))
        .collect();
    let first = || Some("first".to_string());
    assert!(accounts.contains(&("Resolved: Down".to_string(), first())));
    for (title, account) in &accounts {
        let expected = title.ends_with("Down").then(first).flatten();
        assert_eq!(*account, expected, "{title}");
    }
    let stored = outbox.stored().await;
    let about: Vec<_> = stored
        .iter()
        .filter(|row| row.alarm_id == unlinked)
        .collect();
    assert_eq!(about[0].cloud_account.as_deref(), Some(""));
}

#[tokio::test]
async fn an_occurrence_held_back_is_counted_once_over_its_attempts() {
    let test = "an_occurrence_held_back_is_counted_once_over_its_attempts";
    let outcomes = [held_back(false), held_back(false), refused()];
    let Some(outbox) = Outbox::new(test, outcomes).await else {
        return;
    };
    outbox.fire("Down").await;
    for _ in 0..3 {
        outbox.deliver_later().await;
    }
    let counted: Vec<bool> = outbox
        .sends
        .sent()
        .iter()
        .map(|attempt| attempt.counted)
        .collect();
    assert_eq!(counted, [false, true, true, true]);
    assert_eq!(outbox.outcome().await, pairs(&[("fired", "delivered")]));
}

#[tokio::test]
async fn a_page_accepted_before_the_process_stopped_has_its_recovery() {
    let test = "a_page_accepted_before_the_process_stopped_has_its_recovery";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let request = outbox.request("Down", serde_json::json!({}));
    let change = outbox
        .service
        .fire_alarm_in(outbox.base.db.as_ref(), &request)
        .await
        .unwrap()
        .unwrap();
    let page = outbox.service.claim_due(5).await.unwrap().remove(0);
    outbox.accepted_then_stopped(&page.notification_id).await;
    // That was its last attempt.
    outbox
        .run(&format!(
            "UPDATE alarm_notifications SET attempts = {MAX_ATTEMPTS}"
        ))
        .await;
    outbox.resolve(change.alarm_id()).await;
    outbox.service.deliver_due().await.unwrap();
    assert_eq!(outbox.sends.titles(), ["Resolved: Down"]);
    assert_eq!(
        outbox.outcome().await,
        pairs(&[("fired", "delivered"), ("resolved", "delivered")])
    );
}

#[tokio::test]
async fn a_late_sender_leaves_a_notification_another_process_took_over() {
    let test = "a_late_sender_leaves_a_notification_another_process_took_over";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let request = outbox.request("Down", serde_json::json!({}));
    outbox
        .service
        .fire_alarm_in(outbox.base.db.as_ref(), &request)
        .await
        .unwrap();
    let page = outbox.service.claim_due(5).await.unwrap().remove(0);
    let claim = page.claim.unwrap();
    assert!(outbox.service.renew(page.id, claim, None).await.unwrap());
    outbox
        .run("UPDATE alarm_notifications SET claimed_until = now()")
        .await;
    assert_eq!(outbox.service.claim_due(5).await.unwrap().len(), 1);
    outbox.service.deliver(page.clone()).await;
    assert!(outbox.sends.sent().is_empty(), "the other process sends it");
    assert!(!outbox.service.renew(page.id, claim, None).await.unwrap());
}

#[tokio::test]
async fn alarms_whose_digest_was_never_finished_are_announced_together() {
    let test = "alarms_whose_digest_was_never_finished_are_announced_together";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let digest = Uuid::new_v4();
    for title in ["Series a", "Series b"] {
        let request = outbox.request(title, serde_json::json!({ "series": title }));
        let fired = outbox.service.fire_alarm_for_digest(request, digest).await;
        fired.unwrap().unwrap();
    }
    // The process stopped here; another one starts on the same database.
    let restarted = service(&outbox.base.db, &outbox.sends);
    assert_eq!(restarted.deliver_due().await.unwrap(), 0);
    outbox
        .run("UPDATE alarm_notifications SET next_attempt_at = now()")
        .await;
    restarted.deliver_due().await.unwrap();
    let sent = outbox.sends.sent();
    assert_eq!(outbox.sends.titles(), ["2 alarms: Series a"]);
    assert_eq!(sent[0].message, "Series a\nSeries b");
    assert_eq!(
        sent[0].environment_id,
        Some(outbox.base.environment_id),
        "a route can be for this environment only"
    );

    // The first process was only slow: what it says now is not sent too.
    outbox
        .service
        .send_digest_notification(AlarmDigest {
            id: digest,
            project_id: outbox.base.project_id,
            environment_id: None,
            severity: AlarmSeverity::Warning,
            title: "2 series".to_string(),
            message: "a, b".to_string(),
            metadata: None,
            alarm_ids: outbox.stored().await[0].alarm_ids.clone(),
        })
        .await;
    assert_eq!(outbox.sends.sent().len(), 1);
}

#[tokio::test]
async fn alarms_told_to_different_destinations_recover_separately() {
    let test = "alarms_told_to_different_destinations_recover_separately";
    let outcomes = [
        Ok(delivered_to(&["provider:1"])),
        Ok(delivered_to(&["provider:2"])),
        Ok(delivered_to(&["provider:2"])),
        refused(),
    ];
    let Some(outbox) = Outbox::new(test, outcomes).await else {
        return;
    };
    for title in ["One", "Two", "Three", "Refused"] {
        outbox.fire(title).await;
    }
    let owes = Owes::recovery(Some(&[])).together();
    let change = "UPDATE alarms SET status = 'resolved', resolved_at = now() RETURNING *";
    let rows = outbox
        .base
        .db
        .query_all(with_notification(change, Vec::new(), &owes, None))
        .await
        .unwrap();
    let mut groups: HashMap<i64, (Vec<String>, Option<Vec<String>>)> = HashMap::new();
    for row in rows {
        let Stored::Owed(owed) = Stored::from_row(&row) else {
            panic!("each owes a recovery");
        };
        let group = groups.entry(owed.id).or_default();
        group.0.push(row.try_get("", "title").unwrap());
        group.1 = owed.recipients;
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort();
    let only = |key: &str| Some(vec![key.to_string()]);
    assert_eq!(
        groups,
        [
            (vec!["One".to_string()], only("provider:1")),
            (vec!["Refused".to_string()], None),
            (
                vec!["Two".to_string(), "Three".to_string()],
                only("provider:2")
            ),
        ]
    );
}

#[tokio::test]
async fn a_digest_accepted_before_the_process_stopped_says_whom_it_named() {
    let test = "a_digest_accepted_before_the_process_stopped_says_whom_it_named";
    let Some(outbox) = Outbox::new(test, [refused()]).await else {
        return;
    };
    let alarms = digest_of_three(&outbox).await;
    outbox.resolve(alarms[0]).await;
    let hang = &outbox.sends.hang;
    hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let attempt = outbox.deliver_later();
    tokio::time::timeout(std::time::Duration::from_secs(2), attempt)
        .await
        .expect_err("it stopped while sending");
    hang.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(outbox.sends.titles()[1..], ["2 alarms: Series b"]);
    let id = outbox.stored().await[0].notification_id.clone();
    outbox.accepted_then_stopped(&id).await;

    outbox.deliver_later().await;
    let digest = outbox.stored().await.remove(0);
    assert_eq!(digest.status, "delivered");
    assert_eq!(digest.sent_alarm_ids.as_deref(), Some(&alarms[1..]));
    // The first was not named, so it has no recovery.
    assert_eq!(outbox.sends.sent().len(), 2);
}

#[tokio::test]
async fn alarms_of_different_cloud_accounts_recover_separately() {
    let test = "alarms_of_different_cloud_accounts_recover_separately";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    for account in ["first", "second"] {
        *outbox.sends.linked.lock().unwrap() = Some(account.to_string());
        outbox.fire(account).await;
    }
    let owes = Owes::recovery(Some(&[])).together();
    let change = "UPDATE alarms SET status = 'resolved', resolved_at = now() RETURNING *";
    outbox
        .base
        .db
        .query_all(with_notification(change, Vec::new(), &owes, None))
        .await
        .unwrap();
    let recoveries: Vec<_> = outbox
        .stored()
        .await
        .into_iter()
        .filter(|row| row.kind == "resolved")
        .map(|row| (row.alarm_ids.len(), row.cloud_account))
        .collect();
    let account = |name: &str| (1, Some(name.to_string()));
    assert_eq!(recoveries, [account("first"), account("second")]);
}

/// Store `title` for `digest`, and return its alarm.
async fn add_to_digest(outbox: &Outbox, digest: Uuid, title: &str) -> i32 {
    let request = outbox.request(title, serde_json::json!({ "series": title }));
    let fired = outbox.service.fire_alarm_for_digest(request, digest).await;
    fired.unwrap().unwrap()
}

fn digest_about(outbox: &Outbox, id: Uuid, alarm_ids: Vec<i32>) -> AlarmDigest {
    AlarmDigest {
        id,
        project_id: outbox.base.project_id,
        environment_id: Some(outbox.base.environment_id),
        severity: AlarmSeverity::Warning,
        title: format!("{} series", alarm_ids.len()),
        message: "what breached".to_string(),
        metadata: None,
        alarm_ids,
    }
}

#[tokio::test]
async fn a_digest_waits_between_its_attempts_like_any_other() {
    let test = "a_digest_waits_between_its_attempts_like_any_other";
    for (first, at_least) in [(refused(), 20), (held_back(true), 200)] {
        let Some(outbox) = Outbox::new(test, [first]).await else {
            return;
        };
        digest_of_three(&outbox).await;
        let waits = outbox.stored().await[0].next_attempt_at - Utc::now();
        assert!(waits.num_seconds() > at_least, "{waits}");
        assert_eq!(outbox.service.deliver_due().await.unwrap(), 0);
    }
}

#[tokio::test]
async fn a_digest_that_cannot_be_finished_is_sent_once() {
    let test = "a_digest_that_cannot_be_finished_is_sent_once";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let digest = Uuid::new_v4();
    let alarms = vec![
        add_to_digest(&outbox, digest, "Series a").await,
        add_to_digest(&outbox, digest, "Series b").await,
    ];
    outbox
        .run(
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql \
             AS 'BEGIN RAISE EXCEPTION ''not now''; END'; \
             CREATE TRIGGER refuse BEFORE UPDATE ON alarm_notifications \
             FOR EACH ROW EXECUTE FUNCTION refuse()",
        )
        .await;
    let about = digest_about(&outbox, digest, alarms);
    outbox.service.send_digest_notification(about).await;
    outbox
        .run("DROP TRIGGER refuse ON alarm_notifications; DROP FUNCTION refuse()")
        .await;
    outbox.deliver_later().await;
    outbox.deliver_later().await;
    assert_eq!(outbox.sends.titles(), ["2 alarms: Series a"]);
}

#[tokio::test]
async fn a_digest_waits_for_all_its_alarms_when_one_is_resolved_meanwhile() {
    let test = "a_digest_waits_for_all_its_alarms_when_one_is_resolved_meanwhile";
    let Some(outbox) = Outbox::new(test, []).await else {
        return;
    };
    let digest = Uuid::new_v4();
    let first = add_to_digest(&outbox, digest, "Series a").await;
    outbox.resolve(first).await;
    assert_eq!(outbox.service.deliver_due().await.unwrap(), 0);
    // Storing the alarms can take longer than the digest waits after one.
    outbox
        .run("UPDATE alarm_notifications SET next_attempt_at = now() WHERE kind = 'fired'")
        .await;
    let second = add_to_digest(&outbox, digest, "Series b").await;
    assert_eq!(outbox.service.deliver_due().await.unwrap(), 0);

    let about = digest_about(&outbox, digest, vec![first, second]);
    outbox.service.send_digest_notification(about).await;
    assert_eq!(outbox.sends.titles(), ["2 series"]);
}
