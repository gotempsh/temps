// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::*;
use crate::services::tests::MockManagedNotificationSender;

const SOON: Duration = Duration::from_millis(5);
const WITHIN: Duration = Duration::from_secs(5);

fn provider(cloud: &Arc<MockManagedNotificationSender>) -> TempsCloudProvider {
    TempsCloudProvider {
        cloud: cloud.clone(),
        only_account: None,
    }
}

fn notice() -> Notification {
    Notification::new(
        "Administrator created or promoted",
        "Ada gave a user a role.",
    )
}

/// One attempt and `later_attempts` more, a moment apart.
pub(in crate::services) fn a_moment_apart(later_attempts: usize) -> RetryConfig {
    RetryConfig::new(later_attempts as u32 + 1)
        .with_base_delay(SOON)
        .with_max_delay(SOON)
}

fn retries(later_attempts: usize) -> CloudRetries {
    CloudRetries::new(a_moment_apart(later_attempts), WITHIN, MAX_WAITING)
}

async fn approved() -> StillReceives {
    StillReceives::Yes
}

/// Temps Cloud is away for one request more than its client makes by itself,
/// then back: the notification is accepted once, under one source ID, and
/// the attempt that started it does not wait for that.
#[tokio::test]
async fn a_copy_temps_cloud_could_not_take_is_delivered_once_when_it_is_back() {
    let cloud = Arc::new(MockManagedNotificationSender::away_for(4));
    let retries = retries(5);
    let notification = notice();

    let first = retries
        .send(&provider(&cloud), &notification, WITHIN, approved)
        .await;
    assert_eq!(first, DeliveryOutcome::StillTrying);
    assert_eq!(
        cloud.calls.load(Ordering::SeqCst),
        1,
        "one request, not the client's three"
    );

    assert_eq!(retries.settled(&notification.id).await, Some(true));
    assert_eq!(retries.settled(&notification.id).await, None);
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 5);
    assert_eq!(cloud.requests.lock().unwrap().len(), 1);
    assert_eq!(
        *cloud.pseudonym_inputs.lock().unwrap(),
        [notification.id],
        "every attempt sends the request prepared for the first, with its one source ID"
    );
}

/// Accepted at once: nothing waits, nothing is sent again.
#[tokio::test]
async fn a_copy_temps_cloud_accepts_is_sent_once() {
    let cloud = Arc::new(MockManagedNotificationSender::away_for(0));
    let retries = retries(5);
    let notification = notice();

    let first = retries
        .send(&provider(&cloud), &notification, WITHIN, approved)
        .await;
    assert_eq!(first, DeliveryOutcome::Accepted);
    assert_eq!(retries.settled(&notification.id).await, None);
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 1);
}

/// A refusal will not pass by waiting.
#[tokio::test]
async fn a_refused_copy_is_not_sent_again() {
    let cloud = Arc::new(MockManagedNotificationSender::failing());
    let retries = retries(5);
    let notification = notice();

    let first = retries
        .send(&provider(&cloud), &notification, WITHIN, approved)
        .await;
    assert_eq!(first, DeliveryOutcome::GaveUp);
    assert_eq!(retries.settled(&notification.id).await, None);
    assert!(cloud.requests.lock().unwrap().is_empty());
    assert_eq!(cloud.pseudonym_inputs.lock().unwrap().len(), 1);
}

/// An outage that outlasts the attempts ends them.
#[tokio::test]
async fn the_attempts_end() {
    let cloud = Arc::new(MockManagedNotificationSender::away_for(usize::MAX));
    let retries = retries(3);
    let notification = notice();

    let first = retries
        .send(&provider(&cloud), &notification, WITHIN, approved)
        .await;
    assert_eq!(first, DeliveryOutcome::StillTrying);
    assert_eq!(retries.settled(&notification.id).await, Some(false));
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 4);
    assert!(cloud.requests.lock().unwrap().is_empty());
}

