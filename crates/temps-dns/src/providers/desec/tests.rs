// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use serde_json::json;
use wiremock::{
    matchers::{body_json, header, method, path, query_param},
    Mock, MockServer, ResponseTemplate,
};

fn credentials() -> DeSecCredentials {
    DeSecCredentials {
        api_token: "test-token".to_string(),
    }
}

fn domain_json(name: &str) -> serde_json::Value {
    json!({"name": name, "minimum_ttl": 60})
}

fn rrset_json(subname: &str, records: &[&str]) -> serde_json::Value {
    json!({"domain":"example.com", "subname":subname, "name":format!("{subname}.example.com."), "type":"TXT", "records":records, "ttl":300})
}

/// What deSEC answers, with `400 Bad Request`, to a POST of an RRset
/// whose subname and type are taken.
const DESEC_RRSET_EXISTS: &str =
    "Another RRset with the same subdomain and type exists for this domain. (Try modifying it.)";

fn provider(server: &MockServer) -> DeSecProvider {
    DeSecProvider::with_base_url(credentials(), &server.uri()).unwrap()
}

/// Fail the test if the provider sends any write.
async fn refuse_writes(server: &MockServer) {
    for write in ["POST", "PUT", "PATCH", "DELETE"] {
        Mock::given(method(write))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(server)
            .await;
    }
}

#[test]
fn parses_zone_names_and_record_ids_safely() {
    assert_eq!(
        DeSecProvider::to_subname("_acme-challenge.www.example.com.", "example.com").unwrap(),
        "_acme-challenge.www"
    );
    assert_eq!(
        DeSecProvider::to_subname("_acme-challenge.api", "example.com").unwrap(),
        "_acme-challenge.api"
    );
    assert_eq!(
        DeSecProvider::to_subname("_temps-owned-a.app", "example.com").unwrap(),
        "_temps-owned-a.app"
    );
    assert_eq!(DeSecProvider::to_subname("@", "example.com").unwrap(), "");
    assert_eq!(
        DeSecProvider::to_subname("outside.test", "example.com").unwrap(),
        "outside.test"
    );
    assert!(DeSecProvider::to_subname("outside.test.", "example.com").is_err());
    let id = DeSecProvider::record_id("_acme-challenge", "TXT", "token|with|separators");
    assert_eq!(
        DeSecProvider::parse_record_id(&id).unwrap(),
        (
            "_acme-challenge".into(),
            "TXT".into(),
            "token|with|separators".into()
        )
    );
}

#[test]
fn a_non_ascii_name_is_a_subname_and_never_splits_inside_a_character() {
    // The zone suffix is 12 bytes long, and 12 bytes from the end of this
    // name is the middle of the two-byte `é`.
    assert_eq!(
        DeSecProvider::to_subname("caf\u{e9}-eu.example", "example.com").unwrap(),
        "caf\u{e9}-eu.example"
    );
    assert_eq!(
        DeSecProvider::to_subname("caf\u{e9}.Example.COM.", "example.com").unwrap(),
        "caf\u{e9}"
    );
}

#[test]
fn honors_de_sec_minimum_ttl_without_losing_existing_ttl() {
    assert_eq!(
        DeSecProvider::effective_ttl(Some(3600), Some(300), None, DEFAULT_TTL),
        3600
    );
    assert_eq!(
        DeSecProvider::effective_ttl(Some(60), Some(300), None, DEFAULT_TTL),
        300
    );
    assert_eq!(
        DeSecProvider::effective_ttl(Some(60), None, Some(120), DEFAULT_TTL),
        120
    );
    assert_eq!(
        DeSecProvider::effective_ttl(None, None, None, DEFAULT_TTL),
        DEFAULT_TTL
    );
    assert_eq!(
        DeSecProvider::effective_ttl(None, Some(120), None, DEFAULT_TTL),
        DEFAULT_TTL
    );
}

#[test]
fn canonical_record_values_match_provider_normalization() {
    assert_eq!(
        DeSecProvider::canonical_value("AAAA", "2001:0db8:0:0::1"),
        DeSecProvider::canonical_value("AAAA", "2001:db8::1")
    );
}

#[test]
fn parses_both_retry_after_formats() {
    assert_eq!(
        DeSecProvider::parse_retry_after("2"),
        Some(Duration::from_secs(2))
    );
    let future = (chrono::Utc::now() + chrono::Duration::seconds(2)).to_rfc2822();
    assert!(DeSecProvider::parse_retry_after(&future).is_some());
}

#[test]
fn encodes_and_decodes_desec_txt_presentation() {
    let raw = "challenge value \"quoted\"";
    let encoded = DeSecProvider::format_content(&DnsRecordContent::TXT {
        content: raw.to_string(),
    });
    assert_eq!(encoded, "\"challenge value \\\"quoted\\\"\"");
    assert_eq!(
        DeSecProvider::parse_content(DnsRecordType::TXT, &encoded),
        Some(DnsRecordContent::TXT {
            content: raw.to_string()
        })
    );
}

#[tokio::test]
async fn zone_lookup_uses_desec_responsible_zone_query_and_auth_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "_acme-challenge.app.example.com"))
        .and(header("authorization", "Token test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .expect(1)
        .mount(&server)
        .await;
    let result = provider(&server)
        .get_zone("_acme-challenge.app.example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.name, "example.com");
    assert_eq!(result.metadata["minimum_ttl"], "60");
}

#[tokio::test]
async fn creates_acme_value_without_overwriting_existing_rrset() {
    let server = MockServer::start().await;
    let rrset_path = "/domains/example.com/rrsets/_acme-challenge/TXT/";
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(rrset_path))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(rrset_json("_acme-challenge", &["\"existing-challenge\""])),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH")).and(path(rrset_path))
        .and(body_json(json!({"subname":"_acme-challenge","type":"TXT","records":["\"existing-challenge\"", "\"new-challenge\""],"ttl":300})))
        .respond_with(ResponseTemplate::new(200)).expect(1).mount(&server).await;
    let provider = provider(&server);
    let record = provider
        .create_record(
            "example.com",
            DnsRecordRequest {
                name: "_acme-challenge".into(),
                content: DnsRecordContent::TXT {
                    content: "new-challenge".into(),
                },
                ttl: None,
                proxied: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        record.content,
        DnsRecordContent::TXT {
            content: "new-challenge".into()
        }
    );
}

#[tokio::test]
async fn create_of_a_new_rrset_raises_the_ttl_to_the_zone_minimum() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![json!({
            "name": "example.com",
            "minimum_ttl": 3600
        })]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/_acme-challenge.api/TXT/"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .and(body_json(json!({
            "subname": "_acme-challenge.api",
            "type": "TXT",
            "records": ["\"challenge\""],
            "ttl": 3600
        })))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&server)
        .await;

    let record = provider(&server)
        .create_record(
            "example.com",
            DnsRecordRequest {
                name: "_acme-challenge.api".into(),
                content: DnsRecordContent::TXT {
                    content: "challenge".into(),
                },
                ttl: Some(120),
                proxied: false,
            },
        )
        .await
        .unwrap();

    assert_eq!(record.ttl, 3600);
    assert_eq!(record.name, "_acme-challenge.api");
}

