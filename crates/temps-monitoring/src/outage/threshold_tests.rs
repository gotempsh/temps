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
        let check = self.check(status.as_str(), message.as_deref(), 0).await;
        self.service
            .process_check(self.monitor_id, Some(check), status, message)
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

/// A completion that was not received is still in the saved history: the
/// failure it reported counts towards the run, so it loses no outage.
#[tokio::test]
async fn a_failed_receive_loses_no_failure() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    i.check("down", Some(REFUSED), 2).await;
    let second = i.check("down", Some(REFUSED), 1).await;
    let down = |check: SavedStatusCheck| {
        Ok(Job::StatusCheckCompleted(
            temps_core::StatusCheckCompletedJob {
                monitor_id: i.monitor_id,
                status: "down".into(),
                error_message: Some(REFUSED.into()),
                check: Some(check),
            },
        ))
    };
    // The first completion is lost; the receive fails instead.
    let jobs = Jobs(
        [
            Err(temps_core::QueueError::ReceiveError("lagged by 1".into())),
            down(second),
        ]
        .into(),
    );
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        i.service.clone().start_monitoring(Box::new(jobs)),
    )
    .await;
    assert_eq!(
        i.open_incidents().await,
        1,
        "two failures in a row were saved"
    );
    assert_eq!(i.down_notifications(), OUTAGE_NOTIFICATIONS);
}

/// A listener that restarts between two failures remembers nothing, and the
/// second failure still opens the outage: the first one is saved.
#[tokio::test]
async fn a_restart_between_failures_loses_no_failure() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    assert!(i.checked(MonitorStatus::Down).await.is_none());

    let restarted = i.restarted();
    let second = i.check("down", Some(REFUSED), 0).await;
    let opened = restarted
        .process_check(
            i.monitor_id,
            Some(second),
            MonitorStatus::Down,
            Some(REFUSED.into()),
        )
        .await
        .unwrap()
        .expect("the second failure in a row");
    assert_eq!(opened.previous_status, MonitorStatus::Operational);
    assert_eq!(i.open_incidents().await, 1);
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
            .map(|(status, message, check)| {
                Ok(Job::StatusCheckCompleted(
                    temps_core::StatusCheckCompletedJob {
                        monitor_id: i.monitor_id,
                        status: (*status).into(),
                        error_message: message.map(str::to_string),
                        check: Some(*check),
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

/// A failure of the old target that the detector reads after the target was
/// replaced still belongs to the old target: it does not count towards an
/// outage of the new one.
#[tokio::test]
async fn a_failure_judged_after_its_target_was_replaced_counts_for_the_old_one() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    let old = i.check("down", Some(REFUSED), 1).await;
    status_monitors::ActiveModel {
        id: Set(i.monitor_id),
        check_path: Set(Some("/healthz".into())),
        ..Default::default()
    }
    .update(i.db.as_ref())
    .await
    .unwrap();
    // The old target's completion arrives late.
    assert!(i
        .service
        .process_check(
            i.monitor_id,
            Some(old),
            MonitorStatus::Down,
            Some(REFUSED.into())
        )
        .await
        .unwrap()
        .is_none());
    assert!(
        i.checked(MonitorStatus::Down).await.is_none(),
        "the first failure of the new path"
    );
    assert_eq!(i.open_incidents().await, 0);
    assert!(i.sent().is_empty(), "{:?}", i.sent());

    assert!(i.checked(MonitorStatus::Down).await.is_some());
    assert_eq!(i.open_incidents().await, 1);
}

/// A deploy that writes the same probe path again changes nothing that is
/// checked, so the failures before it still count.
#[tokio::test]
async fn storing_the_same_path_again_keeps_the_count() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    let monitor = status_monitors::Entity::find_by_id(i.monitor_id)
        .one(i.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(i.checked(MonitorStatus::Down).await.is_none());
    status_monitors::ActiveModel {
        id: Set(i.monitor_id),
        check_path: Set(monitor.check_path.clone()),
        check_path_revision: Set(monitor.check_path_revision + 1),
        ..Default::default()
    }
    .update(i.db.as_ref())
    .await
    .unwrap();
    assert!(
        i.checked(MonitorStatus::Down).await.is_some(),
        "the second failure in a row of the same path"
    );
    assert_eq!(i.open_incidents().await, 1);
}

/// A success saved while a maintenance window covered the monitor (which the
/// detector ignored) does not break the run of failures around the window.
#[tokio::test]
async fn a_check_saved_during_maintenance_does_not_break_the_run() {
    use temps_entities::{
        status_page_maintenance_monitors, status_page_maintenances, status_page_monitors,
        status_pages,
    };
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    let now = Utc::now();
    let page = status_pages::ActiveModel {
        slug: Set("status".into()),
        title: Set("Status".into()),
        is_published: Set(true),
        theme: Set("light".into()),
        show_uptime_percentage: Set(true),
        show_response_times: Set(true),
        subscriptions_enabled: Set(false),
        subscription_sender_scoped: Set(false),
        password_version: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(i.db.as_ref())
    .await
    .unwrap();
    status_page_monitors::ActiveModel {
        status_page_id: Set(page.id),
        monitor_id: Set(i.monitor_id),
        display_name: Set("app".into()),
        position: Set(0),
        counts_unreachable: Set(false),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(i.db.as_ref())
    .await
    .unwrap();
    let window = status_page_maintenances::ActiveModel {
        status_page_id: Set(page.id),
        title: Set("Database upgrade".into()),
        starts_at: Set(now - Duration::minutes(25)),
        ends_at: Set(now - Duration::minutes(15)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(i.db.as_ref())
    .await
    .unwrap();
    status_page_maintenance_monitors::ActiveModel {
        maintenance_id: Set(window.id),
        monitor_id: Set(i.monitor_id),
    }
    .insert(i.db.as_ref())
    .await
    .unwrap();

    i.check("down", Some(REFUSED), 30).await;
    // Saved while the window was on; the detector ignored its completion.
    i.check("operational", None, 20).await;
    assert!(
        i.checked(MonitorStatus::Down).await.is_some(),
        "the second failure in a row outside the window"
    );
    assert_eq!(i.open_incidents().await, 1);
}

/// Judging a failed check reads none of the monitor's old partitions: they
/// stay locked here, and a query that so much as plans over one waits for it.
#[tokio::test]
async fn a_failed_check_leaves_the_old_partitions_alone() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    for days in [40, 20] {
        i.check("operational", None, days * 24 * 60).await;
    }
    let old =
        i.db.query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT chunk::text AS name \
             FROM show_chunks('status_checks', older_than => INTERVAL '10 days') AS chunk \
             ORDER BY chunk::text",
        ))
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get::<String>("", "name").unwrap())
        .collect::<Vec<_>>();
    assert_eq!(old.len(), 2, "one daily partition per old check: {old:?}");
    i.db.execute_unprepared(&format!("SELECT compress_chunk('{}')", old[0]))
        .await
        .unwrap();
    i.check("down", Some(REFUSED), 1).await;
    let second = i.check("down", Some(REFUSED), 0).await;

    let locked = i.db.begin().await.unwrap();
    for chunk in &old {
        locked
            .execute_unprepared(&format!("LOCK TABLE {chunk} IN ACCESS EXCLUSIVE MODE"))
            .await
            .unwrap();
    }
    let opened = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        i.service.process_check(
            i.monitor_id,
            Some(second),
            MonitorStatus::Down,
            Some(REFUSED.into()),
        ),
    )
    .await
    .expect("the check waited for an old partition")
    .unwrap();
    locked.rollback().await.unwrap();
    assert!(opened.is_some(), "the second failure in a row");
    assert_eq!(i.open_incidents().await, 1);
}

/// While an outage is open a failed check has nothing to confirm, so it does
/// not read the saved checks at all; also right after a restart.
#[tokio::test]
async fn a_failed_check_during_an_outage_reads_no_history() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    assert!(i.checked(MonitorStatus::Down).await.is_none());
    assert!(i.checked(MonitorStatus::Down).await.is_some());
    let third = i.check("down", Some(REFUSED), 0).await;

    let locked = i.db.begin().await.unwrap();
    locked
        .execute_unprepared("LOCK TABLE status_checks IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    for service in [i.service.clone(), i.restarted()] {
        let event = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            service.process_check(
                i.monitor_id,
                Some(third),
                MonitorStatus::Down,
                Some(REFUSED.into()),
            ),
        )
        .await
        .expect("the check read the saved history")
        .unwrap();
        assert!(event.is_none(), "{event:?}");
    }
    locked.rollback().await.unwrap();
    assert_eq!(i.open_incidents().await, 1);
}

/// A run of failures counts however long ago it began: a paused monitor saves
/// no checks, and its last failure is still the one before this one.
#[tokio::test]
async fn failures_on_both_sides_of_a_long_gap_are_in_a_row() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(3)).await;
    const DAY: i64 = 24 * 60;
    i.check("operational", None, 42 * DAY).await;
    i.check("down", Some(REFUSED), 41 * DAY).await;
    assert!(
        i.checked(MonitorStatus::Down).await.is_none(),
        "the second failure since the success"
    );
    assert!(
        i.checked(MonitorStatus::Down).await.is_some(),
        "the third failure, the first of them before the gap"
    );
    assert_eq!(i.open_incidents().await, 1);
}