/// An administrator who takes Temps Cloud away while a copy waits for it
/// ends the attempts; a moment in which that cannot be read costs one.
#[tokio::test]
async fn nothing_is_sent_once_temps_cloud_no_longer_receives() {
    for (answers, requests_made, delivered) in [
        (vec![StillReceives::No], 1, 0),
        (vec![StillReceives::Unknown, StillReceives::Yes], 2, 1),
    ] {
        let cloud = Arc::new(MockManagedNotificationSender::away_for(1));
        let retries = retries(answers.len());
        let answers = Arc::new(std::sync::Mutex::new(answers.into_iter()));
        let still_receives = move || {
            let answer = answers.lock().unwrap().next();
            async move { answer.unwrap_or(StillReceives::No) }
        };

        let notification = notice();
        let first = retries
            .send(&provider(&cloud), &notification, WITHIN, still_receives)
            .await;
        assert_eq!(first, DeliveryOutcome::StillTrying);
        assert_eq!(
            retries.settled(&notification.id).await,
            Some(delivered == 1)
        );
        assert_eq!(cloud.calls.load(Ordering::SeqCst), requests_made);
        assert_eq!(cloud.requests.lock().unwrap().len(), delivered);
    }
}

/// Room for one notification, whose next attempt is far away.
fn one_waiting() -> Arc<CloudRetries> {
    Arc::new(CloudRetries::new(
        RetryConfig::new(2).with_base_delay(Duration::from_secs(10)),
        WITHIN,
        1,
    ))
}

/// Ask what became of `notification`, as the dispatcher does at once, in a
/// task that has begun to wait for it.
async fn asked(
    retries: &Arc<CloudRetries>,
    notification: &Notification,
) -> JoinHandle<Option<bool>> {
    let (retries, id) = (retries.clone(), notification.id.clone());
    let asker = tokio::spawn({
        let retries = retries.clone();
        async move { retries.settled(&id).await }
    });
    while !retries.waiting.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    asker
}

/// What waits is bounded: one more is given up at its first failure, also
/// while somebody is asking what becomes of those that wait.
#[tokio::test]
async fn one_more_copy_than_may_wait_is_given_up() {
    let cloud = Arc::new(MockManagedNotificationSender::away_for(usize::MAX));
    for asking in [false, true] {
        let retries = one_waiting();
        let notification = notice();
        let first = retries
            .send(&provider(&cloud), &notification, WITHIN, approved)
            .await;
        assert_eq!(first, DeliveryOutcome::StillTrying);
        let _asker = if asking {
            Some(asked(&retries, &notification).await)
        } else {
            None
        };
        let second = retries
            .send(&provider(&cloud), &notice(), WITHIN, approved)
            .await;
        assert_eq!(second, DeliveryOutcome::GaveUp, "asking: {asking}");
    }
}

/// Whoever asked stops asking, as when the server shuts down: the attempts
/// stop with it and leave their room to the next notification.
#[tokio::test]
async fn the_attempts_stop_when_nobody_waits_for_them_any_more() {
    let cloud = Arc::new(MockManagedNotificationSender::away_for(usize::MAX));
    let retries = one_waiting();
    let notification = notice();
    let first = retries
        .send(&provider(&cloud), &notification, WITHIN, approved)
        .await;
    assert_eq!(first, DeliveryOutcome::StillTrying);
    let asker = asked(&retries, &notification).await;
    assert_eq!(retries.room.available_permits(), 0);

    asker.abort();
    let room = tokio::time::timeout(Duration::from_secs(2), retries.room.acquire()).await;
    assert!(room.is_ok(), "the attempts went on");
}

/// The instance is linked to another account while a copy waits: what
/// happened under the first account is not sent to the second.
#[tokio::test]
async fn a_copy_waiting_while_the_instance_is_linked_again_is_not_sent() {
    let cloud = Arc::new(MockManagedNotificationSender::away_for(1));
    let retries = retries(3);
    let notification = notice();
    let linked_again = cloud.clone();
    let still_receives = move || {
        linked_again.link_again();
        approved()
    };

    let first = retries
        .send(&provider(&cloud), &notification, WITHIN, still_receives)
        .await;
    assert_eq!(first, DeliveryOutcome::StillTrying);
    assert_eq!(retries.settled(&notification.id).await, Some(false));
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 1);
    assert!(cloud.requests.lock().unwrap().is_empty());
}

/// The attempts span a short outage and stay within a couple of minutes.
#[test]
fn the_attempts_span_a_short_outage_and_no_more() {
    let attempts = attempts();
    let waits: Vec<u64> = (0..attempts.max_attempts - 1)
        .map(|made| attempts.compute_delay(made).as_secs())
        .collect();
    assert_eq!(waits, [2, 4, 8, 16, 30]);
    let longest = Duration::from_secs(waits.iter().sum()) + ATTEMPT_TIMEOUT * attempts.max_attempts;
    assert!(longest <= Duration::from_secs(180), "{longest:?}");
}