/// The ID a create returns lets its caller delete that value later, so a
/// value that was already there (another ACME client's, an operator's)
/// is refused instead of handed over.
#[tokio::test]
async fn create_of_a_value_already_present_is_a_conflict_and_writes_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/_acme-challenge/TXT/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(rrset_json(
            "_acme-challenge",
            &["\"another-clients-challenge\"", "\"shared-value\""],
        )))
        .expect(1)
        .mount(&server)
        .await;
    refuse_writes(&server).await;

    let error = provider(&server)
        .create_record(
            "example.com",
            DnsRecordRequest {
                name: "_acme-challenge".into(),
                content: DnsRecordContent::TXT {
                    content: "shared-value".into(),
                },
                ttl: Some(120),
                proxied: false,
            },
        )
        .await
        .expect_err("a value temps did not add must not be returned as created");

    assert!(
        matches!(
            &error,
            DnsError::RecordConflict { domain, name, record_type, .. }
                if domain == "example.com" && name == "_acme-challenge" && record_type == "TXT"
        ),
        "{error:?}"
    );
}

/// The TTL is a property of the whole RRset, so a value added next to
/// others must not change theirs.
#[tokio::test]
async fn create_next_to_other_values_keeps_the_rrset_ttl() {
    let server = MockServer::start().await;
    let rrset_path = "/domains/example.com/rrsets/_acme-challenge/TXT/";
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(rrset_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "domain": "example.com",
            "subname": "_acme-challenge",
            "type": "TXT",
            "records": ["\"another-clients-challenge\""],
            "ttl": 3600
        })))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(rrset_path))
        .and(body_json(json!({
            "subname": "_acme-challenge",
            "type": "TXT",
            "records": ["\"another-clients-challenge\"", "\"new-challenge\""],
            "ttl": 3600
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let record = provider(&server)
        .create_record(
            "example.com",
            DnsRecordRequest {
                name: "_acme-challenge".into(),
                content: DnsRecordContent::TXT {
                    content: "new-challenge".into(),
                },
                ttl: Some(120),
                proxied: false,
            },
        )
        .await
        .expect("the value is added at the TTL the RRset already has");

    assert_eq!(record.ttl, 3600);
}

#[tokio::test]
async fn update_keeps_the_ttl_of_an_rrset_with_other_values_and_sets_it_on_a_lone_value() {
    for (records, updated, expected_ttl) in [
        (
            json!(["192.0.2.1", "192.0.2.3"]),
            json!(["192.0.2.9", "192.0.2.3"]),
            3600,
        ),
        (json!(["192.0.2.1"]), json!(["192.0.2.9"]), 120),
    ] {
        let server = MockServer::start().await;
        let rrset_path = "/domains/example.com/rrsets/app/A/";
        Mock::given(method("GET"))
            .and(path("/domains/"))
            .and(query_param("owns_qname", "example.com"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(rrset_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "domain": "example.com",
                "subname": "app",
                "type": "A",
                "records": records,
                "ttl": 3600
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path(rrset_path))
            .and(body_json(json!({
                "subname": "app",
                "type": "A",
                "records": updated,
                "ttl": expected_ttl
            })))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let record = provider(&server)
            .update_record(
                "example.com",
                &DeSecProvider::record_id("app", "A", "192.0.2.1"),
                DnsRecordRequest {
                    name: "app".into(),
                    content: DnsRecordContent::A {
                        address: "192.0.2.9".into(),
                    },
                    ttl: Some(120),
                    proxied: false,
                },
            )
            .await
            .expect("update");

        assert_eq!(record.ttl, expected_ttl);
    }
}

#[tokio::test]
async fn update_to_a_value_another_record_holds_is_a_conflict_and_writes_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/app/A/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "domain": "example.com",
            "subname": "app",
            "type": "A",
            "records": ["192.0.2.1", "192.0.2.2"],
            "ttl": 300
        })))
        .mount(&server)
        .await;
    refuse_writes(&server).await;

    let error = provider(&server)
        .update_record(
            "example.com",
            &DeSecProvider::record_id("app", "A", "192.0.2.1"),
            DnsRecordRequest {
                name: "app".into(),
                content: DnsRecordContent::A {
                    address: "192.0.2.2".into(),
                },
                ttl: None,
                proxied: false,
            },
        )
        .await
        .expect_err("the other record's value must not be taken over");

    assert!(
        matches!(error, DnsError::RecordConflict { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn create_rereads_and_patches_when_post_loses_rrset_creation_race() {
    let server = MockServer::start().await;
    let rrset_path = "/domains/example.com/rrsets/app/TXT/";
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let read_count = reads.clone();
    Mock::given(method("GET"))
        .and(path(rrset_path))
        .respond_with(move |_request: &wiremock::Request| {
            if read_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                ResponseTemplate::new(404)
            } else {
                ResponseTemplate::new(200).set_body_json(rrset_json("app", &["\"other-value\""]))
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "non_field_errors": [DESEC_RRSET_EXISTS]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(rrset_path))
        .and(body_json(json!({
            "subname": "app",
            "type": "TXT",
            "records": ["\"other-value\"", "\"new-value\""],
            "ttl": 300
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    provider(&server)
        .create_record(
            "example.com",
            DnsRecordRequest {
                name: "app".into(),
                content: DnsRecordContent::TXT {
                    content: "new-value".into(),
                },
                ttl: None,
                proxied: false,
            },
        )
        .await
        .expect("a duplicate POST should merge into the concurrently created RRset");
}

#[tokio::test]
async fn a_create_desec_refuses_outright_is_a_validation_error_with_its_reason() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/app/TXT/"))
        .respond_with(ResponseTemplate::new(404))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "records": ["Total length of RRset exceeds limit by 12 bytes."]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let error = provider(&server)
        .create_record(
            "example.com",
            DnsRecordRequest {
                name: "app".into(),
                content: DnsRecordContent::TXT {
                    content: "new-value".into(),
                },
                ttl: None,
                proxied: false,
            },
        )
        .await
        .expect_err("a refused create with no RRset behind it is the caller's error");

    // Refused and still no RRset: nothing was written, and nothing is left
    // uncertain for the caller to clean up.
    assert!(
        matches!(&error, DnsError::Validation(message)
            if message.contains("HTTP 400") && message.contains("exceeds limit")),
        "{error:?}"
    );
}

#[tokio::test]
async fn deleting_acme_value_preserves_other_values_in_the_rrset() {
    let server = MockServer::start().await;
    let rrset_path = "/domains/example.com/rrsets/_acme-challenge/TXT/";
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(rrset_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(rrset_json(
            "_acme-challenge",
            &["\"existing-challenge\"", "\"new-challenge\""],
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(rrset_path))
        .and(body_json(json!({"subname":"_acme-challenge","type":"TXT","records":["\"existing-challenge\""],"ttl":300})))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let provider = provider(&server);
    let id = DeSecProvider::record_id("_acme-challenge", "TXT", "\"new-challenge\"");
    provider.delete_record("example.com", &id).await.unwrap();
}

#[tokio::test]
async fn deletes_provider_normalized_aaaa_using_the_created_record_id() {
    let server = MockServer::start().await;
    let rrset_path = "/domains/example.com/rrsets/app/AAAA/";
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    // The RRset appears with the create, respelled the way deSEC stores it.
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let read_count = reads.clone();
    Mock::given(method("GET"))
        .and(path(rrset_path))
        .respond_with(move |_request: &wiremock::Request| {
            if read_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                ResponseTemplate::new(404)
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "domain": "example.com",
                    "subname": "app",
                    "type": "AAAA",
                    "records": ["2001:db8::1"],
                    "ttl": 300
                }))
            }
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path(rrset_path))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let provider = provider(&server);
    let created = provider
        .create_record(
            "example.com",
            DnsRecordRequest {
                name: "app".into(),
                content: DnsRecordContent::AAAA {
                    address: "2001:0db8:0:0::1".into(),
                },
                ttl: None,
                proxied: false,
            },
        )
        .await
        .unwrap();
    provider
        .delete_record("example.com", created.id.as_deref().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_renamed_record_create_keeps_the_old_record() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/new/A/"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .respond_with(ResponseTemplate::new(500).set_body_string("write failed"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/domains/example.com/rrsets/old/A/"))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    let error = provider(&server)
        .update_record(
            "example.com",
            &DeSecProvider::record_id("old", "A", "192.0.2.1"),
            DnsRecordRequest {
                name: "new".into(),
                content: DnsRecordContent::A {
                    address: "192.0.2.2".into(),
                },
                ttl: None,
                proxied: false,
            },
        )
        .await
        .expect_err("failed create should fail before deleting the existing record");

    assert!(matches!(error, DnsError::ApiError(_)));
}

#[tokio::test]
async fn failed_old_value_removal_rolls_back_only_the_new_destination_value() {
    // TXT values: the only type whose values share a name with others.
    let server = MockServer::start().await;
    let source_path = "/domains/example.com/rrsets/old/TXT/";
    let destination_path = "/domains/example.com/rrsets/new/TXT/";
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(source_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "domain": "example.com",
            "subname": "old",
            "type": "TXT",
            "records": ["\"one\"", "\"three\""],
            "ttl": 300
        })))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(source_path))
        .respond_with(ResponseTemplate::new(500).set_body_string("source update failed"))
        .expect(1)
        .mount(&server)
        .await;
    let destination_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let destination_read_count = destination_reads.clone();
    Mock::given(method("GET"))
        .and(path(destination_path))
        .respond_with(move |_request: &wiremock::Request| {
            let records =
                if destination_read_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    vec!["\"nine\""]
                } else {
                    vec!["\"nine\"", "\"two\""]
                };
            ResponseTemplate::new(200).set_body_json(json!({
                "domain": "example.com",
                "subname": "new",
                "type": "TXT",
                "records": records,
                "ttl": 300
            }))
        })
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(destination_path))
        .and(body_json(json!({
            "subname": "new",
            "type": "TXT",
            "records": ["\"nine\"", "\"two\""],
            "ttl": 300
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(destination_path))
        .and(body_json(json!({
            "subname": "new",
            "type": "TXT",
            "records": ["\"nine\""],
            "ttl": 300
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let error = provider(&server)
        .update_record(
            "example.com",
            &DeSecProvider::record_id("old", "TXT", "\"one\""),
            DnsRecordRequest {
                name: "new".into(),
                content: DnsRecordContent::TXT {
                    content: "two".into(),
                },
                ttl: None,
                proxied: false,
            },
        )
        .await
        .expect_err("failed source update should report failure after rolling back new value");

    assert!(matches!(error, DnsError::ApiError(_)), "{error:?}");
}

type ZoneState = std::sync::Arc<
    std::sync::Mutex<std::collections::BTreeMap<(String, String), (Vec<String>, u32)>>,
>;

/// A stand-in for one deSEC zone that keeps its RRsets between requests
/// and answers the single-RRset endpoints the way deSEC does.
async fn mount_stateful_zone(server: &MockServer, zone: &'static str, state: ZoneState) {
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json(zone)]))
        .mount(server)
        .await;
    let prefix = format!("/domains/{zone}/rrsets/");
    Mock::given(wiremock::matchers::path_regex(format!(
        "^{}",
        prefix.replace('.', "\\.")
    )))
    .respond_with(move |request: &wiremock::Request| {
        let mut rrsets = state.lock().unwrap();
        let rest = request.url.path().strip_prefix(&prefix).unwrap_or_default();
        let mut segments = rest.trim_end_matches('/').split('/');
        let key = match (segments.next(), segments.next()) {
            (Some(subname), Some(record_type)) => {
                let subname = urlencoding::decode(subname).unwrap().into_owned();
                let subname = if subname == "@" {
                    String::new()
                } else {
                    subname
                };
                Some((subname, record_type.to_string()))
            }
            _ => None,
        };
        let body = || serde_json::from_slice::<serde_json::Value>(&request.body).unwrap();
        let records = |body: &serde_json::Value| -> Vec<String> {
            serde_json::from_value(body["records"].clone()).unwrap()
        };
        match (request.method.as_str(), key) {
            ("GET", Some(key)) => match rrsets.get(&key) {
                Some((records, ttl)) => ResponseTemplate::new(200).set_body_json(json!({
                    "domain": zone,
                    "subname": key.0,
                    "type": key.1,
                    "records": records,
                    "ttl": ttl
                })),
                None => ResponseTemplate::new(404),
            },
            ("POST", None) => {
                let body = body();
                let key = (
                    body["subname"].as_str().unwrap().to_string(),
                    body["type"].as_str().unwrap().to_string(),
                );
                if rrsets.contains_key(&key) {
                    return ResponseTemplate::new(400)
                        .set_body_json(json!({"non_field_errors": [DESEC_RRSET_EXISTS]}));
                }
                rrsets.insert(key, (records(&body), body["ttl"].as_u64().unwrap() as u32));
                ResponseTemplate::new(201)
            }
            ("PATCH", Some(key)) if rrsets.contains_key(&key) => {
                let body = body();
                rrsets.insert(key, (records(&body), body["ttl"].as_u64().unwrap() as u32));
                ResponseTemplate::new(200)
            }
            ("DELETE", Some(key)) => {
                rrsets.remove(&key);
                ResponseTemplate::new(204)
            }
            _ => ResponseTemplate::new(404),
        }
    })
    .mount(server)
    .await;
}

fn txt_request(name: &str, value: &str) -> DnsRecordRequest {
    DnsRecordRequest {
        name: name.into(),
        content: DnsRecordContent::TXT {
            content: value.into(),
        },
        ttl: Some(120),
        proxied: false,
    }
}

/// A wildcard certificate order publishes two values under one
/// `_acme-challenge` name and removes each by ID afterwards. Whatever the
/// zone held before (another client's challenge, the apex TXT RRset) must
/// be there afterwards exactly as it was, TTL included.
#[tokio::test]
async fn wildcard_dns01_lifecycle_leaves_the_zone_as_it_found_it() {
    let server = MockServer::start().await;
    let foreign_challenge = "\"operator \\\"quoted\\\" value\"".to_string();
    let before = std::collections::BTreeMap::from([
        (
            ("_acme-challenge".to_string(), "TXT".to_string()),
            (vec![foreign_challenge.clone()], 3600),
        ),
        (
            (String::new(), "TXT".to_string()),
            (vec!["\"v=spf1 -all\"".to_string()], 3600),
        ),
    ]);
    let state: ZoneState = std::sync::Arc::new(std::sync::Mutex::new(before.clone()));
    mount_stateful_zone(&server, "example.com", state.clone()).await;
    let provider = provider(&server);
    let challenge = ("_acme-challenge".to_string(), "TXT".to_string());

    // The two authorizations of `example.com` + `*.example.com`, one
    // named relative to the zone and one fully qualified.
    let first = provider
        .create_record(
            "example.com",
            txt_request("_acme-challenge", "token-for-the-apex"),
        )
        .await
        .unwrap();
    let second = provider
        .create_record(
            "example.com",
            txt_request("_acme-challenge.example.com", "token-for-the-wildcard"),
        )
        .await
        .unwrap();
    assert_ne!(first.id, second.id);
    assert_eq!(
        state.lock().unwrap()[&challenge],
        (
            vec![
                foreign_challenge.clone(),
                "\"token-for-the-apex\"".to_string(),
                "\"token-for-the-wildcard\"".to_string(),
            ],
            3600
        )
    );
    let published = provider
        .get_records("example.com", "_acme-challenge", DnsRecordType::TXT)
        .await
        .unwrap();
    assert_eq!(
        published
            .iter()
            .map(|record| record.content.clone())
            .collect::<Vec<_>>(),
        [
            "operator \"quoted\" value",
            "token-for-the-apex",
            "token-for-the-wildcard"
        ]
        .map(|content| DnsRecordContent::TXT {
            content: content.to_string()
        })
    );

    // A TXT value at the apex and an address under the wildcard name.
    let apex = provider
        .create_record("example.com", txt_request("@", "apex-marker"))
        .await
        .unwrap();
    assert_eq!(apex.fqdn, "example.com");
    let wildcard = provider
        .create_record(
            "example.com",
            DnsRecordRequest {
                name: "*".into(),
                content: DnsRecordContent::A {
                    address: "192.0.2.10".into(),
                },
                ttl: Some(120),
                proxied: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(wildcard.fqdn, "*.example.com");
    assert_eq!(
        state.lock().unwrap()[&("*".to_string(), "A".to_string())],
        (vec!["192.0.2.10".to_string()], 120)
    );

    for record in [&first, &second, &apex, &wildcard] {
        provider
            .delete_record("example.com", record.id.as_deref().unwrap())
            .await
            .unwrap();
    }
    assert_eq!(*state.lock().unwrap(), before);

    // Its value is gone and the RRset is still someone else's.
    let again = provider
        .delete_record("example.com", first.id.as_deref().unwrap())
        .await
        .expect_err("nothing of this order is left to delete");
    assert!(matches!(again, DnsError::RecordNotFound(_)), "{again:?}");
    assert_eq!(*state.lock().unwrap(), before);
}

#[tokio::test]
async fn pagination_rejects_links_to_another_origin() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    "<https://elsewhere.invalid/domains/?cursor=next>; rel=\"next\"",
                )
                .set_body_json(vec![domain_json("example.com")]),
        )
        .mount(&server)
        .await;
    assert!(
        matches!(provider(&server).list_zones().await, Err(DnsError::ApiError(message)) if message.contains("outside its API origin"))
    );
}

#[tokio::test]
async fn retries_throttled_requests_and_maps_final_429_to_rate_limited() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_string("slow down"),
        )
        .expect(REQUEST_RETRY_ATTEMPTS as u64)
        .mount(&server)
        .await;

    let error = provider(&server)
        .list_zones()
        .await
        .expect_err("persistent throttling should be a typed rate-limit error");
    assert!(
        matches!(&error, DnsError::RateLimitedFor { retry_after, message }
            if retry_after.is_zero() && message.contains("each of 3 attempts")),
        "{error:?}"
    );
}

/// A rejected token is a credentials problem, not an unreachable provider.
/// The connection test reports both rejections as invalid credentials, as
/// the Cloudflare provider does: the API answers "permission denied" with
/// 403, which reads as the caller's own access to Temps being refused.
#[tokio::test]
async fn a_rejected_token_fails_the_connection_test_as_invalid_credentials() {
    for status in [401, 403] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/domains/"))
            .respond_with(ResponseTemplate::new(status).set_body_string("denied"))
            .mount(&server)
            .await;

        let tested = provider(&server)
            .test_connection()
            .await
            .expect_err("a rejected token is an error, not an unreachable provider");
        assert!(
            matches!(&tested, DnsError::InvalidCredentials(message)
                if message.contains(&format!("HTTP {status}"))),
            "{tested:?}"
        );

        // Direct API calls keep telling the two apart.
        let listed = provider(&server)
            .list_zones()
            .await
            .expect_err("the listing is refused");
        match status {
            401 => assert!(
                matches!(listed, DnsError::InvalidCredentials(_)),
                "{listed:?}"
            ),
            _ => assert!(
                matches!(listed, DnsError::PermissionDenied(_)),
                "{listed:?}"
            ),
        }
    }
}

