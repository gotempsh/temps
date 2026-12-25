// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the mail server says decides whether a message is tried again: a
//! mailbox it does not know, or an address that is not one, is refused the
//! same way the second time and is asked for once.

use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;
use crate::services::tests::smtp_test_provider;
use crate::services::EmailDeliveryError;

/// A mail server that knows no mailbox: every recipient gets a permanent 550.
/// Returns its port and how many recipients it was asked about.
async fn start_smtp_server_knowing_nobody() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let count = count.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let _ = write.write_all(b"220 fake ESMTP\r\n").await;
                while let Ok(Some(line)) = lines.next_line().await {
                    let upper = line.to_ascii_uppercase();
                    let reply: &[u8] = if upper.starts_with("RCPT TO:") {
                        count.fetch_add(1, Ordering::SeqCst);
                        b"550 no such user\r\n"
                    } else if upper.starts_with("QUIT") {
                        let _ = write.write_all(b"221 bye\r\n").await;
                        break;
                    } else {
                        b"250 ok\r\n"
                    };
                    if write.write_all(reply).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, asked)
}

/// Without this a mailbox the server does not know was asked for twice at
/// once, and the dispatcher then asked for it again in every later round.
#[tokio::test]
async fn a_mailbox_the_server_does_not_know_is_asked_for_once() {
    let (port, asked) = start_smtp_server_knowing_nobody().await;
    let provider = smtp_test_provider(port, &[]).await;

    let sent = mail_each(
        &provider,
        vec!["gone@example.test".to_string()],
        WITHIN,
        &notice(),
    )
    .await;

    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert!(sent.accepted.is_empty());
    let refused = sent
        .into_outcome(1)
        .expect_err("a message nobody took is a failure");
    assert_eq!(outcome_of(&refused), DeliveryOutcome::GaveUp);
}

#[tokio::test]
async fn only_a_refusal_the_server_may_take_back_can_pass() {
    let notification = notice();
    let (port, _) = start_smtp_server_knowing_nobody().await;
    let unknown = smtp_test_provider(port, &[])
        .await
        .send_only_to(&notification, vec!["gone@example.test".to_string()])
        .await
        .unwrap_err();
    assert!(
        matches!(
            &unknown,
            NotificationError::EmailDelivery(EmailDeliveryError::AllRecipientsFailed {
                may_pass: false,
                ..
            })
        ),
        "{unknown:?}"
    );

    let not_an_address = smtp_test_provider(port, &[])
        .await
        .send_only_to(&notification, vec!["not an address".to_string()])
        .await
        .unwrap_err();
    assert_eq!(outcome_of(&not_an_address), DeliveryOutcome::GaveUp);

    // A server that cannot be reached may be back.
    let unreachable = smtp_test_provider(refused_smtp_port().await, &[])
        .await
        .send_only_to(&notification, vec!["ada@example.test".to_string()])
        .await
        .unwrap_err();
    assert!(
        matches!(
            &unreachable,
            NotificationError::EmailDelivery(EmailDeliveryError::AllRecipientsFailed {
                may_pass: true,
                ..
            })
        ),
        "{unreachable:?}"
    );
    assert_eq!(
        outcome_of(&unreachable),
        DeliveryOutcome::TryAgain { after: None }
    );
}
