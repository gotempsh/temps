// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::test_server::{Behaviour, SmtpStub};
use super::*;
use lettre::transport::smtp::client::TlsParametersBuilder;

/// Where a test expects the server to stall.
const SHORT: Duration = Duration::from_millis(500);

/// Every step may take long, so that a slow machine fails no test. Tests
/// shorten the one that stalls.
fn patient() -> SmtpLimits {
    let long = Duration::from_secs(20);
    SmtpLimits {
        address: long,
        open: long,
        message: long,
        courtesy: long,
        delivery: long * 3,
    }
}

fn mailer(stub: &SmtpStub, limits: SmtpLimits) -> SmtpMailer {
    SmtpMailer {
        host: "127.0.0.1".to_string(),
        port: stub.port,
        tls: Tls::None,
        credentials: None,
        limits,
    }
}

fn tls_parameters() -> lettre::transport::smtp::client::TlsParameters {
    TlsParametersBuilder::new("127.0.0.1".to_string())
        .dangerous_accept_invalid_certs(true)
        .build()
        .unwrap()
}

fn message_to(recipient: &str) -> Message {
    Message::builder()
        .from("temps@example.com".parse().unwrap())
        .to(recipient.parse().unwrap())
        .subject("Alert")
        .body("Something broke".to_string())
        .unwrap()
}

/// Fails instead of hanging when a step has no limit.
async fn within_test_limit<F: std::future::Future>(step: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(15), step)
        .await
        .expect("the delivery must give up on its own")
}

fn timed_out(result: Result<(), SmtpSendError>) -> DeliveryTimeout {
    match result {
        Err(SmtpSendError::TimedOut(timeout)) => timeout,
        other => panic!("expected a timeout, got {other:?}"),
    }
}

#[tokio::test]
async fn a_server_that_never_greets_times_out_once_for_all_recipients() {
    let stub = SmtpStub::start(&[Behaviour::Silent]).await;
    let mailer = mailer(
        &stub,
        SmtpLimits {
            open: SHORT,
            ..patient()
        },
    );
    let mut session = mailer.session();

    let first = timed_out(within_test_limit(session.send(&message_to("a@example.com"))).await);
    assert_eq!(first.activity, "connecting to");
    assert_eq!(first.limit, SHORT);
    assert!(!first.may_have_been_delivered);
    assert_eq!(
        first.destination,
        format!("SMTP server 127.0.0.1:{}", stub.port)
    );

    // The next recipient does not wait for the same silence again.
    let second = timed_out(within_test_limit(session.send(&message_to("b@example.com"))).await);
    assert_eq!(second, first);
    session.finish().await;
    assert_eq!(stub.connections(), 1);
    stub.wait_for_closed(1).await;
}

#[tokio::test]
async fn a_stalled_tls_handshake_times_out() {
    for (behaviour, tls) in [
        // SMTPS: the client speaks first and hears nothing back.
        (Behaviour::Silent, Tls::Wrapper(tls_parameters())),
        (Behaviour::StallInTls, Tls::Required(tls_parameters())),
        (Behaviour::StallInTls, Tls::Opportunistic(tls_parameters())),
    ] {
        let stub = SmtpStub::start(&[behaviour]).await;
        let mailer = SmtpMailer {
            tls,
            ..mailer(
                &stub,
                SmtpLimits {
                    open: SHORT,
                    ..patient()
                },
            )
        };
        let mut session = mailer.session();
        let timeout =
            timed_out(within_test_limit(session.send(&message_to("a@example.com"))).await);
        assert_eq!(timeout.activity, "connecting to", "{behaviour:?}");
        assert!(!timeout.may_have_been_delivered, "{behaviour:?}");
        assert!(stub.received().is_empty());
        stub.wait_for_closed(1).await;
    }
}

#[tokio::test]
async fn a_stalled_login_times_out_without_naming_the_credentials() {
    let stub = SmtpStub::start(&[Behaviour::StallOn("AUTH")]).await;
    let mailer = SmtpMailer {
        credentials: Some(Credentials::new("mailer".into(), "hunter2".into())),
        ..mailer(
            &stub,
            SmtpLimits {
                open: SHORT,
                ..patient()
            },
        )
    };
    let timeout =
        timed_out(within_test_limit(mailer.session().send(&message_to("a@example.com"))).await);
    assert!(!timeout.may_have_been_delivered);
    for text in [timeout.to_string(), format!("{timeout:?} {mailer:?}")] {
        assert!(!text.contains("hunter2"), "{text}");
    }
}