/// A base URL nothing listens on: the port was free a moment ago.
fn unreachable_base_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

/// The DNS-01 client retries a create only when the connection was never
/// made, which it reads off the transport error itself.
#[tokio::test]
async fn a_connection_that_was_never_made_keeps_its_transport_error_and_hides_the_token() {
    let provider = DeSecProvider::with_base_url(credentials(), &unreachable_base_url()).unwrap();

    let error = provider
        .create_record("example.com", txt_request("_acme-challenge", "value"))
        .await
        .expect_err("nothing listens there");

    assert!(
        matches!(&error, DnsError::Request(source) if source.is_connect()),
        "{error:?}"
    );
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(&credentials().api_token), "{text}");
    }
}

fn a_request(name: &str, address: &str) -> DnsRecordRequest {
    DnsRecordRequest {
        name: name.into(),
        content: DnsRecordContent::A {
            address: address.into(),
        },
        ttl: Some(300),
        proxied: false,
    }
}

fn zone_state(rrsets: &[(&str, &str, &[&str], u32)]) -> ZoneState {
    std::sync::Arc::new(std::sync::Mutex::new(
        rrsets
            .iter()
            .map(|(subname, record_type, records, ttl)| {
                (
                    (subname.to_string(), record_type.to_string()),
                    (
                        records.iter().map(|record| record.to_string()).collect(),
                        *ttl,
                    ),
                )
            })
            .collect(),
    ))
}

