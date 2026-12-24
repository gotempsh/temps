// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Adding a record next to what a Route 53 name already holds.

use super::*;

/// The record sets of a routing policy answer some resolvers each, so a match
/// in one of them, or a policy with a single one, is not in place.
#[tokio::test]
async fn a_routing_policy_is_refused_before_a_match_is_accepted() {
    for sets in [
        vec![
            weighted_rrset("app.example.com.", "blue", "203.0.113.1"),
            weighted_rrset("app.example.com.", "green", "203.0.113.1"),
        ],
        vec![weighted_rrset("app.example.com.", "blue", "203.0.113.1")],
    ] {
        let server = MockServer::start().await;
        mount_zone(&server).await;
        mount_page_at(&server, "app.example.com.", "A", page(&sets, None)).await;
        mount_change(&server, ResponseTemplate::new(200), 0).await;

        let error = create_mock_provider(&server)
            .add_record_keeping_existing("example.com", a_request("app", "203.0.113.1"))
            .await
            .unwrap_err();

        assert!(matches!(error, DnsError::RecordConflict { .. }), "{error}");
        assert!(error.to_string().contains("routing policy"), "{error}");
    }
}

/// A server error does not say whether the change was applied.
#[tokio::test]
async fn a_change_without_a_usable_answer_is_not_confirmed() {
    let server = apex_txt(&["\"site-verification=abc123\""]).await;
    mount_change(&server, ResponseTemplate::new(503), 1).await;

    let error = create_mock_provider(&server)
        .add_record_keeping_existing("example.com", txt_request("@", SPF))
        .await
        .unwrap_err();

    assert!(
        matches!(error, DnsError::WriteUnconfirmed { .. }),
        "{error}"
    );
}
