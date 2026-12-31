// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The channel each provider type delivers on, and what leaving a channel
//! out of a notification keeps it away from.

use super::*;
use temps_test_utils::TestDatabase;

/// A provider type that can be saved delivers on a channel: one added to
/// `SUPPORTED_PROVIDER_TYPES` without saying which would be left in by every
/// channel switch.
#[test]
fn every_supported_provider_type_delivers_on_a_channel() {
    for provider_type in SUPPORTED_PROVIDER_TYPES {
        assert!(
            notification_channel_of(provider_type).is_some(),
            "{provider_type} has no channel in notification_channel_of"
        );
    }
    assert_eq!(notification_channel_of("pager"), None);
}

/// Email is a channel, not a provider type: both the SMTP provider and
/// Cloudflare Email Sending deliver on it.
#[test]
fn the_email_channel_covers_every_provider_type_that_sends_email() {
    assert_eq!(
        provider_types_on(NotificationChannel::Email),
        ["email", "cloudflare"]
    );
    assert_eq!(provider_types_on(NotificationChannel::Slack), ["slack"]);
    assert_eq!(provider_types_on(NotificationChannel::Webhook), ["webhook"]);
    assert_eq!(
        provider_types_on(NotificationChannel::Telegram),
        [TELEGRAM_PROVIDER_TYPE]
    );
}

/// A notification that leaves the email channel out reaches neither the
/// SMTP provider nor the Cloudflare Email one its routes select, and still
/// reaches Slack.
#[tokio::test]
async fn leaving_the_email_channel_out_keeps_a_cloudflare_email_route_quiet() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        Err(error) => {
            let message = format!("{error:#}");
            if temps_test_utils::is_container_runtime_unavailable(&message) {
                eprintln!("Skipping Docker-dependent notification test: {message}");
                return;
            }
            panic!("Failed to set up notification test database: {message}");
        }
    };
    let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
        "notification-email-channel-test",
    ));
    let service = NotificationService::new(test_db.connection_arc(), encryption_service);
    service
        .add_provider(
            "Team Slack".to_string(),
            "slack".to_string(),
            serde_json::json!({
                "webhook_url": "https://hooks.slack.com/services/TEST/TEST/TEST",
                "channel": "#alerts"
            }),
            true,
        )
        .await
        .expect("the Slack provider is added");
    service
        .add_provider(
            "Incident email".to_string(),
            "email".to_string(),
            serde_json::json!({
                "smtp_host": "smtp.example.com",
                "smtp_port": 587,
                "username": "mailer",
                "password": "smtp-secret",
                "from_name": null,
                "from_address": "alerts@example.com",
                "to_addresses": ["ops@example.com"],
                "tls_mode": "Starttls",
                "starttls_required": true,
                "accept_invalid_certs": false
            }),
            true,
        )
        .await
        .expect("the SMTP provider is added");
    service
        .add_provider(
            "Cloudflare Email".to_string(),
            "cloudflare".to_string(),
            serde_json::json!({
                "account_id": "0123456789abcdef",
                "api_token": "token",
                "from_address": "alerts@example.com",
                "to_addresses": ["ops@example.com"],
            }),
            true,
        )
        .await
        .expect("the Cloudflare Email provider is added");
    let notification =
        Notification::new("Deployment failed", "body").with_priority(NotificationPriority::Normal);

    let reached = |excluded: Vec<&'static str>| {
        let service = &service;
        let notification = &notification;
        async move {
            service
                .get_enabled_providers(notification, &excluded)
                .await
                .expect("providers resolve")
                .len()
        }
    };
    assert_eq!(reached(Vec::new()).await, 3, "all three routed providers");
    assert_eq!(
        reached(provider_types_on(NotificationChannel::Email)).await,
        1,
        "with email left out only Slack is reached"
    );
    assert_eq!(
        reached(provider_types_on(NotificationChannel::Slack)).await,
        2,
        "with Slack left out both email providers are reached"
    );
}
