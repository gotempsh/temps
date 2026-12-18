// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A monitor's failure threshold on a real database: incidents, alarms and notifications.

use super::upgrade_tests::{installation, Installation};
use super::*;

const REFUSED: &str = "TLS handshake failed: connection closed by peer";

/// What opening an outage sends today: the incident notification and the outage alarm.
const OUTAGE_NOTIFICATIONS: usize = 2;

/// Completions waiting in the queue, received in order; then nothing more.
struct Jobs(std::collections::VecDeque<Result<Job, temps_core::QueueError>>);

#[async_trait::async_trait]
impl JobReceiver for Jobs {
    async fn recv(&mut self) -> Result<Job, temps_core::QueueError> {
        match self.0.pop_front() {
            Some(next) => next,
            None => std::future::pending().await,
        }
    }
}

impl Installation {
    async fn set_failure_threshold(&self, threshold: Option<i32>) {
        status_monitors::ActiveModel {
            id: Set(self.monitor_id),
            failure_threshold: Set(threshold),
            ..Default::default()
        }
        .update(self.db.as_ref())
        .await
        .unwrap();
    }

    /// A check as the scheduler runs it: saved first, then judged.
    async fn checked(&self, status: MonitorStatus) -> Option<OutageEvent> {
        let message = status.is_outage().then(|| REFUSED.to_string());
        let check_id = self.check(status.as_str(), message.as_deref(), 0).await;
        self.service
            .process_check(self.monitor_id, Some(check_id), status, message)
            .await
            .unwrap()
    }

    fn down_notifications(&self) -> usize {
        self.sent()
            .iter()
            .filter(|sent| !sent.title.contains("back online"))
            .count()
    }

    fn recovery_notifications(&self) -> usize {
        self.sent()
            .iter()
            .filter(|sent| sent.title.contains("back online"))
            .count()
    }
}

#[tokio::test]
async fn failed_checks_below_the_threshold_open_nothing_and_the_last_one_opens_the_outage() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(3)).await;
    assert!(i.checked(MonitorStatus::Operational).await.is_none());

    for _ in 0..2 {
        assert!(i.checked(MonitorStatus::Down).await.is_none());
        assert_eq!(i.open_incidents().await, 0);
        assert!(i.sent().is_empty(), "{:?}", i.sent());
    }

    let event = i
        .checked(MonitorStatus::Down)
        .await
        .expect("the third failure");
    assert_eq!(event.previous_status, MonitorStatus::Operational);
    assert_eq!(event.current_status, MonitorStatus::Down);
    assert_eq!(i.open_incidents().await, 1);
    assert_eq!(i.down_notifications(), OUTAGE_NOTIFICATIONS);

    // A failure that only continues the outage says nothing new.
    assert!(i.checked(MonitorStatus::Down).await.is_none());
    assert_eq!(i.open_incidents().await, 1);
    assert_eq!(i.sent().len(), OUTAGE_NOTIFICATIONS);
}

#[tokio::test]
async fn a_successful_check_between_failures_starts_the_count_again() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    for status in [
        MonitorStatus::Down,
        MonitorStatus::Operational,
        MonitorStatus::Down,
        MonitorStatus::Operational,
        MonitorStatus::Degraded,
    ] {
        assert!(i.checked(status).await.is_none(), "{status:?}");
    }
    assert_eq!(i.open_incidents().await, 0);
    assert!(i.sent().is_empty(), "{:?}", i.sent());

    assert!(i.checked(MonitorStatus::Down).await.is_some());
    assert_eq!(i.open_incidents().await, 1);
}

#[tokio::test]
async fn the_recovery_after_a_confirmed_outage_is_still_notified() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    i.check("down", Some(REFUSED), 0).await;
    i.report("down", Some(REFUSED)).await;
    assert_eq!(
        i.open_incidents().await,
        0,
        "one failure through the event loop"
    );
    i.check("down", Some(REFUSED), 0).await;
    i.report("down", Some(REFUSED)).await;
    assert_eq!(i.open_incidents().await, 1);

    let recovered = i
        .checked(MonitorStatus::Operational)
        .await
        .expect("the recovery");
    assert_eq!(recovered.previous_status, MonitorStatus::Down);
    assert_eq!(i.open_incidents().await, 0);
    assert_eq!(i.down_notifications(), OUTAGE_NOTIFICATIONS);
    assert_eq!(i.recovery_notifications(), 1);
}

