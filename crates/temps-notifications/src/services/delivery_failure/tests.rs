// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What real failed sends come to: against a local server for the senders
//! that can be pointed at one, and from the typed error for the others.

use super::*;
use crate::delivery::{DeliveryTimeout, HttpLimits};
use crate::security_events::destinations::{SecurityDeliveryAttempt, SecurityDestinationId};
use crate::services::security_delivery::outcome_at;
use crate::services::{
    CloudNotificationError, CloudflareProvider, NotificationProvider, SlackProvider,
    WebhookProvider,
};
use crate::telegram::TelegramProvider;
use crate::types::Notification;
use std::time::Duration;
use temps_core::retry::RetryConfig;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const WEBHOOK: SecurityDestinationId = SecurityDestinationId::Provider(2);

fn webhook(url: String) -> WebhookProvider {
    WebhookProvider {
        url,
        method: "POST".to_string(),
        headers: Default::default(),
        timeout_secs: 1,
    }
}

fn client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .expect("client")
}

async fn answering(response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

async fn requests(server: &MockServer) -> usize {
    server.received_requests().await.expect("recorded").len()
}

/// The webhook has the request and answers after the time limit the provider
/// is configured with, long before the limit the delivery gives it. That is a
/// destination that did not answer in time, which may have the notification,
/// and not one that refused it and can be sent it again.
#[tokio::test]
async fn a_webhook_that_answers_after_its_own_time_limit_did_not_answer_in_time() {
    let server = answering(ResponseTemplate::new(200).set_delay(Duration::from_secs(3))).await;
    let error = webhook(server.uri())
        .send_with_client(
            &client(Duration::from_millis(200)),
            &Notification::new("t", "m"),
        )
        .await
        .expect_err("the request timed out");
    assert_eq!(requests(&server).await, 1, "the webhook has the request");

    let outcome = outcome_at(WEBHOOK, Duration::from_secs(30), Err(error));
    assert_eq!(outcome, DeliveryOutcome::TimedOut);
    let mut attempt = SecurityDeliveryAttempt::default();
    attempt.record(WEBHOOK, outcome);
    assert_eq!(attempt.timed_out, [WEBHOOK]);
    assert!(attempt.refused.is_empty(), "{attempt:?}");
}

/// Nothing listens: no request left, so sending again repeats nothing.
#[tokio::test]
async fn a_webhook_that_could_not_be_connected_to_is_tried_again() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    drop(listener);
    let error = webhook(url)
        .send_with_client(
            &client(Duration::from_secs(5)),
            &Notification::new("t", "m"),
        )
        .await
        .expect_err("nothing listens");
    assert_eq!(
        outcome_of(&error),
        DeliveryOutcome::TryAgain { after: None },
        "{error}"
    );
}

/// The destination takes the connection and never answers the TLS handshake.
/// The time to connect runs out before the request's own does, so this is
/// known to be a request that was never sent.
#[tokio::test]
async fn a_connection_never_made_in_time_is_a_request_not_sent() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let url = format!("https://{}", listener.local_addr().expect("address"));
    let client = HttpLimits::with_request(Duration::from_secs(1))
        .client_builder()
        .build()
        .expect("client");
    let error = webhook(url)
        .send_with_client(&client, &Notification::new("t", "m"))
        .await
        .expect_err("no connection is made");
    assert_eq!(
        outcome_of(&error),
        DeliveryOutcome::TryAgain { after: None },
        "{error}"
    );
}

/// Cloudflare says how long to wait, and is not asked sooner.
#[tokio::test]
async fn the_wait_cloudflare_asks_for_is_kept() {
    let server = answering(ResponseTemplate::new(429).insert_header("Retry-After", "7")).await;
    let cloudflare = CloudflareProvider {
        account_id: "account".to_string(),
        api_token: "token".to_string(),
        from_address: "temps@example.test".to_string(),
        from_name: None,
        to_addresses: vec!["ops@example.test".to_string()],
        api_base: Some(server.uri()),
    };
    let error = cloudflare
        .send(&Notification::new("t", "m"))
        .await
        .expect_err("not a success");
    assert_eq!(
        outcome_of(&error),
        DeliveryOutcome::TryAgain {
            after: Some(Duration::from_secs(7))
        },
        "{error}"
    );
}

