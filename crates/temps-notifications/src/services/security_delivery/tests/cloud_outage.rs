// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Temps Cloud away for longer than its client's own three requests, then
//! back: its copy of a security notification is delivered, once.

use std::sync::atomic::Ordering;

use super::*;
use crate::services::cloud_retry::CloudRetries;

/// A service whose only approved destination is Temps Cloud, away for the
/// next `requests` requests, with `later_attempts` attempts a moment apart
/// and the approval still there for each.
fn service_with_cloud_away_for(
    requests: usize,
    later_attempts: usize,
) -> (NotificationService, Arc<MockManagedNotificationSender>) {
    let cloud = Arc::new(MockManagedNotificationSender::away_for(requests));
    let mut db =
        MockDatabase::new(sea_orm::DatabaseBackend::Postgres).append_query_results([vec![(
            approval(1, None),
            None::<notification_providers::Model>,
        )]]);
    for _ in 0..later_attempts {
        db = db.append_query_results([vec![approval(1, None)]]);
    }
    let mut service =
        service_with_managed_sender(Arc::new(db.into_connection()), encryption(), cloud.clone());
    service.cloud_retries = Arc::new(CloudRetries::new(
        vec![std::time::Duration::from_millis(5); later_attempts],
        WITHIN,
        8,
    ));
    (service, cloud)
}

#[tokio::test]
async fn temps_cloud_back_after_a_short_outage_gets_the_notification_once() {
    let (service, cloud) = service_with_cloud_away_for(4, 5);
    let notification = notice();

    let attempt = service
        .deliver_security_event(&notification, &HashSet::new(), WITHIN)
        .await
        .unwrap();
    assert_eq!(
        attempt.still_trying,
        vec![SecurityDestinationId::TempsCloud],
        "{attempt:?}"
    );
    assert!(attempt.accepted.is_empty(), "{attempt:?}");
    assert!(attempt.refused.is_empty(), "{attempt:?}");
    assert!(attempt.gave_up.is_empty(), "{attempt:?}");

    assert_eq!(
        service.cloud_retries.settled(&notification.id).await,
        Some(true)
    );
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 5);
    let delivered = cloud.requests.lock().unwrap();
    assert_eq!(delivered.len(), 1, "delivered once: {delivered:?}");
    assert!(cloud
        .pseudonym_inputs
        .lock()
        .unwrap()
        .iter()
        .all(|id| *id == notification.id));
}

/// The approval withdrawn while the copy waits: nothing more is sent.
#[tokio::test]
async fn a_withdrawn_approval_ends_the_attempts() {
    let cloud = Arc::new(MockManagedNotificationSender::away_for(1));
    let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([vec![(
            approval(1, None),
            None::<notification_providers::Model>,
        )]])
        .append_query_results([Vec::<security_notification_destinations::Model>::new()]);
    let mut service =
        service_with_managed_sender(Arc::new(db.into_connection()), encryption(), cloud.clone());
    service.cloud_retries = Arc::new(CloudRetries::new(
        vec![std::time::Duration::from_millis(5); 3],
        WITHIN,
        8,
    ));

    let notification = notice();
    let attempt = service
        .deliver_security_event(&notification, &HashSet::new(), WITHIN)
        .await
        .unwrap();
    assert_eq!(
        attempt.still_trying,
        vec![SecurityDestinationId::TempsCloud]
    );

    assert_eq!(
        service.cloud_retries.settled(&notification.id).await,
        Some(false)
    );
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 1);
    assert!(cloud.requests.lock().unwrap().is_empty());
}