#[tokio::test]
async fn without_a_threshold_the_first_failed_check_opens_the_outage_as_before() {
    let Some(i) = installation().await else {
        return;
    };
    assert!(i.checked(MonitorStatus::Operational).await.is_none());
    let event = i
        .checked(MonitorStatus::Down)
        .await
        .expect("the first failure");
    assert_eq!(event.current_status, MonitorStatus::Down);
    assert_eq!(i.open_incidents().await, 1);
    assert_eq!(i.down_notifications(), OUTAGE_NOTIFICATIONS);

    assert!(i.checked(MonitorStatus::Operational).await.is_some());
    assert_eq!(i.recovery_notifications(), 1);
}

/// Pausing a deployment resolves its incident, not its alarm. After a restart,
/// the first failed check opens the outage again whatever the threshold, so the
/// recovery after it resolves that alarm instead of leaving it firing.
#[tokio::test]
async fn an_alarm_left_without_its_incident_is_resolved_whatever_the_threshold() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(3)).await;
    // The failures that opened the outage before the pause; a paused
    // deployment saves no checks.
    i.check("down", Some(REFUSED), 400).await;
    i.check("down", Some(REFUSED), 390).await;
    let alarm = i.alarm(i.deployment_id, REFUSED, 5).await;

    let opened = i
        .checked(MonitorStatus::Down)
        .await
        .expect("the alarm already counts as the failures before this one");
    assert_eq!(opened.previous_status, MonitorStatus::Operational);
    assert_eq!(i.open_incidents().await, 1);

    let recovered = i
        .checked(MonitorStatus::Operational)
        .await
        .expect("the recovery");
    assert_eq!(recovered.previous_status, MonitorStatus::Down);
    assert_eq!(i.open_incidents().await, 0);
    assert_eq!(i.alarm_row(alarm).await.status, "resolved");
    assert_eq!(i.recovery_notifications(), 1);
}

/// The polling path reads the latest check on every scan; one failed check
/// read twice is still one failure.
#[tokio::test]
async fn a_scan_counts_each_failed_check_once() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    i.check("down", Some(REFUSED), 2).await;
    for _ in 0..3 {
        assert!(i.service.scan_monitors().await.unwrap().is_empty());
    }
    assert_eq!(i.open_incidents().await, 0);
    assert!(i.sent().is_empty(), "{:?}", i.sent());

    i.check("down", Some(REFUSED), 1).await;
    let events = i.service.scan_monitors().await.unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(i.open_incidents().await, 1);
}

/// A completion that was not received may have been a successful check, so the
/// failures counted before it no longer prove the next one is consecutive.
#[tokio::test]
async fn a_failed_receive_starts_the_count_again() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    i.check("down", Some(REFUSED), 2).await;
    i.check("down", Some(REFUSED), 1).await;
    let down = || {
        Ok(Job::StatusCheckCompleted(
            temps_core::StatusCheckCompletedJob {
                monitor_id: i.monitor_id,
                status: "down".into(),
                error_message: Some(REFUSED.into()),
                check_id: None,
            },
        ))
    };
    let jobs = Jobs(
        [
            down(),
            Err(temps_core::QueueError::ReceiveError("lagged by 1".into())),
            down(),
        ]
        .into(),
    );
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        i.service.clone().start_monitoring(Box::new(jobs)),
    )
    .await;
    assert_eq!(i.open_incidents().await, 0);
    assert!(i.sent().is_empty(), "{:?}", i.sent());

    i.check("down", Some(REFUSED), 0).await;
    i.report("down", Some(REFUSED)).await;
    assert_eq!(i.open_incidents().await, 1, "two in a row once received");
}