#[tokio::test]
async fn a_webhooks_answer_decides_whether_it_is_asked_again() {
    for (response, outcome) in [
        (ResponseTemplate::new(401), DeliveryOutcome::GaveUp),
        (ResponseTemplate::new(404), DeliveryOutcome::GaveUp),
        (
            ResponseTemplate::new(503),
            DeliveryOutcome::TryAgain { after: None },
        ),
        (
            ResponseTemplate::new(429).insert_header("Retry-After", "7"),
            DeliveryOutcome::TryAgain {
                after: Some(Duration::from_secs(7)),
            },
        ),
        (
            // A date is not read as a wait.
            ResponseTemplate::new(503)
                .insert_header("Retry-After", "Fri, 01 Jan 2100 00:00:00 GMT"),
            DeliveryOutcome::TryAgain { after: None },
        ),
    ] {
        let server = answering(response).await;
        let error = webhook(server.uri())
            .send_with_client(
                &client(Duration::from_secs(5)),
                &Notification::new("t", "m"),
            )
            .await
            .expect_err("not a success");
        assert_eq!(outcome_of(&error), outcome, "{error}");
    }
}

#[tokio::test]
async fn a_slack_webhook_is_read_the_same_way() {
    let slack = |server: &MockServer| SlackProvider {
        webhook_url: server.uri(),
        channel: None,
    };
    let notification = Notification::new("t", "m");

    let slow = answering(ResponseTemplate::new(200).set_delay(Duration::from_secs(3))).await;
    let error = slack(&slow)
        .send_with_client(&client(Duration::from_millis(200)), &notification)
        .await
        .expect_err("the request timed out");
    assert_eq!(
        outcome_of(&error.into()),
        DeliveryOutcome::TimedOut,
        "its own time limit"
    );

    for (response, outcome) in [
        (ResponseTemplate::new(404), DeliveryOutcome::GaveUp),
        (
            ResponseTemplate::new(429).insert_header("Retry-After", "30"),
            DeliveryOutcome::TryAgain {
                after: Some(Duration::from_secs(30)),
            },
        ),
    ] {
        let server = answering(response).await;
        let error = slack(&server)
            .send_with_client(&client(Duration::from_secs(5)), &notification)
            .await
            .expect_err("not a success");
        assert_eq!(outcome_of(&error.into()), outcome);
    }
}

fn telegram(server: &MockServer) -> TelegramProvider {
    TelegramProvider {
        bot_token: "123456789:AAExampleSecretToken_value-01".to_string(),
        chat_id: "123".to_string(),
        message_thread_id: None,
        api_base: Some(server.uri()),
    }
}

fn quick_retry() -> RetryConfig {
    RetryConfig::new(3)
        .with_base_delay(Duration::from_millis(1))
        .with_max_delay(Duration::from_secs(10))
}

/// Telegram's sender makes three attempts of its own for a server error.
/// What it returns then is final: started again by the dispatcher's three
/// attempts, one notification would be nine requests.
#[tokio::test]
async fn telegram_out_of_its_own_attempts_is_not_started_again() {
    let server = answering(ResponseTemplate::new(500).set_body_json(serde_json::json!({
        "ok": false, "error_code": 500, "description": "Internal Server Error",
    })))
    .await;
    let error = telegram(&server)
        .send_message(
            &Notification::new("t", "m"),
            &quick_retry(),
            HttpLimits::default(),
        )
        .await
        .expect_err("a server error");
    assert_eq!(requests(&server).await, 3, "its own attempts");
    assert_eq!(outcome_of(&error.into()), DeliveryOutcome::GaveUp);
}

/// Telegram asks for a longer wait than its sender allows itself and the
/// sender stops. Asking again a second later is what Telegram said not to do.
#[tokio::test]
async fn telegram_asking_for_a_long_wait_is_not_asked_again() {
    let server = answering(ResponseTemplate::new(429).set_body_json(serde_json::json!({
        "ok": false,
        "error_code": 429,
        "description": "Too Many Requests: retry after 60",
        "parameters": {"retry_after": 60},
    })))
    .await;
    let error = telegram(&server)
        .send_message(
            &Notification::new("t", "m"),
            &quick_retry(),
            HttpLimits::default(),
        )
        .await
        .expect_err("rate limited");
    assert_eq!(requests(&server).await, 1);
    assert_eq!(outcome_of(&error.into()), DeliveryOutcome::GaveUp);
}

#[test]
fn a_telegram_request_that_may_have_arrived_is_not_known_to_have_failed() {
    let request = |failure| {
        NotificationError::Telegram(TelegramError::Request {
            chat_id: "123".to_string(),
            reason: "the request failed".to_string(),
            failure,
        })
    };
    for failure in [RequestFailure::TimedOut, RequestFailure::Interrupted] {
        assert_eq!(outcome_of(&request(failure)), DeliveryOutcome::TimedOut);
    }
    // Not connected: its sender already tried that again.
    assert_eq!(
        outcome_of(&request(RequestFailure::NotSent)),
        DeliveryOutcome::GaveUp
    );
}