#[tokio::test]
async fn silence_after_the_message_is_reported_as_possibly_delivered() {
    let stub = SmtpStub::start(&[Behaviour::StallAfterMessage, Behaviour::Answer]).await;
    let mailer = mailer(
        &stub,
        SmtpLimits {
            message: SHORT,
            ..patient()
        },
    );
    let mut session = mailer.session();

    let timeout = timed_out(within_test_limit(session.send(&message_to("a@example.com"))).await);
    assert_eq!(timeout.activity, "sending the message to");
    assert!(
        timeout.may_have_been_delivered,
        "the server took the whole message"
    );
    assert_eq!(stub.received(), ["a@example.com"]);
    // The connection in an unknown state is closed, not written into again.
    stub.wait_for_closed(1).await;

    within_test_limit(session.send(&message_to("b@example.com")))
        .await
        .expect("the next recipient gets a new connection");
    session.finish().await;
    assert_eq!(stub.received(), ["a@example.com", "b@example.com"]);
    assert_eq!(stub.connections(), 2);
}

#[tokio::test]
async fn the_deadline_covers_every_recipient_together() {
    let stub = SmtpStub::start(&[Behaviour::StallOn("MAIL")]).await;
    let mailer = mailer(
        &stub,
        SmtpLimits {
            delivery: SHORT,
            ..patient()
        },
    );
    let mut session = mailer.session();

    // `message` alone would allow 20 seconds.
    let first = timed_out(within_test_limit(session.send(&message_to("a@example.com"))).await);
    assert_eq!(first.limit, SHORT, "the whole delivery ran out of time");

    let second = timed_out(within_test_limit(session.send(&message_to("b@example.com"))).await);
    assert!(
        !second.may_have_been_delivered,
        "nothing was sent for a recipient whose turn never came"
    );
    assert_eq!(stub.connections(), 1);
}

#[tokio::test]
async fn an_accepted_message_does_not_wait_for_a_silent_goodbye() {
    let stub = SmtpStub::start(&[Behaviour::StallOn("QUIT")]).await;
    let mailer = mailer(
        &stub,
        SmtpLimits {
            courtesy: SHORT,
            ..patient()
        },
    );
    let mut session = mailer.session();
    within_test_limit(session.send(&message_to("a@example.com")))
        .await
        .expect("the server accepted the message");
    within_test_limit(session.finish()).await;
    stub.wait_for_closed(1).await;
}

#[tokio::test]
async fn one_connection_serves_every_recipient_while_the_server_keeps_it() {
    let stub = SmtpStub::start(&[Behaviour::Answer]).await;
    let mailer = mailer(&stub, patient());
    let mut session = mailer.session();
    for recipient in ["a@example.com", "b@example.com"] {
        within_test_limit(session.send(&message_to(recipient)))
            .await
            .unwrap();
    }
    session.finish().await;
    assert_eq!(stub.connections(), 1);
    assert_eq!(stub.received(), ["a@example.com", "b@example.com"]);

    let stub = SmtpStub::start(&[Behaviour::CloseAfterMessage]).await;
    let mailer = SmtpMailer {
        port: stub.port,
        ..mailer
    };
    let mut session = mailer.session();
    for recipient in ["a@example.com", "b@example.com"] {
        within_test_limit(session.send(&message_to(recipient)))
            .await
            .expect("a connection closed between messages is replaced");
    }
    assert_eq!(stub.connections(), 2);
}

#[tokio::test]
async fn a_refused_recipient_does_not_stop_the_next_one() {
    let stub = SmtpStub::start(&[Behaviour::Answer]).await;
    let mailer = mailer(&stub, patient());
    let mut session = mailer.session();
    let refused = within_test_limit(session.send(&message_to("reject@example.com"))).await;
    assert!(
        matches!(refused, Err(SmtpSendError::Refused(_))),
        "an answer is not a timeout: {refused:?}"
    );
    within_test_limit(session.send(&message_to("b@example.com")))
        .await
        .unwrap();
    assert_eq!(stub.received(), ["b@example.com"]);
}
