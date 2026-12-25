// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Adding a record next to what a Namecheap name already holds.

use super::*;

/// A host switched off at Namecheap stays in its list without being served.
#[tokio::test]
async fn an_inactive_host_is_not_in_place() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(query_param("Command", "namecheap.domains.dns.getHosts"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<ApiResponse Status="OK"><CommandResponse><DomainDNSGetHostsResult>
                <host HostId="1" Name="@" Type="TXT" Address="site-verification=abc123" TTL="300" MXPref="10" IsActive="false" />
                <host HostId="2" Name="www" Type="TXT" Address="other=def456" TTL="300" MXPref="10" IsActive="true" />
            </DomainDNSGetHostsResult></CommandResponse></ApiResponse>"#,
        ))
        .mount(&server)
        .await;
    let provider = create_mock_provider(&server).await;
    let add = |name: &str, content: &str| {
        provider.add_record_keeping_existing(
            "example.com",
            DnsRecordRequest {
                name: name.to_string(),
                content: DnsRecordContent::TXT {
                    content: content.to_string(),
                },
                ttl: Some(300),
                proxied: false,
            },
        )
    };

    let error = add("@", "site-verification=abc123").await.unwrap_err();
    assert!(matches!(error, DnsError::RecordConflict { .. }), "{error}");
    assert!(error.to_string().contains("disabled"), "{error}");
    assert!(matches!(
        add("www", "other=def456").await,
        Ok(RecordAddition::AlreadyPresent(_))
    ));
}