/// Only TXT values of different owners share a name. An address or a CNAME
/// that is already there is someone's routing: a create that added a second
/// value next to it would split the name's traffic.
#[tokio::test]
async fn create_of_an_address_or_cname_next_to_another_value_is_a_conflict() {
    for (request, record_type, held) in [
        (a_request("app", "192.0.2.20"), "A", "192.0.2.10"),
        (
            DnsRecordRequest {
                name: "app".into(),
                content: DnsRecordContent::AAAA {
                    address: "2001:db8::20".into(),
                },
                ttl: Some(300),
                proxied: false,
            },
            "AAAA",
            "2001:db8::10",
        ),
        (
            DnsRecordRequest {
                name: "app".into(),
                content: DnsRecordContent::CNAME {
                    target: "new.example.net".into(),
                },
                ttl: Some(300),
                proxied: false,
            },
            "CNAME",
            "old.example.net.",
        ),
    ] {
        let server = MockServer::start().await;
        let state = zone_state(&[("app", record_type, &[held], 3600)]);
        let before = state.lock().unwrap().clone();
        mount_stateful_zone(&server, "example.com", state.clone()).await;

        let error = provider(&server)
            .create_record("example.com", request)
            .await
            .expect_err("another value is already there");

        assert!(
            matches!(&error, DnsError::RecordConflict { name, record_type: conflict_type, reason, .. }
                if name == "app" && conflict_type == record_type && reason.contains(held)),
            "{error:?}"
        );
        assert_eq!(*state.lock().unwrap(), before);
    }
}

