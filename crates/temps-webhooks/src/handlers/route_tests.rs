// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Handler tests through the router: authentication, the read-permission
//! gate on received-mail and backup payloads, and failed lookups refusing
//! instead of skipping that gate. The service runs on a `MockDatabase`, so
//! each test lists the rows its handler reads, in order.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::Utc;
use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
use serde_json::{json, Value};
use temps_authz::{AuthContext, Permission};
use temps_core::audit::NoopAuditLogger;
use temps_core::RequestMetadata;
use tower::ServiceExt;

use super::{configure_routes, WebhookState};
use crate::service::WebhookService;

const PROJECT: i32 = 1;
const WEBHOOK: i32 = 10;
const DELIVERY: i32 = 100;

fn user() -> temps_entities::users::Model {
    let now = Utc::now();
    temps_entities::users::Model {
        id: 1,
        name: "Test User".to_string(),
        email: "test@example.com".to_string(),
        password_hash: None,
        email_verified: true,
        email_verification_token: None,
        email_verification_expires: None,
        password_reset_token: None,
        password_reset_expires: None,
        must_change_password: false,
        deleted_at: None,
        mfa_secret: None,
        mfa_enabled: false,
        mfa_recovery_codes: None,
        oidc_subject: None,
        oidc_provider_id: None,
        created_at: now,
        updated_at: now,
    }
}

fn key(permissions: &[Permission]) -> AuthContext {
    AuthContext::new_api_key(user(), None, Some(permissions.to_vec()), "key".into(), 7)
}

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "203.0.113.9".to_string(),
        user_agent: "temps-tests/1.0".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://temps.example.com".to_string(),
        scheme: "https".to_string(),
        host: "temps.example.com".to_string(),
        is_secure: true,
    }
}

