// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A monitor's failure threshold on a real database: incidents, alarms and notifications.

use super::upgrade_tests::{installation, Installation};
use super::*;

const REFUSED: &str = "TLS handshake failed: connection closed by peer";

/// What opening an outage sends today: the incident notification and the outage alarm.
const OUTAGE_NOTIFICATIONS: usize = 2;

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

    async fn checked(&self, status: MonitorStatus) -> Option<OutageEvent> {
        let message = status.is_outage().then(|| REFUSED.to_string());
        self.service
            .process_check(self.monitor_id, status, message)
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
    i.report("down", Some(REFUSED)).await;
    assert_eq!(
        i.open_incidents().await,
        0,
        "one failure through the event loop"
    );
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
