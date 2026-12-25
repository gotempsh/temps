// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An administrator who is also listed by the provider, with a display name
//! or in another case, is one mailbox and gets one message.

use super::*;

#[tokio::test]
async fn an_administrator_who_is_also_listed_gets_one_message() {
    let (attempt, told) = told_with_administrators(
        start_recording_smtp_server().await,
        &[
            "Ops <ops@example.test>",
            "OPS@example.test",
            "lead@example.test",
        ],
        &["ops@example.test"],
        WITHIN,
    )
    .await;
    assert_eq!(attempt.accepted, vec![SecurityDestinationId::Provider(1)]);
    assert!(attempt.partly.is_empty(), "{attempt:?}");
    assert_eq!(told, ["lead@example.test", "ops@example.test"]);
}
