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
