// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Adding a record next to what a Cloudflare name already holds.

use super::*;

const TARGET: &str = "dkim.example.net";

fn cname_request() -> DnsRecordRequest {
    DnsRecordRequest {
        name: "sel1._domainkey".into(),
        content: DnsRecordContent::CNAME {
            target: TARGET.into(),
        },
        ttl: Some(300),
        proxied: false,
    }
}

/// A zone whose lookups answer `existing`, and creates answer `created`.
async fn zone(existing: Vec<serde_json::Value>, created: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    mount_zone(
        &server,
        "example.com",
        vec![zone_json("zone-1", "example.com", "active")],
    )
    .await;
    let count = existing.len();
    Mock::given(method("GET"))
        .and(path("/zones/zone-1/dns_records"))
        .respond_with(ResponseTemplate::new(200).set_body_json(envelope(
            existing,
            json!({"page":1,"per_page":100,"count":count,"total_count":count,"total_pages":1}),
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/zones/zone-1/dns_records"))
        .respond_with(created)
        .mount(&server)
        .await;
    server
}

/// With proxying on, Cloudflare answers with its own addresses and nobody
/// sees the CNAME.
#[tokio::test]
async fn a_proxied_cname_is_not_in_place() {
    let mut record = record_json("theirs", "sel1._domainkey.example.com");
    record["type"] = json!("CNAME");
    record["content"] = json!(TARGET);
    record["proxied"] = json!(true);
    let server = zone(vec![record], ResponseTemplate::new(500)).await;

    let error = mock_provider(&server)
        .add_record_keeping_existing("example.com", cname_request())
        .await
        .unwrap_err();

    assert!(matches!(error, DnsError::RecordConflict { .. }), "{error}");
    assert!(error.to_string().contains("DNS only"), "{error}");
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
}

#[test]
fn quoted_txt_content_is_decoded_when_read() {
    for (stored, content) in [
        ("site-verification=abc123", "site-verification=abc123"),
        ("\"site-verification=abc123\"", "site-verification=abc123"),
        ("\"v=DKIM1; p=AB\" \"CD\"", "v=DKIM1; p=ABCD"),
        ("\"say \\\"hi\\\"\"", "say \"hi\""),
        // Bare content is taken as it is.
        ("say \"hi\"", "say \"hi\""),
        ("\"", "\""),
    ] {
        let read = CloudflareProvider::convert_cf_content(&dns::dns::DnsContent::TXT {
            content: stored.to_string(),
        });
        assert_eq!(
            read,
            Some(DnsRecordContent::TXT {
                content: content.to_string()
            }),
            "{stored}"
        );
    }
}

/// A server error does not say whether the record was created; a refusal does.
#[tokio::test]
async fn a_create_without_a_usable_answer_is_not_confirmed() {
    let refused = json!({
        "success": false, "messages": [], "result": null,
        "errors": [{"code": 81053, "message": "a record with that host already exists"}]
    });
    for (answer, confirmed) in [
        (ResponseTemplate::new(502), false),
        (ResponseTemplate::new(200).set_body_string("<html>"), false),
        (ResponseTemplate::new(400).set_body_json(refused), true),
    ] {
        let server = zone(vec![], answer).await;
        let error = mock_provider(&server)
            .add_record_keeping_existing("example.com", cname_request())
            .await
            .unwrap_err();
        assert_eq!(matches!(error, DnsError::ApiError(_)), confirmed, "{error}");
        assert_eq!(
            matches!(error, DnsError::WriteUnconfirmed { .. }),
            !confirmed,
            "{error}"
        );
    }
}