/// The same when the other value arrives between the read and the create.
#[tokio::test]
async fn create_of_an_address_that_loses_the_race_to_another_value_is_a_conflict() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/app/A/"))
        .respond_with(ResponseTemplate::new(404))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/app/A/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "domain": "example.com", "subname": "app", "type": "A",
            "records": ["192.0.2.10"], "ttl": 3600
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"non_field_errors": [DESEC_RRSET_EXISTS]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    for write in ["PUT", "PATCH", "DELETE"] {
        Mock::given(method(write))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
    }

    let error = provider(&server)
        .create_record("example.com", a_request("app", "192.0.2.20"))
        .await
        .expect_err("another writer's address is there now");

    assert!(
        matches!(&error, DnsError::RecordConflict { reason, .. } if reason.contains("192.0.2.10")),
        "{error:?}"
    );
}

/// A DNS-01 step gives a provider call 30 seconds. A wait deSEC asks for
/// that does not fit the operation's allowance is refused at once instead
/// of being slept through. The error carries the delay as data, so a
/// caller with more time schedules its next attempt after it.
#[tokio::test]
async fn a_retry_after_longer_than_the_allowance_is_rate_limited_at_once_with_the_delay() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "20")
                .set_body_string("slow down"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let provider = provider(&server);
    let error = tokio::time::timeout(Duration::from_secs(3), provider.list_zones())
        .await
        .expect("a 20 second wait must not be slept through")
        .expect_err("deSEC throttled the request");

    assert!(
        matches!(&error, DnsError::RateLimitedFor { retry_after, message }
            if *retry_after == Duration::from_secs(20) && message.contains("20 seconds")),
        "{error:?}"
    );
}

/// The allowance covers the whole operation: waits on its separate
/// requests add up, and the one that would exceed it is not made.
#[tokio::test]
async fn throttle_waits_of_one_operation_share_a_single_allowance() {
    let server = MockServer::start().await;
    let throttled = |times: u64| {
        ResponseTemplate::new(429)
            .set_body_string("slow down")
            .insert_header("x-throttled", times.to_string().as_str())
    };
    // The zone lookup and the RRset read are each throttled once, with no
    // Retry-After: the first waits 250 ms, the second would wait 250 ms more.
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .respond_with(throttled(1))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/_acme-challenge/TXT/"))
        .respond_with(throttled(1))
        .expect(1)
        .mount(&server)
        .await;
    refuse_writes(&server).await;

    let mut provider = provider(&server);
    provider.throttle_allowance = Duration::from_millis(400);
    let error = provider
        .create_record("example.com", txt_request("_acme-challenge", "value"))
        .await
        .expect_err("the second wait does not fit what is left of the allowance");

    assert!(
        matches!(&error, DnsError::RateLimitedFor { retry_after, message }
            if *retry_after == Duration::from_millis(250) && message.contains("RRset")),
        "{error:?}"
    );
}

/// A GET of one TXT RRset that answers `first` once and `later` from then
/// on: another writer changed it in between.
async fn mount_changing_txt_rrset(
    server: &MockServer,
    subname: &'static str,
    first: &'static [&'static str],
    later: &'static [&'static str],
) {
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path(format!("/domains/example.com/rrsets/{subname}/TXT/")))
        .respond_with(move |_request: &wiremock::Request| {
            let records = if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                first
            } else {
                later
            };
            ResponseTemplate::new(200).set_body_json(rrset_json(subname, records))
        })
        .mount(server)
        .await;
}

async fn mount_zone_lookup(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(server)
        .await;
}

/// A throttled write was built from a read that is stale once the wait is
/// over. Sent again as it was, it would drop the value added meanwhile.
#[tokio::test]
async fn a_throttled_update_rereads_the_rrset_and_keeps_a_value_added_meanwhile() {
    let server = MockServer::start().await;
    mount_zone_lookup(&server).await;
    mount_changing_txt_rrset(&server, "_acme-challenge", &["\"a\""], &["\"a\"", "\"b\""]).await;
    let rrset_path = "/domains/example.com/rrsets/_acme-challenge/TXT/";
    Mock::given(method("PATCH"))
        .and(path(rrset_path))
        .and(body_json(json!({
            "subname": "_acme-challenge", "type": "TXT",
            "records": ["\"a\"", "\"new\""], "ttl": 300
        })))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(rrset_path))
        .and(body_json(json!({
            "subname": "_acme-challenge", "type": "TXT",
            "records": ["\"a\"", "\"b\"", "\"new\""], "ttl": 300
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    provider(&server)
        .create_record("example.com", txt_request("_acme-challenge", "new"))
        .await
        .expect("the value is added to the RRset as it is after the wait");
}

/// A TXT RRset that is there on every read, and whose every update deSEC
/// throttles as `throttled` says.
async fn mount_throttled_update(server: &MockServer, throttled: ResponseTemplate, times: u64) {
    mount_zone_lookup(server).await;
    let rrset_path = "/domains/example.com/rrsets/_acme-challenge/TXT/";
    Mock::given(method("GET"))
        .and(path(rrset_path))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(rrset_json("_acme-challenge", &["\"a\""])),
        )
        .mount(server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(rrset_path))
        .respond_with(throttled)
        .up_to_n_times(times)
        .expect(times)
        .mount(server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(rrset_path))
        .respond_with(ResponseTemplate::new(200))
        .mount(server)
        .await;
}

/// Without a `Retry-After` the wait grows with each throttled attempt of
/// the write: 250 ms after the first, 500 ms after the second.
#[tokio::test]
async fn the_backoff_of_a_throttled_write_grows_with_each_attempt() {
    let server = MockServer::start().await;
    mount_throttled_update(&server, ResponseTemplate::new(429), 2).await;
    let started = std::time::Instant::now();

    provider(&server)
        .create_record("example.com", txt_request("_acme-challenge", "new"))
        .await
        .expect("the third attempt is not throttled");

    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(750), "waited {waited:?}");
}

/// After the last attempt nothing is sent again, so there is nothing to
/// wait for: the error is returned at once and says how long deSEC asks.
#[tokio::test]
async fn a_write_throttled_on_its_last_attempt_fails_without_waiting_again() {
    let server = MockServer::start().await;
    let throttled = ResponseTemplate::new(429).insert_header("retry-after", "1");
    mount_throttled_update(&server, throttled, u64::from(REQUEST_RETRY_ATTEMPTS)).await;
    let started = std::time::Instant::now();

    let error = provider(&server)
        .create_record("example.com", txt_request("_acme-challenge", "new"))
        .await
        .expect_err("every attempt is throttled");

    // One second after each of the first two attempts, none after the third.
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_millis(2800),
        "waited {waited:?}"
    );
    let message = error.to_string();
    assert!(message.contains("each of 3 attempts"), "{message}");
    assert!(message.contains("retry after 1 seconds"), "{message}");
}

