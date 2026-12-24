// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A failure event that names no environment.

use super::*;

/// A publisher that cannot read the environment still sends the failure,
/// with an empty name. The alarm used to take the name from the event and
/// read "Deployment 42 of shop/ failed", although the listener reads the
/// environment itself to check that it still exists. It names the
/// environment as that row does.
#[tokio::test]
async fn an_event_that_names_no_environment_still_raises_an_alarm_that_names_it() {
    let handled = handle(
        raising(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![deployment(
                    42,
                    Some(serde_json::json!({ "trigger": "manual" })),
                    Some(IMAGE_PULL_FAILURE),
                )]])
                .append_query_results([Vec::<notification_preferences::Model>::new()]),
        ),
        DeploymentFailedJob {
            environment_name: String::new(),
            ..failed_event(42)
        },
    )
    .await;

    assert_eq!(handled.outcome, DeploymentFailureAlarmOutcome::Raised);
    let [notification] = handled.notifications.as_slice() else {
        panic!("one notification: {:?}", handled.notifications);
    };
    assert_eq!(
        notification.title,
        "Deployment 42 of shop/production failed"
    );
    assert!(
        notification
            .message
            .contains("Deployment 42 of shop/production failed"),
        "{}",
        notification.message
    );
}
