// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Adding a record next to what an Azure DNS name already holds.

use super::*;

/// Azure returns TXT content as it is published, so quotes in it are data and
/// this value is not the SPF policy it would be without them.
#[tokio::test]
async fn quotes_in_a_txt_value_are_not_decoded_away() {
    let server = apex_txt(json!([{"value": [format!("\"{SPF}\"")]}]), Some("etag-1")).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let added = create_mock_provider(&server)
        .await
        .add_record_keeping_existing("example.com", txt_request("@", SPF))
        .await
        .unwrap();

    assert!(matches!(added, RecordAddition::Added(_)), "{added:?}");
}

/// A server error does not say whether the change was applied.
#[tokio::test]
async fn a_change_without_a_usable_answer_is_not_confirmed() {
    let server = apex_txt(
        json!([{"value": ["site-verification=abc123"]}]),
        Some("etag-1"),
    )
    .await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(504))
        .mount(&server)
        .await;

    let error = create_mock_provider(&server)
        .await
        .add_record_keeping_existing("example.com", txt_request("@", SPF))
        .await
        .unwrap_err();

    assert!(
        matches!(error, DnsError::WriteUnconfirmed { .. }),
        "{error}"
    );
}
