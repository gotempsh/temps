// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The console's HTTPS override, through the real `request_filter` hook.
//!
//! `console_force_https = true` outranks the operator's
//! `--disable-https-redirect` switch, but never `external_tls`, and a console
//! request whose TLS owner cannot be read is refused rather than guessed.
//! The database is a mock serving the settings row, so none of this needs
//! Docker.

use std::sync::Arc;

use sea_orm::{DatabaseBackend, DatabaseConnection, DbErr, MockDatabase};
use temps_entities::settings;

use super::order_tests::{fixture_with_db, get_on, send};
use crate::config::ProxyConfig;

const CONSOLE_HOST: &str = "console.example.test";

fn settings_row(external_tls: bool) -> settings::Model {
    let now = chrono::Utc::now();
    let app_settings = temps_config::AppSettings {
        external_url: Some(format!("http://{CONSOLE_HOST}")),
        console_force_https: Some(true),
        ..temps_config::AppSettings::default()
    };
    let mut data = serde_json::to_value(app_settings).expect("settings serialize");
    data["external_tls"] = serde_json::json!(external_tls);
    settings::Model {
        id: 1,
        data,
        created_at: now,
        updated_at: now,
    }
}

/// `rows` are served in order; after them every read fails, as an unreadable
/// settings row does.
fn db(rows: Vec<settings::Model>) -> Arc<DatabaseConnection> {
    let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
    for row in rows {
        mock = mock.append_query_results([vec![row]]);
    }
    Arc::new(
        mock.append_query_errors(
            (0..16).map(|_| DbErr::Custom("settings unavailable".to_string())),
        )
        .into_connection(),
    )
}

/// The kill switch is on and the proxy was started with `external_tls` off.
fn console_behind_kill_switch(rows: Vec<settings::Model>) -> super::order_tests::Fixture {
    let mut f = fixture_with_db(ProxyConfig::default(), db(rows));
    f.lb.disable_https_redirect = true;
    f.lb.external_tls = false;
    f
}

#[tokio::test]
async fn console_force_https_redirects_despite_the_kill_switch() {
    let f = console_behind_kill_switch(vec![settings_row(false); 4]);
    let reply = send(&f.lb, &get_on(CONSOLE_HOST, "/login?next=%2F"), "8.8.8.8").await;
    assert!(reply.answered, "the proxy must answer: {}", reply.head);
    assert!(reply.head.starts_with("HTTP/1.1 301"), "{}", reply.head);
    assert!(
        reply
            .head
            .to_ascii_lowercase()
            .contains(&format!("location: https://{CONSOLE_HOST}/login?next=%2f")),
        "{}",
        reply.head
    );
}

#[tokio::test]
async fn external_tls_in_the_stored_setting_stops_the_redirect() {
    // Started with `external_tls` off; `temps setup` turned it on since.
    let f = console_behind_kill_switch(vec![settings_row(true); 4]);
    let reply = send(&f.lb, &get_on(CONSOLE_HOST, "/"), "8.8.8.8").await;
    assert!(
        !reply.answered,
        "TLS ends in front: the request continues to the console, unanswered: {}",
        reply.head
    );
    assert_ne!(reply.status(), "http_to_https_redirect");
}

#[tokio::test]
async fn an_unreadable_external_tls_setting_is_refused_with_a_503() {
    // The settings snapshot loads, then the live `external_tls` read fails.
    let f = console_behind_kill_switch(vec![settings_row(false)]);
    let reply = send(&f.lb, &get_on(CONSOLE_HOST, "/"), "8.8.8.8").await;
    assert!(reply.answered, "{}", reply.head);
    assert!(reply.head.starts_with("HTTP/1.1 503"), "{}", reply.head);
    let head = reply.head.to_ascii_lowercase();
    assert!(head.contains("retry-after: 5"), "{head}");
    assert!(head.contains("cache-control: no-store"), "{head}");
    assert_eq!(reply.status(), "console_https_policy_unavailable");
}

/// A failed read is rate limited like a success: the next request does not
/// query again, so an outage is not one query per request. (Without the
/// backoff the second request would read the healthy row queued behind the
/// error and be let through.)
#[tokio::test]
async fn a_failed_external_tls_read_is_not_retried_by_every_request() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings_row(false)]])
            .append_query_errors([DbErr::Custom("settings unavailable".to_string())])
            .append_query_results([vec![settings_row(true)]])
            .into_connection(),
    );
    let mut f = fixture_with_db(ProxyConfig::default(), db);
    f.lb.disable_https_redirect = true;
    f.lb.external_tls = false;
    for attempt in 0..2 {
        let reply = send(&f.lb, &get_on(CONSOLE_HOST, "/"), "8.8.8.8").await;
        assert!(
            reply.head.starts_with("HTTP/1.1 503"),
            "request {attempt} must be refused without a fresh read: {}",
            reply.head
        );
    }
}

/// Without `--disable-https-redirect` the console still re-reads the stored
/// `external_tls`: `temps setup` turned it on after startup, so TLS ends in
/// front and a redirect would loop.
#[tokio::test]
async fn external_tls_switched_on_later_stops_the_redirect_without_the_kill_switch() {
    let mut f = fixture_with_db(ProxyConfig::default(), db(vec![settings_row(true); 4]));
    f.lb.disable_https_redirect = false;
    f.lb.external_tls = false;
    let reply = send(&f.lb, &get_on(CONSOLE_HOST, "/"), "8.8.8.8").await;
    assert!(
        !reply.answered,
        "TLS ends in front: the request continues to the console, unanswered: {}",
        reply.head
    );
}

/// ...and while it is still off, the explicit setting redirects as before.
#[tokio::test]
async fn console_force_https_redirects_without_the_kill_switch_while_tls_is_ours() {
    let mut f = fixture_with_db(ProxyConfig::default(), db(vec![settings_row(false); 4]));
    f.lb.disable_https_redirect = false;
    f.lb.external_tls = false;
    let reply = send(&f.lb, &get_on(CONSOLE_HOST, "/"), "8.8.8.8").await;
    assert!(reply.head.starts_with("HTTP/1.1 301"), "{}", reply.head);
}
