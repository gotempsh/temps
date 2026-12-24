// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The second try at once is for a refusal that can pass. A message that
//! cannot be sent whenever it is tried, or whose server said how long to
//! wait, is sent to nobody twice.

use super::*;

#[tokio::test]
async fn only_a_refusal_that_can_pass_now_is_tried_again_at_once() {
    let tried = Mutex::new(Vec::new());
    let sent = send_to_each(
        [
            "busy@example.test",
            "never@example.test",
            "wait@example.test",
            "zoe@example.test",
        ]
        .map(String::from)
        .to_vec(),
        WITHIN,
        || Ok(()),
        |(), mailbox| {
            tried.lock().unwrap().push(mailbox.clone());
            async move {
                match mailbox.as_str() {
                    "busy@example.test" => Err(NotificationError::TransactionalUndelivered),
                    "never@example.test" => Err(NotificationError::EmailProviderNotInitialized),
                    "wait@example.test" => Err(NotificationError::CloudflareRejected {
                        to: mailbox,
                        status: 429,
                        body: String::new(),
                        retry_after: Some(std::time::Duration::from_secs(7)),
                    }),
                    _ => Ok(()),
                }
            }
        },
    )
    .await;

    let mut tried = tried.into_inner().unwrap();
    tried.sort();
    assert_eq!(
        tried,
        [
            "busy@example.test",
            "busy@example.test",
            "never@example.test",
            "wait@example.test",
            "zoe@example.test"
        ]
    );
    assert_eq!(sent.refused, 3);
    assert_eq!(sent.timed_out, 0);
    assert_eq!(
        sent.accepted,
        HashSet::from(["zoe@example.test".to_string()])
    );
}
