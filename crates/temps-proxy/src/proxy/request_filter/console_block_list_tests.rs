// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The instance IP block list and the console.
//!
//! A `block` entry of the instance's IP access list is answered in
//! `early_request_filter`, from the client address alone and before the host
//! is looked at. These tests pin that it therefore covers the console and its
//! API when they are reached through the proxy, exactly as it covers an
//! application: a blocked address gets the 403 before the admin gate, the
//! console fallback or authentication run, and an address that is not blocked
//! goes on to the console.
//!
//! `allow` entries of that list enforce nothing here; restricting who may
//! reach the console is the admin gate's allowlist. The database is a mock,
//! so none of this needs Docker.

use std::sync::Arc;

use pingora_proxy::{ProxyHttp, Session};
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};
use temps_entities::{ip_access_control, settings};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::order_tests::{fixture_with_db, get_on, send, Fixture};
use crate::config::ProxyConfig;
use crate::service::ip_access_control_service::IpAccessControlService;

const CONSOLE_HOST: &str = "console.example.test";
/// Inside the blocked range below.
const BLOCKED_IP: &str = "203.0.113.77";
const CLEAN_IP: &str = "198.51.100.4";

fn settings_db() -> Arc<DatabaseConnection> {
    let now = chrono::Utc::now();
    let row = settings::Model {
        id: 1,
        data: serde_json::to_value(temps_config::AppSettings {
            external_url: Some(format!("https://{CONSOLE_HOST}")),
            ..temps_config::AppSettings::default()
        })
        .expect("settings serialize"),
        created_at: now,
        updated_at: now,
    };
    Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![row]; 16])
            .into_connection(),
    )
}

/// A proxy whose block list holds `203.0.113.0/24`, loaded the way the
/// running proxy loads it: from the stored `block` rules.
async fn fixture_with_blocked_range() -> Fixture {
    let now = chrono::Utc::now();
    let rules = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![ip_access_control::Model {
            id: 1,
            ip_address: "203.0.113.0/24".to_string(),
            action: "block".to_string(),
            reason: None,
            created_by: None,
            created_at: now,
            updated_at: now,
        }]])
        .into_connection();
    let block_list = IpAccessControlService::new(Arc::new(rules));
    block_list
        .refresh_blocklist()
        .await
        .expect("load the block rules");
    let mut f = fixture_with_db(ProxyConfig::default(), settings_db());
    f.lb.ip_access_control_service = Arc::new(block_list);
    f
}

/// Runs the early hook for a client at `ip` and returns whether it let the
/// request through, with whatever it wrote to the client.
async fn early(f: &Fixture, raw_request: &str, ip: &str) -> (bool, String) {
    let (mut client, server) = tokio::io::duplex(1024 * 1024);
    client
        .write_all(raw_request.as_bytes())
        .await
        .expect("write request");
    let mut session = Session::new_h1(Box::new(server) as pingora_core::protocols::Stream);
    assert!(
        session.read_request().await.expect("read request"),
        "request must parse"
    );
    let mut ctx = f.lb.new_ctx();
    let passed =
        f.lb.early_filter_for_client(&mut session, &mut ctx, ip.to_string())
            .await
            .is_ok();
    drop(session);
    let mut raw = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.read_to_end(&mut raw),
    )
    .await
    .expect("response in time")
    .expect("read response");
    (passed, String::from_utf8_lossy(&raw).to_string())
}

/// The console's pages and its API, sign-in included: a blocked address is
/// refused for each before anything about the host is decided.
#[tokio::test]
async fn a_blocked_address_is_refused_on_the_console_and_its_api() {
    let f = fixture_with_blocked_range().await;
    for path in [
        "/",
        "/settings/security",
        "/api/auth/login",
        "/api/projects",
        "/api/admin/gate-settings",
    ] {
        let (passed, response) = early(&f, &get_on(CONSOLE_HOST, path), BLOCKED_IP).await;
        assert!(!passed, "{path} must stop at the block list");
        assert!(response.starts_with("HTTP/1.1 403"), "{path}: {response}");
        assert!(
            response.contains("X-Blocked-Reason: IP address blocked"),
            "{path}: {response}"
        );
    }
}

/// The same holds whatever name the console is reached by: a bare address,
/// or a host nothing is routed to, which falls back to the console.
#[tokio::test]
async fn the_block_list_does_not_depend_on_the_host_the_console_is_reached_by() {
    let f = fixture_with_blocked_range().await;
    for host in ["192.0.2.10", "other.example.test", CONSOLE_HOST] {
        let (passed, response) = early(&f, &get_on(host, "/api/auth/login"), BLOCKED_IP).await;
        assert!(!passed, "{host}");
        assert!(response.starts_with("HTTP/1.1 403"), "{host}: {response}");
    }
}

/// An address outside the blocked range is not answered by the block list
/// and goes on to the console, so the 403 above is the block list's and not
/// the console host being refused for everyone.
#[tokio::test]
async fn an_address_that_is_not_blocked_reaches_the_console() {
    let f = fixture_with_blocked_range().await;
    let (passed, response) = early(&f, &get_on(CONSOLE_HOST, "/api/auth/login"), CLEAN_IP).await;
    assert!(passed, "{response}");
    assert!(response.is_empty(), "nothing is answered early: {response}");

    let reply = send(&f.lb, &get_on(CONSOLE_HOST, "/api/auth/login"), CLEAN_IP).await;
    assert!(!reply.answered, "forwarded to the console: {}", reply.head);
    assert_eq!(reply.status(), "no_project");
}

/// An `allow` entry is not an allowlist: with one stored and nothing blocked,
/// an address it does not name still reaches the console. Restricting the
/// console to named addresses is the admin gate's job.
#[tokio::test]
async fn an_allow_entry_does_not_restrict_the_console_to_the_addresses_it_names() {
    // `refresh_blocklist` asks for the `block` rules only; none are stored.
    let rules = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<ip_access_control::Model>::new()])
        .into_connection();
    let block_list = IpAccessControlService::new(Arc::new(rules));
    block_list.refresh_blocklist().await.expect("load");
    let mut f = fixture_with_db(ProxyConfig::default(), settings_db());
    f.lb.ip_access_control_service = Arc::new(block_list);

    let (passed, response) = early(&f, &get_on(CONSOLE_HOST, "/"), CLEAN_IP).await;
    assert!(passed, "{response}");
}
