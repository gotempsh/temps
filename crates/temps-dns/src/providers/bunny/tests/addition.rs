// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Adding a record next to what a Bunny name already holds.

use super::*;

fn existing(flag: &str) -> serde_json::Value {
    let mut record = fixture_record(20, 0);
    record["Value"] = json!("192.0.2.2");
    record[flag] = json!(true);
    record
}

/// Bunny keeps a disabled record without publishing it, and answers for an
/// accelerated one with its own addresses.
#[tokio::test]
async fn a_disabled_or_accelerated_record_is_not_in_place() {
    for (flag, setting) in [
        ("Disabled", "Enable that record"),
        ("Accelerated", "CDN acceleration"),
    ] {
        let server = MockServer::start().await;
        zone_mocks(&server, vec![existing(flag)]).await;

        let error = provider(&server)
            .add_record_keeping_existing("example.com", request())
            .await
            .unwrap_err();

        assert!(matches!(error, DnsError::RecordConflict { .. }), "{error}");
        assert!(error.to_string().contains(setting), "{error}");
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }
}

#[tokio::test]
async fn a_create_without_a_usable_answer_is_not_confirmed() {
    for answer in [
        ResponseTemplate::new(504),
        ResponseTemplate::new(201).set_body_string("not json"),
    ] {
        let server = MockServer::start().await;
        zone_mocks(&server, vec![]).await;
        Mock::given(method("PUT"))
            .and(path("/dnszone/10/records"))
            .respond_with(answer)
            .mount(&server)
            .await;

        let error = provider(&server)
            .add_record_keeping_existing("example.com", request())
            .await
            .unwrap_err();

        assert!(
            matches!(error, DnsError::WriteUnconfirmed { .. }),
            "{error}"
        );
    }
}

/// The connection drops after the create was sent, which is not the same as
/// never having reached Bunny.
#[tokio::test]
async fn a_dropped_connection_leaves_only_a_sent_write_unconfirmed() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 1024];
        assert!(socket.read(&mut buffer).await.unwrap() > 0);
        // Dropping both ends the connection and refuses the next one.
    });
    let mut provider = provider(&MockServer::start().await);
    provider.base = format!("http://{address}");
    let body = BunnyProvider::payload(request(), "example.com").unwrap();

    let sent = provider
        .request(Method::PUT, "/dnszone/10/records", Some(&body))
        .await;
    server.await.unwrap();
    let never_sent = provider
        .request(Method::PUT, "/dnszone/10/records", Some(&body))
        .await;

    assert!(matches!(sent, Err(DnsError::WriteUnconfirmed { .. })));
    assert!(matches!(never_sent, Err(DnsError::ApiError(_))));
}
