// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Send an alert's notification and say whether it reached anyone, so its
//! fire is not shown as sent when nothing was sent.

use temps_notifications::services::{NotificationOutcome, NotificationService};
use temps_notifications::types::Notification;

use super::error_alert_service::AlertDelivery;

/// Send `notification` and say what became of it.
pub async fn deliver_alert(
    notifications: &NotificationService,
    notification: Notification,
) -> AlertDelivery {
    let severity = notification.effective_severity();
    let destinations = notifications
        .notification_destination_count(&notification)
        .await
        .ok();
    let outcome = notifications
        .deliver_notification(notification)
        .await
        .map_err(|error| {
            tracing::error!("Failed to send error alert notification: {}", error);
            error.to_string()
        });
    delivery_of(outcome, destinations, severity.as_str())
}

/// The delivery an outcome amounts to. `destinations` is how many the
/// notification could reach (`None` when that could not be read); with none
/// configured that is the reason, whatever else went wrong.
pub fn delivery_of(
    outcome: Result<NotificationOutcome, String>,
    destinations: Option<usize>,
    severity: &str,
) -> AlertDelivery {
    match (outcome, destinations) {
        (Ok(NotificationOutcome::Delivered { .. }), _) => AlertDelivery::Sent,
        (_, Some(0)) => AlertDelivery::not_sent(format!(
            "No notification provider is configured for {severity} alerts"
        )),
        (Ok(NotificationOutcome::Throttled), _) => AlertDelivery::not_sent(
            "Held back: a notification for the same issue was sent moments ago",
        ),
        (Ok(NotificationOutcome::Undelivered), _) => AlertDelivery::not_sent(
            "No notification provider accepted it; the server log has each provider's error",
        ),
        (Err(error), _) => AlertDelivery::not_sent(format!("Sending failed: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn each_outcome_says_whether_it_was_sent_and_why_not() {
        let delivered = Ok(NotificationOutcome::Delivered { destinations: 2 });
        assert_eq!(
            delivery_of(delivered, Some(2), "error"),
            AlertDelivery::Sent
        );
        assert_eq!(
            delivery_of(Ok(NotificationOutcome::Undelivered), Some(0), "error"),
            AlertDelivery::not_sent("No notification provider is configured for error alerts")
        );
        assert_eq!(
            delivery_of(Err("database unavailable".into()), Some(0), "critical"),
            AlertDelivery::not_sent("No notification provider is configured for critical alerts")
        );
        assert_eq!(
            delivery_of(Ok(NotificationOutcome::Throttled), Some(1), "error"),
            AlertDelivery::not_sent(
                "Held back: a notification for the same issue was sent moments ago"
            )
        );
        assert!(matches!(
            delivery_of(Ok(NotificationOutcome::Undelivered), Some(1), "error"),
            AlertDelivery::NotSent { reason } if reason.starts_with("No notification provider accepted it")
        ));
        assert_eq!(
            delivery_of(Err("database unavailable".into()), None, "error"),
            AlertDelivery::not_sent("Sending failed: database unavailable")
        );
    }

    /// With no provider configured, an alert is not sent, and says so.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_alert_with_no_provider_configured_is_not_sent() {
        let test_db = temps_test_utils::setup_test_db().await;
        let service = NotificationService::new(
            test_db.connection_arc(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "alert-delivery-test",
            )),
        );
        let notification = Notification::new("TypeError: x is undefined", "A new error.");
        assert_eq!(
            deliver_alert(&service, notification).await,
            AlertDelivery::not_sent("No notification provider is configured for warning alerts")
        );
    }
}
