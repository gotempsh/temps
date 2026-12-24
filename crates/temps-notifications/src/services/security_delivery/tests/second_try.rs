// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The second try at once is for a refusal that can pass. A message that
//! cannot be sent whenever it is tried, or whose server asked for a long wait,
//! is sent to nobody twice.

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

/// A server that asks one recipient for a short wait gets it, and then the
/// message: the others have theirs, so nobody would send it later.
#[tokio::test]
async fn a_short_wait_a_server_asks_for_is_kept_before_the_second_try() {
    let asked = std::time::Duration::from_millis(600);
    let tried = Mutex::new(Vec::new());
    let sent = send_to_each(
        ["slow@example.test", "zoe@example.test"]
            .map(String::from)
            .to_vec(),
        WITHIN,
        || Ok(()),
        |(), mailbox| {
            let mut tried = tried.lock().unwrap();
            let first = !tried.iter().any(|(known, _)| *known == mailbox);
            tried.push((mailbox.clone(), std::time::Instant::now()));
            async move {
                if first && mailbox == "slow@example.test" {
                    return Err(NotificationError::CloudflareRejected {
                        to: mailbox,
                        status: 429,
                        body: String::new(),
                        retry_after: Some(asked),
                    });
                }
                Ok(())
            }
        },
    )
    .await;

    let times: Vec<_> = tried
        .into_inner()
        .unwrap()
        .into_iter()
        .filter(|(mailbox, _)| mailbox == "slow@example.test")
        .map(|(_, at)| at)
        .collect();
    assert_eq!(times.len(), 2);
    assert!(times[1] - times[0] >= asked, "{:?}", times[1] - times[0]);
    assert_eq!(sent.accepted.len(), 2);
    assert_eq!((sent.refused, sent.timed_out), (0, 0));
}

/// Recipients asked to wait at the same time wait together: one after the
/// other, a long list would run out of time before its last ones.
#[tokio::test]
async fn the_waits_a_server_asks_several_recipients_for_overlap() {
    let asked = std::time::Duration::from_secs(1);
    let tried = Mutex::new(HashSet::new());
    let started = std::time::Instant::now();
    let sent = send_to_each(
        (0..5).map(|n| format!("r{n}@example.test")).collect(),
        WITHIN,
        || Ok(()),
        |(), mailbox| {
            let first = tried.lock().unwrap().insert(mailbox.clone());
            async move {
                if first {
                    return Err(NotificationError::CloudflareRejected {
                        to: mailbox,
                        status: 429,
                        body: String::new(),
                        retry_after: Some(asked),
                    });
                }
                Ok(())
            }
        },
    )
    .await;

    assert_eq!(sent.accepted.len(), 5);
    let took = started.elapsed();
    assert!(took >= asked && took < asked * 4, "{took:?}");
}

/// Nobody was reached. One recipient the server refuses for good does not take
/// the next attempt away from another it is only busy for, whichever of them
/// it answers last.
#[tokio::test]
async fn a_refusal_for_good_does_not_end_the_attempts_for_the_others() {
    const BUSY: &str = "busy@example.test";
    const GONE: &str = "gone@example.test";
    for (order, outcome) in [
        (vec![BUSY, GONE], DeliveryOutcome::TryAgain { after: None }),
        (vec![GONE, BUSY], DeliveryOutcome::TryAgain { after: None }),
        (vec![GONE], DeliveryOutcome::GaveUp),
    ] {
        let tried = Mutex::new(HashSet::new());
        let sent = send_to_each(
            order.iter().map(ToString::to_string).collect(),
            WITHIN,
            || Ok(()),
            |(), mailbox| {
                // The server is away for the first tries.
                let away = tried.lock().unwrap().insert(mailbox.clone());
                async move {
                    if away || mailbox == BUSY {
                        Err(NotificationError::TransactionalUndelivered)
                    } else {
                        Err(NotificationError::EmailProviderNotInitialized)
                    }
                }
            },
        )
        .await;

        assert_eq!(sent.refused, order.len());
        let error = sent.into_outcome(1).expect_err("nobody was reached");
        assert_eq!(outcome_of(&error), outcome, "{order:?}");
    }
}