/// deSEC answers `400` to a create it finds invalid. That is the request's
/// own fault and stays a validation error, also when it is the answer to
/// the last attempt after throttled ones: retrying it changes nothing.
#[tokio::test]
async fn a_create_refused_after_throttled_attempts_keeps_its_validation_error() {
    let server = MockServer::start().await;
    mount_zone_lookup(&server).await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/_acme-challenge/TXT/"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(u64::from(REQUEST_RETRY_ATTEMPTS) - 1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"records": ["Record content malformed."]})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let error = provider(&server)
        .create_record("example.com", txt_request("_acme-challenge", "value"))
        .await
        .expect_err("deSEC refuses the record");

    assert!(
        matches!(&error, DnsError::Validation(message) if message.contains("Record content malformed")),
        "{error:?}"
    );
}

/// A GET of the A RRset of `app` that answers `first` once (`None`: no
/// RRset) and `later` from then on: another writer set it in between.
async fn mount_changing_address(
    server: &MockServer,
    first: Option<&'static str>,
    later: &'static str,
) {
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/app/A/"))
        .respond_with(move |_request: &wiremock::Request| {
            let address = if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                first
            } else {
                Some(later)
            };
            match address {
                Some(address) => ResponseTemplate::new(200).set_body_json(json!({
                    "domain": "example.com", "subname": "app", "name": "app.example.com.",
                    "type": "A", "records": [address], "ttl": 300
                })),
                None => ResponseTemplate::new(404),
            }
        })
        .mount(server)
        .await;
}