fn mail_webhook() -> temps_entities::webhooks::Model {
    temps_entities::webhooks::Model {
        id: WEBHOOK,
        project_id: PROJECT,
        url: "https://hooks.example.net/in".to_string(),
        secret: None,
        events: r#"["email.received"]"#.to_string(),
        enabled: true,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn delivery(id: i32, event_type: &str) -> temps_entities::webhook_deliveries::Model {
    temps_entities::webhook_deliveries::Model {
        id,
        webhook_id: WEBHOOK,
        event_type: event_type.to_string(),
        event_id: format!("evt-{id}"),
        payload: r#"{"subject":"Your verification code"}"#.to_string(),
        success: true,
        status_code: Some(200),
        error_message: None,
        attempt_number: 1,
        delivery_id: Some(id),
        created_at: Utc::now(),
        delivered_at: Some(Utc::now()),
    }
}

fn app(db: MockDatabase) -> Router {
    let encryption = Arc::new(
        temps_core::EncryptionService::new(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap(),
    );
    let service = Arc::new(WebhookService::new(
        Arc::new(db.into_connection()),
        encryption,
    ));
    configure_routes().with_state(Arc::new(WebhookState::new(
        service,
        Arc::new(NoopAuditLogger),
    )))
}

fn offline() -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
}

async fn send(
    app: Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    auth: Option<AuthContext>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let mut request = request
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    request.extensions_mut().insert(metadata());
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

fn assert_needs(body: &Value, permission: &str) {
    assert_eq!(body["required_permission"], permission, "{body}");
    assert_eq!(
        body["type"], "https://temps.sh/probs/insufficient-permissions",
        "{body}"
    );
}

fn webhook_uri() -> String {
    format!("/projects/{PROJECT}/webhooks/{WEBHOOK}")
}

fn delivery_uri() -> String {
    format!("/projects/{PROJECT}/webhooks/{WEBHOOK}/deliveries/{DELIVERY}")
}

#[tokio::test]
async fn every_webhook_route_requires_authentication() {
    for (method, uri, body) in [
        ("GET", format!("/projects/{PROJECT}/webhooks"), None),
        (
            "POST",
            format!("/projects/{PROJECT}/webhooks"),
            Some(json!({"url": "https://hooks.example.net/in", "events": ["email.received"]})),
        ),
        ("GET", webhook_uri(), None),
        ("PUT", webhook_uri(), Some(json!({"enabled": false}))),
        ("DELETE", webhook_uri(), None),
        ("GET", format!("{}/deliveries", webhook_uri()), None),
        ("GET", delivery_uri(), None),
        ("POST", format!("{}/retry", delivery_uri()), None),
    ] {
        let (status, _) = send(app(offline()), method, &uri, body, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
}

// ── Subscribing ────────────────────────────────────────────────────────

#[tokio::test]
async fn subscribing_to_received_mail_without_emails_read_is_refused() {
    let (status, body) = send(
        app(offline()),
        "POST",
        &format!("/projects/{PROJECT}/webhooks"),
        Some(json!({"url": "https://hooks.example.net/in", "events": ["email.received"]})),
        Some(key(&[Permission::WebhooksCreate])),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_needs(&body, "emails:read");
}

// ── Updating ───────────────────────────────────────────────────────────

#[tokio::test]
async fn repointing_a_received_mail_webhook_without_emails_read_is_refused() {
    let db = offline().append_query_results([vec![mail_webhook()]]);
    let (status, body) = send(
        app(db),
        "PUT",
        &webhook_uri(),
        Some(json!({"url": "https://attacker.example.net/collect"})),
        Some(key(&[Permission::WebhooksWrite])),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_needs(&body, "emails:read");
}

#[tokio::test]
async fn an_update_whose_webhook_lookup_fails_is_refused_not_unchecked() {
    let db = offline().append_query_errors([DbErr::Custom("connection reset".into())]);
    let (status, body) = send(
        app(db),
        "PUT",
        &webhook_uri(),
        Some(json!({"url": "https://attacker.example.net/collect"})),
        Some(key(&[Permission::WebhooksWrite])),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("connection reset"),
        "{body}"
    );
}

#[tokio::test]
async fn an_update_with_emails_read_goes_through() {
    let mut disabled = mail_webhook();
    disabled.enabled = false;
    let db = offline()
        // The handler's read, the service's locked read, the UPDATE.
        .append_query_results([vec![mail_webhook()]])
        .append_query_results([vec![mail_webhook()]])
        .append_query_results([vec![disabled]]);
    let (status, body) = send(
        app(db),
        "PUT",
        &webhook_uri(),
        Some(json!({"enabled": false})),
        Some(key(&[Permission::WebhooksWrite, Permission::EmailsRead])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], WEBHOOK);
    assert_eq!(body["enabled"], false);
}

#[tokio::test]
async fn updating_another_projects_webhook_is_not_found() {
    let mut elsewhere = mail_webhook();
    elsewhere.project_id = PROJECT + 1;
    let db = offline().append_query_results([vec![elsewhere]]);
    let (status, _) = send(
        app(db),
        "PUT",
        &webhook_uri(),
        Some(json!({"enabled": false})),
        Some(key(&[Permission::WebhooksWrite, Permission::EmailsRead])),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── Reading deliveries ─────────────────────────────────────────────────

#[tokio::test]
async fn a_received_mail_delivery_needs_emails_read() {
    let rows = || {
        offline()
            .append_query_results([vec![mail_webhook()]])
            .append_query_results([vec![delivery(DELIVERY, "email.received")]])
    };
    let (status, body) = send(
        app(rows()),
        "GET",
        &delivery_uri(),
        None,
        Some(key(&[Permission::WebhooksRead])),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_needs(&body, "emails:read");

    let (status, body) = send(
        app(rows()),
        "GET",
        &delivery_uri(),
        None,
        Some(key(&[Permission::WebhooksRead, Permission::EmailsRead])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["event_type"], "email.received");
    assert!(body["payload"].as_str().unwrap().contains("verification"));
}

#[tokio::test]
async fn the_delivery_log_leaves_out_what_the_caller_may_not_read() {
    let db = offline()
        .append_query_results([vec![mail_webhook()]])
        .append_query_results([vec![
            delivery(DELIVERY, "email.received"),
            delivery(DELIVERY + 1, "deployment.succeeded"),
        ]]);
    let (status, body) = send(
        app(db),
        "GET",
        &format!("{}/deliveries", webhook_uri()),
        None,
        Some(key(&[Permission::WebhooksRead])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["event_type"].as_str().unwrap())
        .collect();
    assert_eq!(events, vec!["deployment.succeeded"]);
}

// ── Retrying ───────────────────────────────────────────────────────────

#[tokio::test]
async fn retrying_a_received_mail_delivery_without_emails_read_is_refused() {
    let db = offline()
        .append_query_results([vec![mail_webhook()]])
        .append_query_results([vec![delivery(DELIVERY, "email.received")]]);
    let (status, body) = send(
        app(db),
        "POST",
        &format!("{}/retry", delivery_uri()),
        None,
        Some(key(&[Permission::WebhooksWrite])),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_needs(&body, "emails:read");
}

#[tokio::test]
async fn a_retry_whose_lookup_fails_is_refused_not_unchecked() {
    // The webhook loads; the delivery lookup fails.
    let db = offline()
        .append_query_results([vec![mail_webhook()]])
        .append_query_errors([DbErr::Custom("connection reset".into())]);
    let (status, body) = send(
        app(db),
        "POST",
        &format!("{}/retry", delivery_uri()),
        None,
        Some(key(&[Permission::WebhooksWrite])),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("connection reset"),
        "{body}"
    );
}

#[tokio::test]
async fn a_retry_of_a_delivery_not_found_is_a_404_without_reaching_the_service() {
    // The webhook is found, the delivery is not. The mock answers nothing
    // more, so a service call would fail with a 500 instead of this 404.
    let db = offline()
        .append_query_results([vec![mail_webhook()]])
        .append_query_results([Vec::<temps_entities::webhook_deliveries::Model>::new()]);
    let (status, body) = send(
        app(db),
        "POST",
        &format!("{}/retry", delivery_uri()),
        None,
        Some(key(&[Permission::WebhooksWrite])),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // The same body as for a delivery in another webhook or project.
    let mut elsewhere = delivery(DELIVERY, "email.received");
    elsewhere.webhook_id = WEBHOOK + 1;
    let db = offline()
        .append_query_results([vec![mail_webhook()]])
        .append_query_results([vec![elsewhere]]);
    let (status, other) = send(
        app(db),
        "POST",
        &format!("{}/retry", delivery_uri()),
        None,
        Some(key(&[Permission::WebhooksWrite])),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{other}");
    assert_eq!(body["title"], other["title"]);
    assert_eq!(body["detail"], other["detail"]);
}