/// Two checks saved at the same instant are ordered by id, so the one judged
/// first is not judged on the other.
#[tokio::test]
async fn a_check_of_the_same_instant_saved_after_the_judged_one_is_not_read() {
    let Some(i) = installation().await else {
        return;
    };
    i.set_failure_threshold(Some(2)).await;
    i.check("down", Some(REFUSED), 1).await;
    let judged = i.check("down", Some(REFUSED), 0).await;
    let later = i.check("operational", None, 0).await;
    assert!(later.id > judged.id);
    status_checks::Entity::update_many()
        .col_expr(
            status_checks::Column::CheckedAt,
            sea_orm::sea_query::Expr::value(judged.checked_at),
        )
        .filter(status_checks::Column::Id.eq(later.id))
        .exec(i.db.as_ref())
        .await
        .unwrap();
    assert!(i
        .service
        .process_check(
            i.monitor_id,
            Some(judged),
            MonitorStatus::Down,
            Some(REFUSED.into())
        )
        .await
        .unwrap()
        .is_some());
}

#[test]
fn the_recent_history_covers_the_intervals_of_a_run_and_at_least_a_day() {
    let every = |seconds: i32| status_monitors::Model {
        check_interval_seconds: seconds,
        ..super::tests::make_status_monitor_model(1, None)
    };
    assert_eq!(recent_history(&every(60), 10), Duration::days(1));
    // A daily check with a threshold of ten: its run spans ten days.
    assert_eq!(recent_history(&every(86_400), 10), Duration::days(20));
    // The interval has no upper limit.
    assert!(recent_history(&every(i32::MAX), 10) > Duration::days(365));
}