/// Which provider ran out of time, and whether it may have the message, decide.
#[test]
fn a_timeout_is_sent_again_only_when_nothing_arrived_and_nobody_else_retries() {
    let timeout = |provider_type: &str, may_have_been_delivered| {
        NotificationError::DeliveryTimeout(DeliveryTimeout {
            provider_id: None,
            provider_type: provider_type.to_string(),
            activity: "connecting to",
            destination: "the destination".to_string(),
            limit: Duration::from_secs(10),
            may_have_been_delivered,
        })
    };
    let providers = [
        ("email", DeliveryOutcome::TryAgain { after: None }),
        ("cloudflare", DeliveryOutcome::TryAgain { after: None }),
        ("webhook", DeliveryOutcome::TryAgain { after: None }),
        ("slack", DeliveryOutcome::TryAgain { after: None }),
        (TELEGRAM_PROVIDER_TYPE, DeliveryOutcome::GaveUp),
        (CLOUD_PROVIDER_TYPE, DeliveryOutcome::GaveUp),
    ];
    for (provider, not_sent) in providers {
        assert_eq!(
            outcome_of(&timeout(provider, false)),
            not_sent,
            "{provider}"
        );
        assert_eq!(
            outcome_of(&timeout(provider, true)),
            DeliveryOutcome::TimedOut,
            "{provider}"
        );
    }
}

#[test]
fn senders_without_attempts_of_their_own_leave_the_next_one_to_the_dispatcher() {
    let all_refused = |may_pass| {
        NotificationError::EmailDelivery(EmailDeliveryError::AllRecipientsFailed {
            smtp_host: "smtp.example.test".to_string(),
            smtp_port: 587,
            tls_mode: "Starttls".to_string(),
            attempted: 1,
            failures: "1 SMTP delivery failure(s)".to_string(),
            may_pass,
        })
    };
    assert_eq!(
        outcome_of(&all_refused(true)),
        DeliveryOutcome::TryAgain { after: None }
    );
    // Refused for good, as an unknown mailbox or a rejected sign-in is: the
    // dispatcher does not send the same message again.
    assert_eq!(outcome_of(&all_refused(false)), DeliveryOutcome::GaveUp);
    // The Temps Cloud client makes its own attempts, and a security
    // notification's copy is sent again by `cloud_retry`, not from an error.
    for failure in [
        CloudNotificationError::Delivery,
        CloudNotificationError::Unavailable,
    ] {
        assert_eq!(
            outcome_of(&NotificationError::Cloud(failure)),
            DeliveryOutcome::GaveUp
        );
    }
    assert_eq!(
        outcome_of(&NotificationError::ConfigDecryption {
            provider_id: Some(4),
            reason: "the stored configuration cannot be read".to_string(),
        }),
        DeliveryOutcome::GaveUp
    );
}

/// Telegram and Temps Cloud make attempts of their own, so [`outcome_of`] calls
/// their failures final. Sending the alert again hours later is another matter.
#[test]
fn only_what_somebody_has_to_change_is_refused_for_good() {
    let telegram = |status| {
        NotificationError::Telegram(TelegramError::Rejected {
            chat_id: "1".to_string(),
            status,
            description: "refused".to_string(),
            guidance: String::new(),
        })
    };
    let request = |failure| {
        NotificationError::Telegram(TelegramError::Request {
            chat_id: "1".to_string(),
            reason: "failed".to_string(),
            failure,
        })
    };
    let webhook = |status| NotificationError::WebhookRejected {
        status,
        body: String::new(),
        retry_after: None,
    };
    for error in [
        telegram(401),
        telegram(400),
        webhook(401),
        webhook(404),
        webhook(422),
        NotificationError::Cloud(CloudNotificationError::Delivery),
        NotificationError::Cloud(CloudNotificationError::LinkReplaced),
        NotificationError::ConfigDecryption {
            provider_id: Some(4),
            reason: "the stored configuration cannot be read".to_string(),
        },
    ] {
        assert!(refused_for_good(&error), "{error:?}");
    }
    for error in [
        telegram(429),
        telegram(502),
        webhook(429),
        webhook(503),
        request(RequestFailure::NotSent),
        request(RequestFailure::Interrupted),
        NotificationError::Cloud(CloudNotificationError::Unavailable),
        NotificationError::CloudflareNoRecipients,
    ] {
        assert!(!refused_for_good(&error), "{error:?}");
    }
    for provider in ["webhook", TELEGRAM_PROVIDER_TYPE, CLOUD_PROVIDER_TYPE] {
        for may_have_been_delivered in [false, true] {
            let timeout = NotificationError::DeliveryTimeout(DeliveryTimeout {
                provider_id: Some(3),
                provider_type: provider.to_string(),
                activity: "connecting to",
                destination: "the destination".to_string(),
                limit: Duration::from_secs(10),
                may_have_been_delivered,
            });
            assert!(!refused_for_good(&timeout), "{provider}");
        }
    }
}
