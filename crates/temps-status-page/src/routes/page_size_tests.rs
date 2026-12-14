// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The admin lists of a status page serve and echo a clamped `page_size`:
//! `0` is served as one and `101` as 100, instead of panicking the paginator.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use sea_orm::{DatabaseBackend, MockDatabase, Value};
use temps_core::{AuditLogger, AuditOperation, EncryptionService};
use tower::ServiceExt;

use super::maintenance::{create_maintenance_router, MaintenanceRoutesState};
use super::subscribers::{create_subscriber_router, SubscriberRoutesState};
use super::webhooks::{create_webhook_router, WebhookRoutesState};
use crate::services::maintenance::StatusPageMaintenanceService;
use crate::services::subscribers::{
    mailer::{MailReadiness, OutgoingMail, Sent},
    StatusPageSubscriberService, SubscriberMailer, SubscriptionError,
};
use crate::services::webhooks::{StatusPageWebhookService, TransportError, WebhookTransport};
use crate::services::{PublicStatusPageService, StatusSnapshotCache};

struct NoAudit;

#[async_trait]
impl AuditLogger for NoAudit {
    async fn create_audit_log(&self, _: &dyn AuditOperation) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

struct NoTransport;

#[async_trait]
impl WebhookTransport for NoTransport {
    async fn check(&self, _: &str) -> Result<(), TransportError> {
        Err(TransportError::Request)
    }
    async fn post(
        &self,
        _: &str,
        _: Vec<(&'static str, String)>,
        _: String,
    ) -> Result<u16, TransportError> {
        Err(TransportError::Request)
    }
}

struct NoMailer;

#[async_trait]
impl SubscriberMailer for NoMailer {
    async fn readiness(&self, _: Option<&str>) -> Result<MailReadiness, SubscriptionError> {
        panic!("a list never asks about mail");
    }
    async fn sender_granted(&self, _: &str, _: &[i32]) -> Result<bool, SubscriptionError> {
        panic!("a list never asks about mail");
    }
    async fn send(&self, _: OutgoingMail) -> Result<Sent, SubscriptionError> {
        panic!("a list never sends mail");
    }
}

fn admin() -> temps_authz::AuthContext {
    let now = chrono::Utc::now();
    let user = temps_entities::users::Model {
        id: 1,
        name: "Test".into(),
        email: "test@example.com".into(),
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
    };
    temps_authz::AuthContext::new_session(user, temps_authz::Role::Admin)
}

fn page() -> temps_entities::status_pages::Model {
    let now = chrono::Utc::now();
    temps_entities::status_pages::Model {
        id: 7,
        slug: "0123456789abcdef0123456789abcdef".to_string(),
        title: "Title".to_string(),
        description: None,
        is_published: true,
        published_at: Some(now),
        theme: "auto".to_string(),
        accent_color: None,
        logo_url: None,
        website_url: None,
        show_uptime_percentage: true,
        show_response_times: true,
        subscriptions_enabled: false,
        subscriptions_enabled_at: None,
        subscription_sender: None,
        subscription_sender_scoped: false,
        password_hash: None,
        password_version: 0,
        created_at: now,
        updated_at: now,
    }
}

fn row(column: &str, value: Value) -> Vec<BTreeMap<String, Value>> {
    vec![BTreeMap::from([(column.to_string(), value)])]
}

fn empty() -> Vec<BTreeMap<String, Value>> {
    Vec::new()
}

/// The two lookups `page_access_guard!` makes: the page exists, and it has no
/// components (so an instance admin is the only one allowed).
fn page_access(db: MockDatabase) -> MockDatabase {
    db.append_query_results([row("id", Value::Int(Some(7)))])
        .append_query_results([empty()])
}

fn config_service() -> Arc<temps_config::ConfigService> {
    let server_config = temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgres://localhost/test".to_string(),
        None,
        None,
    )
    .expect("a valid test config");
    Arc::new(temps_config::ConfigService::new(
        Arc::new(server_config),
        Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
    ))
}

async fn page_size_of(router: Router, uri: &str) -> serde_json::Value {
    let mut request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    request.extensions_mut().insert(admin());
    let response = router.oneshot(request).await.expect("infallible router");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let json: serde_json::Value = serde_json::from_slice(&body).expect("JSON body");
    json["page_size"].clone()
}

fn pages(db: &Arc<sea_orm::DatabaseConnection>) -> Arc<PublicStatusPageService> {
    Arc::new(PublicStatusPageService::new(
        db.clone(),
        config_service(),
        Arc::new(StatusSnapshotCache::new(db.clone())),
    ))
}

#[tokio::test]
async fn the_maintenance_list_serves_and_echoes_the_clamped_page_size() {
    for (requested, served) in [(0u64, 1u64), (101, 100)] {
        let db = Arc::new(
            page_access(MockDatabase::new(DatabaseBackend::Postgres))
                .append_query_results([row("id", Value::Int(Some(7)))])
                .append_query_results([row("num_items", Value::BigInt(Some(0)))])
                .append_query_results([
                    Vec::<temps_entities::status_page_maintenances::Model>::new(),
                ])
                .append_query_results([empty()])
                .into_connection(),
        );
        let state = Arc::new(MaintenanceRoutesState {
            maintenance: Arc::new(StatusPageMaintenanceService::new(
                db.clone(),
                Arc::new(StatusSnapshotCache::new(db.clone())),
            )),
            pages: pages(&db),
            audit: Arc::new(NoAudit),
            project_access_checker: None,
        });
        let got = page_size_of(
            create_maintenance_router(state),
            &format!("/status-pages/7/maintenances?page_size={requested}"),
        )
        .await;
        assert_eq!(got, served, "requested {requested}");
    }
}

#[tokio::test]
async fn the_webhook_list_serves_and_echoes_the_clamped_page_size() {
    for (requested, served) in [(0u64, 1u64), (101, 100)] {
        let db = Arc::new(
            page_access(MockDatabase::new(DatabaseBackend::Postgres))
                .append_query_results([row("id", Value::Int(Some(7)))])
                .append_query_results([row("num_items", Value::BigInt(Some(0)))])
                .append_query_results([Vec::<temps_entities::status_page_webhooks::Model>::new()])
                .into_connection(),
        );
        let state = Arc::new(WebhookRoutesState {
            webhooks: Arc::new(StatusPageWebhookService::new(
                db.clone(),
                Arc::new(StatusSnapshotCache::new(db.clone())),
                Arc::new(EncryptionService::new_from_password("test-only-key")),
                Arc::new(NoTransport),
            )),
            pages: pages(&db),
            audit: Arc::new(NoAudit),
            project_access_checker: None,
        });
        let got = page_size_of(
            create_webhook_router(state),
            &format!("/status-pages/7/webhooks?page_size={requested}"),
        )
        .await;
        assert_eq!(got, served, "requested {requested}");
    }
}

#[tokio::test]
async fn the_subscriber_list_serves_and_echoes_the_clamped_page_size() {
    for (requested, served) in [(0u64, 1u64), (101, 100)] {
        let db = Arc::new(
            page_access(MockDatabase::new(DatabaseBackend::Postgres))
                .append_query_results([vec![page()]])
                .append_query_results([row("num_items", Value::BigInt(Some(0)))])
                .append_query_results(
                    [Vec::<temps_entities::status_page_subscribers::Model>::new()],
                )
                .into_connection(),
        );
        let state = Arc::new(SubscriberRoutesState {
            subscribers: Arc::new(StatusPageSubscriberService::new(
                db.clone(),
                Arc::new(StatusSnapshotCache::new(db.clone())),
                Arc::new(EncryptionService::new_from_password("test-only-key")),
                Arc::new(NoMailer),
                config_service(),
            )),
            pages: pages(&db),
            audit: Arc::new(NoAudit),
            project_access_checker: None,
        });
        let got = page_size_of(
            create_subscriber_router(state),
            &format!("/status-pages/7/subscribers?page_size={requested}"),
        )
        .await;
        assert_eq!(got, served, "requested {requested}");
    }
}