/// A set replaces the one address a name holds, which the caller read and
/// decided to replace. After a throttled write the name is read again: an
/// address that is not the one first read is another writer's, and the
/// caller never decided anything about it.
#[tokio::test]
async fn set_record_does_not_replace_an_address_that_changed_while_it_was_throttled() {
    let server = MockServer::start().await;
    mount_zone_lookup(&server).await;
    mount_changing_address(&server, Some("192.0.2.10"), "192.0.2.99").await;
    Mock::given(method("PATCH"))
        .and(path("/domains/example.com/rrsets/app/A/"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .expect(1)
        .mount(&server)
        .await;

    let error = provider(&server)
        .set_record("example.com", a_request("app", "192.0.2.20"))
        .await
        .expect_err("the address is no longer the one this set read");

    assert!(
        matches!(&error, DnsError::RecordConflict { reason, .. }
            if reason.contains("192.0.2.10") && reason.contains("192.0.2.99")),
        "{error:?}"
    );
}

/// The same when the name held nothing and the create was refused because
/// another writer's address appeared: that address is not replaced.
#[tokio::test]
async fn set_record_does_not_replace_an_address_that_won_the_race_for_an_empty_name() {
    let server = MockServer::start().await;
    mount_zone_lookup(&server).await;
    mount_changing_address(&server, None, "192.0.2.99").await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"non_field_errors": [DESEC_RRSET_EXISTS]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let error = provider(&server)
        .set_record("example.com", a_request("app", "192.0.2.20"))
        .await
        .expect_err("another writer's address is there now");

    assert!(
        matches!(&error, DnsError::RecordConflict { reason, .. } if reason.contains("192.0.2.99")),
        "{error:?}"
    );
}

/// TXT values share a name, which is what lets the challenges of several
/// certificate orders sit side by side. An ownership marker must not: two
/// markers at one registry name would each tell an install that the record
/// is its own. A marker is created only where there is none, also when the
/// other one appears between this create's read and its write.
#[tokio::test]
async fn an_ownership_marker_is_never_created_next_to_another_one() {
    const REGISTRY_PATH: &str = "/domains/example.com/rrsets/_temps-owned-a.app/TXT/";
    let other_marker = || rrset_json("_temps-owned-a.app", &["\"other install's marker\""]);
    let create = |server: &MockServer| {
        let provider = provider(server);
        async move {
            provider
                .create_record(
                    "example.com",
                    txt_request("_temps-owned-a.app", "this install's marker"),
                )
                .await
                .expect_err("another marker is there")
        }
    };
    let assert_conflict = |error: DnsError| {
        assert!(
            matches!(&error, DnsError::RecordConflict { name, reason, .. }
                if name == "_temps-owned-a.app" && reason.contains("another ownership marker")),
            "{error:?}"
        );
    };

    // Already there when the create reads the name. A set by name does not
    // join it either.
    let server = MockServer::start().await;
    mount_zone_lookup(&server).await;
    Mock::given(method("GET"))
        .and(path(REGISTRY_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(other_marker()))
        .mount(&server)
        .await;
    refuse_writes(&server).await;
    assert_conflict(create(&server).await);
    assert_conflict(
        provider(&server)
            .set_record(
                "example.com",
                txt_request("_temps-owned-a.app", "this install's marker"),
            )
            .await
            .expect_err("another marker is there"),
    );

    // Not there at the read, there by the time deSEC gets the create.
    let server = MockServer::start().await;
    mount_zone_lookup(&server).await;
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path(REGISTRY_PATH))
        .respond_with(move |_request: &wiremock::Request| {
            if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                ResponseTemplate::new(404)
            } else {
                ResponseTemplate::new(200).set_body_json(other_marker())
            }
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"non_field_errors": [DESEC_RRSET_EXISTS]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    assert_conflict(create(&server).await);
}

/// The same for the delete of an RRset's last value: after the wait the
/// RRset holds someone else's value too, so only this one is taken out.
#[tokio::test]
async fn a_throttled_delete_rereads_the_rrset_and_keeps_a_value_added_meanwhile() {
    let server = MockServer::start().await;
    mount_zone_lookup(&server).await;
    mount_changing_txt_rrset(
        &server,
        "_acme-challenge",
        &["\"mine\""],
        &["\"mine\"", "\"other\""],
    )
    .await;
    let rrset_path = "/domains/example.com/rrsets/_acme-challenge/TXT/";
    let deletes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Mock::given(method("DELETE"))
        .and(path(rrset_path))
        .respond_with(move |_request: &wiremock::Request| {
            if deletes.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                ResponseTemplate::new(429).insert_header("retry-after", "0")
            } else {
                ResponseTemplate::new(204)
            }
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(rrset_path))
        .and(body_json(json!({
            "subname": "_acme-challenge", "type": "TXT",
            "records": ["\"other\""], "ttl": 300
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    provider(&server)
        .delete_record(
            "example.com",
            &DeSecProvider::record_id("_acme-challenge", "TXT", "\"mine\""),
        )
        .await
        .expect("only this value is removed");
}

fn stateful_txt(name: &str, value: &str) -> DnsRecordRequest {
    DnsRecordRequest {
        ttl: Some(300),
        ..txt_request(name, value)
    }
}

/// Mail setup calls `set_record` with no record ID for SPF, DKIM and MX. A
/// TXT value that is already at the name belongs to whoever put it there (a
/// site verification, say), and is never the value to replace.
#[tokio::test]
async fn set_record_adds_a_txt_value_next_to_an_unrelated_one() {
    let server = MockServer::start().await;
    let state = zone_state(&[("", "TXT", &["\"site-verification=abc\""], 3600)]);
    mount_stateful_zone(&server, "example.com", state.clone()).await;

    let record = provider(&server)
        .set_record(
            "example.com",
            stateful_txt("@", "v=spf1 include:mail.example.net -all"),
        )
        .await
        .unwrap();

    assert_eq!(record.ttl, 3600, "the RRset keeps its TTL");
    assert_eq!(
        state.lock().unwrap()[&(String::new(), "TXT".to_string())],
        (
            vec![
                "\"site-verification=abc\"".to_string(),
                "\"v=spf1 include:mail.example.net -all\"".to_string(),
            ],
            3600
        )
    );
}

#[tokio::test]
async fn set_record_of_a_value_that_is_already_there_writes_nothing() {
    let server = MockServer::start().await;
    mount_zone_lookup(&server).await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/@/TXT/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "domain": "example.com", "subname": "", "type": "TXT",
            "records": ["\"other\"", "\"v=spf1 -all\""], "ttl": 3600
        })))
        .mount(&server)
        .await;
    refuse_writes(&server).await;

    let record = provider(&server)
        .set_record("example.com", stateful_txt("@", "v=spf1 -all"))
        .await
        .unwrap();

    assert_eq!(
        record.id,
        Some(DeSecProvider::record_id("", "TXT", "\"v=spf1 -all\""))
    );
    assert_eq!(record.ttl, 3600);
}

/// A name has one SPF policy, one DKIM key, one DMARC policy. A second one
/// would break mail for the domain, and replacing the one there would drop a
/// policy Temps was not told to replace.
#[tokio::test]
async fn set_record_never_replaces_or_doubles_a_different_policy_of_the_same_kind() {
    for (held, requested) in [
        (
            "\"v=spf1 include:old.example.net ~all\"",
            "v=spf1 include:mail.example.net -all",
        ),
        ("\"V=SPF1 -all\"", "v=spf1 include:mail.example.net -all"),
        ("\"v=DMARC1; p=none\"", "v=DMARC1; p=reject"),
    ] {
        let server = MockServer::start().await;
        let state = zone_state(&[("mail", "TXT", &[held], 3600)]);
        let before = state.lock().unwrap().clone();
        mount_stateful_zone(&server, "example.com", state.clone()).await;

        let error = provider(&server)
            .set_record("example.com", stateful_txt("mail", requested))
            .await
            .expect_err("a different policy of the same kind is there");

        assert!(
            matches!(&error, DnsError::RecordConflict { name, record_type, reason, .. }
                if name == "mail" && record_type == "TXT" && reason.contains(held)),
            "{error:?}"
        );
        assert_eq!(*state.lock().unwrap(), before);
    }
}

/// A DKIM key record need not start with `v=DKIM1`, so two different keys
/// at one selector do not always look like the same kind of policy. A
/// selector holds one key all the same: a second TXT record there fails
/// every signature made with either.
#[tokio::test]
async fn set_record_never_adds_a_second_txt_record_at_a_dkim_selector() {
    for (existing, requested) in [
        // The key that is there carries no version tag.
        ("k=rsa; p=OLDKEY", "v=DKIM1; k=rsa; p=NEWKEY"),
        // Neither does the new one.
        ("v=DKIM1; k=rsa; p=OLDKEY", "k=rsa; p=NEWKEY"),
    ] {
        let server = MockServer::start().await;
        mount_zone_lookup(&server).await;
        let held = encode_txt_presentation(existing);
        Mock::given(method("GET"))
            .and(path("/domains/example.com/rrsets/temps._domainkey/TXT/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(rrset_json("temps._domainkey", &[held.as_str()])),
            )
            .mount(&server)
            .await;
        refuse_writes(&server).await;

        let error = provider(&server)
            .set_record("example.com", stateful_txt("temps._domainkey", requested))
            .await
            .expect_err("the selector already has a key");

        assert!(
            matches!(&error, DnsError::RecordConflict { reason, .. }
                if reason.contains("DKIM selector") && reason.contains("OLDKEY")),
            "{error:?}"
        );
    }
    assert!(DeSecProvider::is_dkim_selector("s1._domainkey.mail"));
    assert!(DeSecProvider::is_dkim_selector("a.b._DomainKey"));
    assert!(!DeSecProvider::is_dkim_selector("_domainkey"));
    assert!(!DeSecProvider::is_dkim_selector("_acme-challenge"));
}

#[tokio::test]
async fn set_record_of_an_mx_next_to_other_mx_values_is_a_conflict_that_names_them() {
    let server = MockServer::start().await;
    let state = zone_state(&[("", "MX", &["10 mx.other.example."], 3600)]);
    let before = state.lock().unwrap().clone();
    mount_stateful_zone(&server, "example.com", state.clone()).await;
    let mx = |target: &str| DnsRecordRequest {
        name: "@".into(),
        content: DnsRecordContent::MX {
            priority: 10,
            target: target.into(),
        },
        ttl: Some(300),
        proxied: false,
    };

    let error = provider(&server)
        .set_record("example.com", mx("feedback.mail.example.net"))
        .await
        .expect_err("another MX is there");
    assert!(
        matches!(&error, DnsError::RecordConflict { record_type, reason, .. }
            if record_type == "MX" && reason.contains("10 mx.other.example.")),
        "{error:?}"
    );
    assert_eq!(*state.lock().unwrap(), before);

    // The same MX, spelled the way the caller has it, is already set.
    provider(&server)
        .set_record("example.com", mx("MX.other.example"))
        .await
        .unwrap();
    assert_eq!(*state.lock().unwrap(), before);
}

/// Managed records own exactly one address or CNAME per name and change it
/// through `set_record` after their own ownership check.
#[tokio::test]
async fn set_record_replaces_a_lone_address_and_refuses_one_of_several() {
    let server = MockServer::start().await;
    let state = zone_state(&[
        ("app", "A", &["192.0.2.10"], 3600),
        ("pool", "A", &["192.0.2.10", "192.0.2.11"], 3600),
    ]);
    mount_stateful_zone(&server, "example.com", state.clone()).await;
    let provider = provider(&server);

    let record = provider
        .set_record("example.com", a_request("app", "192.0.2.20"))
        .await
        .unwrap();
    assert_eq!(record.ttl, 300);
    assert_eq!(
        state.lock().unwrap()[&("app".to_string(), "A".to_string())],
        (vec!["192.0.2.20".to_string()], 300)
    );

    // The same address with another TTL: the TTL of its own lone value.
    let mut slower = a_request("app", "192.0.2.20");
    slower.ttl = Some(600);
    assert_eq!(
        provider
            .set_record("example.com", slower)
            .await
            .unwrap()
            .ttl,
        600
    );
    assert_eq!(
        state.lock().unwrap()[&("app".to_string(), "A".to_string())],
        (vec!["192.0.2.20".to_string()], 600)
    );

    let error = provider
        .set_record("example.com", a_request("pool", "192.0.2.20"))
        .await
        .expect_err("which of the two would it replace?");
    assert!(
        matches!(&error, DnsError::RecordConflict { reason, .. }
            if reason.contains("192.0.2.10") && reason.contains("192.0.2.11")),
        "{error:?}"
    );
    assert_eq!(
        state.lock().unwrap()[&("pool".to_string(), "A".to_string())],
        (
            vec!["192.0.2.10".to_string(), "192.0.2.11".to_string()],
            3600
        )
    );

    // A name with no value of the type yet is created.
    provider
        .set_record("example.com", a_request("fresh", "192.0.2.30"))
        .await
        .unwrap();
    assert_eq!(
        state.lock().unwrap()[&("fresh".to_string(), "A".to_string())],
        (vec!["192.0.2.30".to_string()], 300)
    );
}

/// deSEC answers a zone lookup with the zone responsible for the name, so
/// once a child zone is deleted its parent answers for it. Record names
/// would then be rebased onto the parent, outside what this provider was
/// set up to manage: every record operation refuses instead.
#[tokio::test]
async fn record_operations_refuse_a_zone_that_now_resolves_to_its_parent() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "apps.example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    // Nothing in the parent is read or written.
    Mock::given(wiremock::matchers::path_regex("^/domains/example\\.com/"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let provider = provider(&server);
    let zone = "apps.example.com";
    let id = DeSecProvider::record_id("_acme-challenge", "TXT", "\"value\"");
    let request = || txt_request("_acme-challenge", "value");

    let refusals = [
        provider.list_records(zone).await.err(),
        provider
            .get_record(zone, "_acme-challenge", DnsRecordType::TXT)
            .await
            .err(),
        provider
            .get_records(zone, "_acme-challenge", DnsRecordType::TXT)
            .await
            .err(),
        provider.create_record(zone, request()).await.err(),
        provider.update_record(zone, &id, request()).await.err(),
        provider.set_record(zone, request()).await.err(),
        provider.delete_record(zone, &id).await.err(),
    ];
    for refusal in refusals {
        assert!(
            matches!(&refusal, Some(DnsError::ZoneNotFound(message))
                if message.contains("apps.example.com") && message.contains("example.com")),
            "{refusal:?}"
        );
    }

    // Verification still sees which zone answers, and compares the apex.
    assert_eq!(
        provider.get_zone(zone).await.unwrap().unwrap().name,
        "example.com"
    );
}

/// Verifying a zone, and the hostname preview that runs the same check,
/// need only read access to Temps, and deSEC has no request that evaluates a
/// token's write policy without writing. So the check reads, whatever the
/// token may write, and says that it confirms nothing about writes.
#[tokio::test]
async fn the_zone_access_check_only_reads_and_does_not_claim_write_access() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![domain_json("example.com")]))
        .mount(&server)
        .await;
    // A token whose policy forbids every write: any write is answered 403.
    for write in ["POST", "PUT", "PATCH", "DELETE"] {
        Mock::given(method(write))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_json(json!({"detail": "Insufficient token permissions."})),
            )
            .expect(0)
            .mount(&server)
            .await;
    }
    let provider = provider(&server);

    provider.check_zone_access("example.com").await.unwrap();
    provider
        .check_zone_access("apps.example.com")
        .await
        .unwrap();

    assert!(!provider.zone_access_check_confirms_writes());
    let requests = server.received_requests().await.unwrap();
    assert!(!requests.is_empty());
    assert!(
        requests
            .iter()
            .all(|request| request.method.as_str() == "GET"),
        "{:?}",
        requests
            .iter()
            .map(|request| format!("{} {}", request.method, request.url.path()))
            .collect::<Vec<_>>()
    );
}

/// A deSEC token policy allows or refuses writes per record set. The refusal
/// says which one and where to allow it, and it is about that record set
/// only: the same token still writes the ones its policy allows.
#[tokio::test]
async fn a_write_the_token_policy_refuses_names_the_record_and_the_policy() {
    let server = MockServer::start().await;
    mount_zone_lookup(&server).await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/_acme-challenge/TXT/"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/example.com/rrsets/allowed/TXT/"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .and(wiremock::matchers::body_partial_json(
            json!({"subname": "_acme-challenge"}),
        ))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_json(json!({"detail": "Insufficient token permissions."})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/domains/example.com/rrsets/"))
        .and(wiremock::matchers::body_partial_json(
            json!({"subname": "allowed"}),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(rrset_json("allowed", &["\"v\""])))
        .expect(1)
        .mount(&server)
        .await;
    let provider = provider(&server);

    let error = provider
        .create_record("example.com", txt_request("_acme-challenge", "proof"))
        .await
        .expect_err("the token's policy forbids the write");

    assert!(
        matches!(&error, DnsError::PermissionDenied(message)
            if message.contains("TXT records at _acme-challenge.example.com")
                && message.contains("token's policies at deSEC")
                && message.contains("Insufficient token permissions")),
        "{error:?}"
    );
    provider
        .create_record("example.com", txt_request("allowed", "v"))
        .await
        .unwrap();
    provider.check_zone_access("example.com").await.unwrap();
}

/// deSEC reports how each domain is delegated. A zone whose parent points
/// elsewhere serves nothing Temps writes, and is not shown as active.
#[tokio::test]
async fn zones_report_the_delegation_desec_found_instead_of_always_active() {
    let server = MockServer::start().await;
    let status = |nameserver_status: serde_json::Value, nameservers: &[&str]| {
        json!({
            "checked": "2026-01-01T00:00:00Z",
            "nameserver_status": nameserver_status,
            "nameservers": nameservers,
            "secure_since": null,
            "security_status": null
        })
    };
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .and(query_param("owns_qname", "delegated.example"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"name": "delegated.example", "minimum_ttl": 60,
             "status": status(json!("correctly_delegated"), &["ns1.desec.io.", "ns2.desec.org."])}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/domains/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"name": "delegated.example", "minimum_ttl": 60,
             "status": status(json!("correctly_delegated"), &["ns1.desec.io.", "ns2.desec.org."])},
            {"name": "elsewhere.example", "minimum_ttl": 60,
             "status": status(json!("other_provider"), &["ns.other.example."])},
            {"name": "parked.example", "minimum_ttl": 60,
             "status": status(json!("not_delegated"), &[])},
            {"name": "unchecked.example", "minimum_ttl": 60,
             "status": status(json!(null), &[])},
            {"name": "no-status.example", "minimum_ttl": 60}
        ])))
        .mount(&server)
        .await;
    let provider = provider(&server);

    let zones = provider.list_zones().await.unwrap();
    assert_eq!(
        zones
            .iter()
            .map(|zone| (zone.name.as_str(), zone.status.as_str()))
            .collect::<Vec<_>>(),
        [
            ("delegated.example", "active"),
            ("elsewhere.example", "other_provider"),
            ("parked.example", "not_delegated"),
            ("unchecked.example", "unknown"),
            ("no-status.example", "unknown"),
        ]
    );
    assert_eq!(zones[0].nameservers, ["ns1.desec.io", "ns2.desec.org"]);
    assert_eq!(zones[1].nameservers, ["ns.other.example"]);
    assert!(zones[2].nameservers.is_empty());

    // The single-zone lookup reads the first of them the same way.
    let zone = provider
        .get_zone("delegated.example")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(zone.status, "active");
    assert_eq!(zone.nameservers, ["ns1.desec.io", "ns2.desec.org"]);
    assert_eq!(zone.metadata["minimum_ttl"], "60");
}