/// A failure of the old target does not count towards an outage of the new
/// one; changing only the threshold keeps the count.
#[tokio::test]
async fn a_failure_of_a_replaced_target_does_not_count_for_the_new_one() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    assert!(i.checked(MonitorStatus::Down).await.is_none());
    status_monitors::ActiveModel {
        id: Set(i.monitor_id),
        check_path: Set(Some("/healthz".into())),
        ..Default::default()
    }
    .update(i.db.as_ref())
    .await
    .unwrap();
    assert!(
        i.checked(MonitorStatus::Down).await.is_none(),
        "the first failure of the new path"
    );
    assert_eq!(i.open_incidents().await, 0);

    i.set_failure_threshold(Some(3)).await;
    assert!(i.checked(MonitorStatus::Down).await.is_none());
    assert!(
        i.checked(MonitorStatus::Down).await.is_some(),
        "the third failure of the new path: the threshold change kept the count"
    );
    assert_eq!(i.open_incidents().await, 1);
}

/// A success that was saved but never reached the detector still breaks the
/// run: the saved history decides, not the completions received.
#[tokio::test]
async fn a_saved_success_the_detector_never_heard_of_starts_the_count_again() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    assert!(i.checked(MonitorStatus::Down).await.is_none());
    // Saved, but its completion was lost.
    i.check("operational", None, 0).await;
    assert!(
        i.checked(MonitorStatus::Down).await.is_none(),
        "one failure since the saved success"
    );
    assert_eq!(i.open_incidents().await, 0);
    assert!(i.sent().is_empty(), "{:?}", i.sent());

    assert!(i.checked(MonitorStatus::Down).await.is_some());
    assert_eq!(i.open_incidents().await, 1);
}

/// The detector can fall behind the scheduler: two failures and the success
/// after them are all saved before the first failure is judged. Each check is
/// judged on the history up to itself, so the second failure opens the
/// outage and the success after it is its recovery.
#[tokio::test]
async fn a_lagging_detector_judges_each_check_on_the_history_up_to_it() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    let saved = [
        (
            "down",
            Some(REFUSED),
            i.check("down", Some(REFUSED), 3).await,
        ),
        (
            "down",
            Some(REFUSED),
            i.check("down", Some(REFUSED), 2).await,
        ),
        ("operational", None, i.check("operational", None, 1).await),
    ];
    let jobs = Jobs(
        saved
            .iter()
            .map(|(status, message, check_id)| {
                Ok(Job::StatusCheckCompleted(
                    temps_core::StatusCheckCompletedJob {
                        monitor_id: i.monitor_id,
                        status: (*status).into(),
                        error_message: message.map(str::to_string),
                        check_id: Some(*check_id),
                    },
                ))
            })
            .collect(),
    );
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        i.service.clone().start_monitoring(Box::new(jobs)),
    )
    .await;

    assert_eq!(
        i.down_notifications(),
        OUTAGE_NOTIFICATIONS,
        "the second failure opens the outage: {:?}",
        i.sent()
    );
    assert_eq!(i.recovery_notifications(), 1, "{:?}", i.sent());
    assert_eq!(i.open_incidents().await, 0);
}

/// An outage alarm left firing without its incident (a pause) after the
/// threshold was raised past the saved failures: the next failure is too few
/// to open an outage, and the success after it still resolves the alarm.
#[tokio::test]
async fn an_alarm_left_firing_is_resolved_when_a_raised_threshold_opens_no_outage() {
    let Some(i) = installation().await else {
        return;
    };
    // The outage opened at a threshold of one, on one failure.
    i.check("down", Some(REFUSED), 400).await;
    let alarm = i.alarm(i.deployment_id, REFUSED, 5).await;
    i.set_failure_threshold(Some(3)).await;

    assert!(
        i.checked(MonitorStatus::Down).await.is_none(),
        "two failures in a row are fewer than three"
    );
    assert_eq!(i.open_incidents().await, 0);
    assert_eq!(i.alarm_row(alarm).await.status, "firing");

    let recovered = i
        .checked(MonitorStatus::Operational)
        .await
        .expect("the recovery of the alarm");
    assert_eq!(recovered.previous_status, MonitorStatus::Degraded);
    assert_eq!(recovered.current_status, MonitorStatus::Operational);
    assert_eq!(i.alarm_row(alarm).await.status, "resolved");
    assert_eq!(i.recovery_notifications(), 1);
    assert_eq!(i.down_notifications(), 0, "{:?}", i.sent());

    // Resolved once: the next success says nothing.
    assert!(i.checked(MonitorStatus::Operational).await.is_none());
}
