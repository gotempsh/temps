// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// Integration-test crate: clippy's `allow-*-in-tests` only covers `#[test]`
// fns and `cfg(test)` modules, not the fixture helpers here, where a panic is
// the intended failure.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test fixtures; a panic fails the test"
)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use http_body_util::BodyExt;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, DatabaseBackend, MockDatabase};
use std::net::IpAddr;
use temps_auth::{AuthContext, Permission};
use temps_core::server_public_address::ServerPublicAddress;
use temps_core::{AuditLogger, AuditOperation, NoopTelemetryReporter, RequestMetadata};
use temps_dns::errors::DnsError;
use temps_dns::providers::{DnsRecord, DnsRecordRequest};
use temps_domains::address_record::{AddressRecordDns, AddressZone, DomainAddressRecordService};
use temps_domains::tls::{
    ChallengeData, ChallengeType, ProviderError, ProvisioningResult, ValidationResult,
};
use temps_domains::{
    Certificate, CertificateProvider, CertificateRepository, DefaultCertificateRepository,
    DomainAppState, DomainService, TlsService,
};
use tower::ServiceExt;

struct UnusedCertificateProvider;

#[async_trait]
impl CertificateProvider for UnusedCertificateProvider {
    async fn provision(
        &self,
        _domain: &str,
        _challenge: ChallengeType,
        _email: &str,
    ) -> Result<ProvisioningResult, ProviderError> {
        panic!("permission/inactive-provider tests must not provision a certificate")
    }

    async fn complete_challenge(
        &self,
        _domain: &str,
        _challenge_data: &ChallengeData,
        _email: &str,
    ) -> Result<Certificate, ProviderError> {
        panic!("permission/inactive-provider tests must not finalize a certificate")
    }

    fn supported_challenges(&self) -> Vec<ChallengeType> {
        vec![ChallengeType::Dns01]
    }

    async fn validate_prerequisites(
        &self,
        _domain: &str,
        _email: &str,
    ) -> Result<ValidationResult, ProviderError> {
        Ok(ValidationResult {
            is_valid: true,
            errors: vec![],
            warnings: vec![],
        })
    }

    async fn cancel_order(&self, _domain: &str) -> Result<(), ProviderError> {
        Ok(())
    }
}

#[derive(Default)]
struct RecordingAudit {
    operations: Mutex<Vec<String>>,
}

#[async_trait]
impl AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.operations
            .lock()
            .unwrap()
            .push(operation.operation_type());
        Ok(())
    }
}

/// Test double for handlers unrelated to sensitive-action gating -- always
/// allows, so these permission/routing tests don't need to know about it.
struct AllowAllSensitiveActions;

#[async_trait]
impl temps_core::SensitiveActionAuthorizer for AllowAllSensitiveActions {
    async fn authorize(
        &self,
        _action: &temps_core::SensitiveAction,
        _principal: &temps_core::SensitiveActionPrincipal,
    ) -> Result<temps_core::SensitiveActionDecision, temps_core::SensitiveActionAuthorizationError>
    {
        Ok(temps_core::SensitiveActionDecision::Allow)
    }
}

/// DNS for tests that never reach the address-record service.
struct UnusedAddressRecordDns;

#[async_trait]
impl AddressRecordDns for UnusedAddressRecordDns {
    async fn has_active_provider(&self) -> Result<bool, DnsError> {
        panic!("this test must not plan an address record")
    }
    async fn zone_for(&self, _fqdn: &str) -> Result<Option<AddressZone>, DnsError> {
        panic!("this test must not plan an address record")
    }
    async fn write(
        &self,
        _zone: &str,
        _fqdn: &str,
        _request: DnsRecordRequest,
        _proxied: bool,
    ) -> Result<DnsRecord, DnsError> {
        panic!("this test must not write an address record")
    }
}

struct FixedAddress(Option<IpAddr>);

#[async_trait]
impl ServerPublicAddress for FixedAddress {
    async fn detected_public_ip(&self) -> Option<IpAddr> {
        self.0
    }
}

fn unused_address_records() -> Arc<DomainAddressRecordService> {
    Arc::new(DomainAddressRecordService::new(
        Arc::new(UnusedAddressRecordDns),
        Arc::new(FixedAddress(None)),
    ))
}

fn test_user() -> temps_entities::users::Model {
    let now = chrono::Utc::now();
    temps_entities::users::Model {
        id: 42,
        name: "Domain operator".to_string(),
        email: "domains@example.com".to_string(),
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

fn auth(permissions: Vec<Permission>) -> AuthContext {
    AuthContext::new_api_key(
        test_user(),
        None,
        Some(permissions),
        "domain-governance-test".to_string(),
        1,
    )
}

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "domain-governance-router-test".to_string(),
        headers: Default::default(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

fn permission_router() -> axum::Router {
    // Empty MockDatabase: if either guard is moved below service access, the
    // test fails on an unexpected query instead of producing a false-positive 403.
    router_over(
        MockDatabase::new(DatabaseBackend::Postgres),
        Arc::new(RecordingAudit::default()),
    )
}

/// The domain routes over `db`, recording audits in `audit`.
fn router_over(db: MockDatabase, audit: Arc<RecordingAudit>) -> axum::Router {
    router_on(Arc::new(db.into_connection()), audit)
}

/// The domain routes over a real database connection.
fn router_on(db: Arc<sea_orm::DatabaseConnection>, audit: Arc<RecordingAudit>) -> axum::Router {
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
    let repository = Arc::new(DefaultCertificateRepository::new(
        db.clone(),
        encryption.clone(),
    ));
    let provider = Arc::new(UnusedCertificateProvider);
    let domain_service = Arc::new(DomainService::new(
        db.clone(),
        provider.clone(),
        repository.clone(),
        encryption,
    ));
    let state = Arc::new(DomainAppState {
        tls_service: Arc::new(TlsService::new(repository.clone(), provider).unwrap()),
        repository,
        domain_service,
        dns_provider_service: None,
        audit_service: audit,
        telemetry: Arc::new(NoopTelemetryReporter),
        sensitive_action_authorizer: Arc::new(AllowAllSensitiveActions),
        address_records: unused_address_records(),
    });
    temps_domains::configure_routes().with_state(state)
}

// ── Delete by id (`DELETE /domains/by-id/{domain_id}`) ─────────────────

async fn delete_by_id(
    router: axum::Router,
    permissions: Option<Vec<Permission>>,
) -> axum::response::Response {
    let mut request = Request::builder()
        .method(Method::DELETE)
        .uri("/domains/by-id/55")
        .body(Body::empty())
        .unwrap();
    if let Some(permissions) = permissions {
        request.extensions_mut().insert(auth(permissions));
    }
    request.extensions_mut().insert(metadata());
    router.oneshot(request).await.unwrap()
}

#[tokio::test]
async fn delete_by_id_checks_authentication_and_permission_before_any_lookup() {
    for (permissions, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(vec![]), StatusCode::FORBIDDEN),
        (Some(vec![Permission::DomainsRead]), StatusCode::FORBIDDEN),
    ] {
        let response = delete_by_id(permission_router(), permissions.clone()).await;
        assert_eq!(response.status(), expected, "{permissions:?}");
    }
}

#[tokio::test]
async fn delete_by_id_removes_a_duplicate_and_audits_it() {
    let mut duplicate = http01_domain("app.example.com");
    duplicate.superseded_at = Some(chrono::Utc::now());
    let audit = Arc::new(RecordingAudit::default());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![duplicate.clone()], vec![duplicate]])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);

    let response = delete_by_id(
        router_over(db, audit.clone()),
        Some(vec![Permission::DomainsDelete]),
    )
    .await;

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        *audit.operations.lock().unwrap(),
        vec!["DOMAIN_DELETED".to_string()]
    );
}

#[tokio::test]
async fn delete_by_id_of_a_missing_row_is_a_problem_naming_the_id() {
    let audit = Arc::new(RecordingAudit::default());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<temps_entities::domains::Model>::new()]);

    let response = delete_by_id(
        router_over(db, audit.clone()),
        Some(vec![Permission::DomainsDelete]),
    )
    .await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let content_type = response.headers()["content-type"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(content_type.contains("problem+json"), "{content_type}");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        problem["detail"].as_str().unwrap().contains("domain id 55"),
        "{problem}"
    );
    assert!(audit.operations.lock().unwrap().is_empty());
}

// ── A duplicate's id never reaches the live row of its name ────────────

/// A live `app.example.test` with an order and a pending challenge, and a
/// failed duplicate `App.example.test` (set aside for it) with a leftover
/// order of its own, as the canonical-row migration leaves them.
struct LiveAndDuplicate {
    live: temps_entities::domains::Model,
    live_order: temps_entities::acme_orders::Model,
    duplicate: temps_entities::domains::Model,
    duplicate_order: temps_entities::acme_orders::Model,
}

async fn seed_live_and_duplicate(db: &sea_orm::DatabaseConnection) -> LiveAndDuplicate {
    use temps_entities::{acme_orders, domains};
    let now = chrono::Utc::now();
    let live = domains::ActiveModel {
        domain: Set("app.example.test".to_string()),
        status: Set("pending_http".to_string()),
        is_wildcard: Set(false),
        verification_method: Set("http-01".to_string()),
        http_challenge_token: Set(Some("live-token".to_string())),
        http_challenge_key_authorization: Set(Some("live-token.key".to_string())),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    let duplicate = domains::ActiveModel {
        domain: Set("App.example.test".to_string()),
        status: Set("failed".to_string()),
        is_wildcard: Set(false),
        verification_method: Set("http-01".to_string()),
        superseded_at: Set(Some(now)),
        superseded_by_id: Set(Some(live.id)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    let order = |domain_id: i32, url: &str| acme_orders::ActiveModel {
        order_url: Set(url.to_string()),
        domain_id: Set(domain_id),
        email: Set("domains@example.com".to_string()),
        status: Set("pending".to_string()),
        identifiers: Set(serde_json::json!([])),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let live_order = order(live.id, "https://ca.example.test/order/live")
        .insert(db)
        .await
        .unwrap();
    let duplicate_order = order(duplicate.id, "https://ca.example.test/order/duplicate")
        .insert(db)
        .await
        .unwrap();
    LiveAndDuplicate {
        live,
        live_order,
        duplicate,
        duplicate_order,
    }
}

async fn send(
    router: axum::Router,
    method: Method,
    uri: &str,
    permissions: Vec<Permission>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(auth(permissions));
    request.extensions_mut().insert(metadata());
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
    )
}

/// Every row and order as stored, to show a refused request changed nothing.
async fn snapshot(
    db: &sea_orm::DatabaseConnection,
) -> (
    Vec<temps_entities::domains::Model>,
    Vec<temps_entities::acme_orders::Model>,
) {
    use sea_orm::{EntityTrait, QueryOrder};
    (
        temps_entities::domains::Entity::find()
            .order_by_asc(temps_entities::domains::Column::Id)
            .all(db)
            .await
            .unwrap(),
        temps_entities::acme_orders::Entity::find()
            .order_by_asc(temps_entities::acme_orders::Column::Id)
            .all(db)
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn certificate_routes_on_a_duplicate_id_are_refused_and_change_nothing() {
    let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
        println!("Database not available, skipping duplicate id route test");
        return;
    };
    let db = test_db.db.clone();
    let seeded = seed_live_and_duplicate(db.as_ref()).await;
    let before = snapshot(db.as_ref()).await;
    let audit = Arc::new(RecordingAudit::default());
    let id = seeded.duplicate.id;

    for (method, uri) in [
        (Method::DELETE, format!("/domains/{id}/order")),
        (Method::POST, format!("/domains/{id}/order")),
        (Method::POST, format!("/domains/{id}/order/finalize")),
    ] {
        let (status, problem) = send(
            router_on(db.clone(), audit.clone()),
            method.clone(),
            &uri,
            vec![Permission::DomainsWrite],
        )
        .await;

        assert_eq!(status, StatusCode::CONFLICT, "{method} {uri}: {problem}");
        assert_eq!(problem["title"], "Duplicate Domain", "{problem}");
        let detail = problem["detail"].as_str().unwrap();
        assert!(
            detail.contains(&format!("App.example.test (id {id})"))
                && detail.contains(&format!("app.example.test (id {})", seeded.live.id)),
            "{method} {uri}: the problem names both rows: {detail}"
        );
    }

    assert_eq!(snapshot(db.as_ref()).await, before);
    assert_eq!(before.1, vec![seeded.live_order, seeded.duplicate_order]);
    assert!(audit.operations.lock().unwrap().is_empty());
}

#[tokio::test]
async fn delete_by_name_with_a_duplicate_is_refused_listing_every_row() {
    let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
        println!("Database not available, skipping delete-by-name duplicate test");
        return;
    };
    let db = test_db.db.clone();
    let seeded = seed_live_and_duplicate(db.as_ref()).await;
    let before = snapshot(db.as_ref()).await;
    let audit = Arc::new(RecordingAudit::default());

    let (status, problem) = send(
        router_on(db.clone(), audit.clone()),
        Method::DELETE,
        "/domains/app.example.test",
        vec![Permission::DomainsDelete],
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(problem["title"], "Domain Name Has Duplicates", "{problem}");
    assert_eq!(
        problem["rows"],
        serde_json::json!([
            {"id": seeded.live.id, "domain": "app.example.test", "status": "pending_http", "live": true},
            {"id": seeded.duplicate.id, "domain": "App.example.test", "status": "failed", "live": false},
        ]),
        "{problem}"
    );
    assert!(
        problem["detail"].as_str().unwrap().contains("--id"),
        "{problem}"
    );
    assert_eq!(snapshot(db.as_ref()).await, before, "nothing was deleted");
    assert!(audit.operations.lock().unwrap().is_empty());

    // By id, the duplicate goes alone, with its leftover order.
    let (status, _) = send(
        router_on(db.clone(), audit.clone()),
        Method::DELETE,
        &format!("/domains/by-id/{}", seeded.duplicate.id),
        vec![Permission::DomainsDelete],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        snapshot(db.as_ref()).await,
        (vec![seeded.live.clone()], vec![seeded.live_order.clone()])
    );

    // With no duplicate left, the name deletes the live row as before.
    let (status, _) = send(
        router_on(db.clone(), audit.clone()),
        Method::DELETE,
        "/domains/App.Example.test",
        vec![Permission::DomainsDelete],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(snapshot(db.as_ref()).await, (vec![], vec![]));
}

async fn setup_dns_status(router: axum::Router, permissions: Vec<Permission>) -> StatusCode {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/domains/123/setup-dns")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"dns_provider_id":7}"#))
        .unwrap();
    request.extensions_mut().insert(auth(permissions));
    request.extensions_mut().insert(metadata());
    router.oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn test_setup_dns_with_only_domains_write_returns_forbidden_before_state_touch() {
    let status = setup_dns_status(permission_router(), vec![Permission::DomainsWrite]).await;

    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_setup_dns_with_only_dns_providers_write_returns_forbidden_before_state_touch() {
    let status = setup_dns_status(permission_router(), vec![Permission::DnsProvidersWrite]).await;

    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_setup_dns_inactive_provider_rejects_without_dns_or_audit_touch() {
    use temps_domains::tls::models::AcmeOrder;
    use temps_entities::{dns_managed_domains, dns_providers};

    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping inactive-provider router test: {error}");
            return;
        }
        Err(error) => panic!("failed to create test database: {error}"),
    };
    let db = test_db.db.clone();
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
    let repository = Arc::new(DefaultCertificateRepository::new(
        db.clone(),
        encryption.clone(),
    ));
    let certificate_provider = Arc::new(UnusedCertificateProvider);
    let domain_service = Arc::new(DomainService::new(
        db.clone(),
        certificate_provider.clone(),
        repository.clone(),
        encryption.clone(),
    ));
    let domain = domain_service
        .create_domain("app.example.com", "dns-01")
        .await
        .expect("create domain");
    repository
        .save_acme_order(AcmeOrder {
            id: 0,
            order_url: "https://acme.test/order/1".to_string(),
            domain_id: domain.id,
            email: "acme@example.com".to_string(),
            status: "pending".to_string(),
            identifiers: serde_json::json!([]),
            authorizations: Some(serde_json::json!({
                "dns_txt_records": [{
                    "name": "_acme-challenge.app.example.com",
                    "value": "must-not-be-published"
                }]
            })),
            finalize_url: None,
            certificate_url: None,
            error: None,
            error_type: None,
            token: Some("token".to_string()),
            key_authorization: Some("key-auth".to_string()),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::days(1)),
        })
        .await
        .expect("save order");
    let provider = dns_providers::ActiveModel {
        name: Set("disabled-provider".to_string()),
        provider_type: Set("manual".to_string()),
        // Deliberately invalid ciphertext: a regression that initializes the
        // provider before checking is_active turns this request into a 500.
        credentials: Set("not-valid-ciphertext".to_string()),
        is_active: Set(false),
        description: Set(None),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert inactive provider");
    dns_managed_domains::ActiveModel {
        provider_id: Set(provider.id),
        domain: Set("example.com".to_string()),
        auto_manage: Set(false),
        verified: Set(true),
        generated_hostname_mode: Set("standard".to_string()),
        sync_generated_records: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert managed domain");

    let dns_provider_service = Arc::new(temps_dns::services::DnsProviderService::new(
        db.clone(),
        encryption,
    ));
    let audit = Arc::new(RecordingAudit::default());
    let state = Arc::new(DomainAppState {
        tls_service: Arc::new(TlsService::new(repository.clone(), certificate_provider).unwrap()),
        repository,
        domain_service,
        dns_provider_service: Some(dns_provider_service),
        audit_service: audit.clone(),
        telemetry: Arc::new(NoopTelemetryReporter),
        sensitive_action_authorizer: Arc::new(AllowAllSensitiveActions),
        address_records: unused_address_records(),
    });

    let mut request = Request::builder()
        .method(Method::POST)
        .uri(format!("/domains/{}/setup-dns", domain.id))
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"dns_provider_id":{}}}"#,
            provider.id
        )))
        .unwrap();
    request.extensions_mut().insert(auth(vec![
        Permission::DomainsWrite,
        Permission::DnsProvidersWrite,
    ]));
    request.extensions_mut().insert(metadata());
    let response = temps_domains::configure_routes()
        .with_state(state)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(problem["title"], "DNS Provider Is Inactive");
    assert!(problem["detail"]
        .as_str()
        .unwrap()
        .contains("disabled-provider"));
    assert!(
        audit.operations.lock().unwrap().is_empty(),
        "rejected inactive providers must not emit a successful DNS setup audit"
    );
}

#[tokio::test]
#[serial_test::serial(dns_governance_db)]
async fn test_setup_dns_normalized_zone_ambiguity_returns_conflict() {
    use temps_domains::tls::models::AcmeOrder;
    use temps_entities::{dns_managed_domains, dns_providers};

    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping setup-DNS ambiguity test: {error}");
            return;
        }
        Err(error) => panic!("failed to create test database: {error}"),
    };
    let db = test_db.db.clone();
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
    let repository = Arc::new(DefaultCertificateRepository::new(
        db.clone(),
        encryption.clone(),
    ));
    let certificate_provider = Arc::new(UnusedCertificateProvider);
    let domain_service = Arc::new(DomainService::new(
        db.clone(),
        certificate_provider.clone(),
        repository.clone(),
        encryption.clone(),
    ));
    let domain = domain_service
        .create_domain("app.example.com", "dns-01")
        .await
        .expect("create domain");
    repository
        .save_acme_order(AcmeOrder {
            id: 0,
            order_url: "https://acme.test/order/ambiguity".to_string(),
            domain_id: domain.id,
            email: "acme@example.com".to_string(),
            status: "pending".to_string(),
            identifiers: serde_json::json!([]),
            authorizations: Some(serde_json::json!({
                "dns_txt_records": [{
                    "name": "_acme-challenge.app.example.com",
                    "value": "must-not-be-published"
                }]
            })),
            finalize_url: None,
            certificate_url: None,
            error: None,
            error_type: None,
            token: Some("token".to_string()),
            key_authorization: Some("key-auth".to_string()),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::days(1)),
        })
        .await
        .expect("save order");
    let provider = dns_providers::ActiveModel {
        name: Set("ambiguous-provider".to_string()),
        provider_type: Set("manual".to_string()),
        credentials: Set("not-valid-ciphertext".to_string()),
        is_active: Set(true),
        description: Set(None),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert provider");
    for zone in ["example.com", "  *.EXAMPLE.COM. "] {
        dns_managed_domains::ActiveModel {
            provider_id: Set(provider.id),
            domain: Set(zone.to_string()),
            auto_manage: Set(false),
            verified: Set(true),
            generated_hostname_mode: Set("standard".to_string()),
            sync_generated_records: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert equivalent managed zone");
    }

    let dns_provider_service =
        Arc::new(temps_dns::services::DnsProviderService::new(db, encryption));
    let state = Arc::new(DomainAppState {
        tls_service: Arc::new(TlsService::new(repository.clone(), certificate_provider).unwrap()),
        repository,
        domain_service,
        dns_provider_service: Some(dns_provider_service),
        audit_service: Arc::new(RecordingAudit::default()),
        telemetry: Arc::new(NoopTelemetryReporter),
        sensitive_action_authorizer: Arc::new(AllowAllSensitiveActions),
        address_records: unused_address_records(),
    });
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(format!("/domains/{}/setup-dns", domain.id))
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"dns_provider_id":{}}}"#,
            provider.id
        )))
        .unwrap();
    request.extensions_mut().insert(auth(vec![
        Permission::DomainsWrite,
        Permission::DnsProvidersWrite,
    ]));
    request.extensions_mut().insert(metadata());

    let response = temps_domains::configure_routes()
        .with_state(state)
        .oneshot(request)
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(problem["title"], "Ambiguous Managed DNS Zone");
    assert!(problem["detail"].as_str().unwrap().contains("example.com"));
    assert!(!problem["detail"]
        .as_str()
        .unwrap()
        .contains("must-not-be-published"));
}

#[tokio::test]
async fn certificate_settings_permissions_precede_database_access() {
    for method in [Method::GET, Method::PUT] {
        for authenticated in [false, true] {
            let mut request = Request::builder().method(method.clone())
                .uri("/domains/123/certificate-settings")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"challenge_type":"http-01","renewal_days":30,"alert_days":7,"alerts_enabled":true}"#)).unwrap();
            if authenticated {
                request.extensions_mut().insert(auth(vec![]));
            }
            request.extensions_mut().insert(metadata());
            let response = permission_router().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                if authenticated {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::UNAUTHORIZED
                }
            );
        }
    }
}

// ── HTTP-01 address record (`/domains/{domain_id}/address-record`) ──────

/// `example.com` at a Cloudflare provider, optionally limited to a record
/// scope, holding an unowned `taken` A record. Writes follow the
/// managed-record contract: an existing record is a conflict naming it.
struct ZoneDns {
    scope: Option<Vec<&'static str>>,
    writes: Mutex<Vec<String>>,
}

#[async_trait]
impl AddressRecordDns for ZoneDns {
    async fn has_active_provider(&self) -> Result<bool, DnsError> {
        Ok(true)
    }
    async fn zone_for(&self, _fqdn: &str) -> Result<Option<AddressZone>, DnsError> {
        Ok(Some(AddressZone {
            provider_id: 7,
            provider_name: "Cloudflare".into(),
            provider_type: "cloudflare".into(),
            zone: "example.com".into(),
            record_scope: self
                .scope
                .as_ref()
                .and_then(|scope| temps_dns::providers::RecordScope::parse(scope).unwrap()),
            capabilities: temps_dns::providers::DnsProviderCapabilities {
                a_record: true,
                proxy: true,
                ..Default::default()
            },
            per_record_writes: true,
        }))
    }
    async fn write(
        &self,
        _zone: &str,
        fqdn: &str,
        request: DnsRecordRequest,
        proxied: bool,
    ) -> Result<DnsRecord, DnsError> {
        self.writes.lock().unwrap().push(fqdn.to_string());
        if request.name == "taken" {
            return Err(DnsError::RecordConflict {
                domain: "example.com".into(),
                name: "taken".into(),
                record_type: "A".into(),
                reason: "an existing record with this name (198.51.100.7) is not managed by temps, and temps never overwrites a record it does not manage".into(),
            });
        }
        Ok(DnsRecord {
            id: Some("new".into()),
            zone: "example.com".into(),
            name: request.name,
            fqdn: fqdn.into(),
            content: request.content,
            ttl: 300,
            proxied,
            metadata: Default::default(),
        })
    }
}

fn http01_domain(name: &str) -> temps_entities::domains::Model {
    let now = chrono::Utc::now();
    temps_entities::domains::Model {
        id: 55,
        domain: name.into(),
        certificate: None,
        private_key: None,
        expiration_time: None,
        last_renewed: None,
        status: "challenge_requested".into(),
        dns_challenge_token: None,
        dns_challenge_value: None,
        http_challenge_token: None,
        http_challenge_key_authorization: None,
        last_error: None,
        last_error_type: None,
        is_wildcard: false,
        verification_method: "http-01".into(),
        on_demand_backoff_until: None,
        on_demand_failure_streak: 0,
        on_demand_last_failure_at: None,
        failure_cause: None,
        superseded_at: None,
        superseded_by_id: None,
        original_domain: None,
        created_at: now,
        updated_at: now,
    }
}

/// A router whose database answers one domain lookup with `domain` (none
/// when `None`), over `dns` and a server at 203.0.113.10.
fn address_record_router(
    domain: Option<temps_entities::domains::Model>,
    dns: Arc<ZoneDns>,
    audit: Arc<RecordingAudit>,
) -> axum::Router {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![domain.into_iter().collect::<Vec<_>>()])
            .into_connection(),
    );
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
    let repository = Arc::new(DefaultCertificateRepository::new(
        db.clone(),
        encryption.clone(),
    ));
    let provider = Arc::new(UnusedCertificateProvider);
    let domain_service = Arc::new(DomainService::new(
        db,
        provider.clone(),
        repository.clone(),
        encryption,
    ));
    let state = Arc::new(DomainAppState {
        tls_service: Arc::new(TlsService::new(repository.clone(), provider).unwrap()),
        repository,
        domain_service,
        dns_provider_service: None,
        audit_service: audit,
        telemetry: Arc::new(NoopTelemetryReporter),
        sensitive_action_authorizer: Arc::new(AllowAllSensitiveActions),
        address_records: Arc::new(DomainAddressRecordService::new(
            dns,
            Arc::new(FixedAddress(Some("203.0.113.10".parse().unwrap()))),
        )),
    });
    temps_domains::configure_routes().with_state(state)
}

fn zone_dns(scope: Option<Vec<&'static str>>) -> Arc<ZoneDns> {
    Arc::new(ZoneDns {
        scope,
        writes: Mutex::new(Vec::new()),
    })
}

async fn address_record_call(
    router: axum::Router,
    method: Method,
    permissions: Option<Vec<Permission>>,
    body: &str,
) -> (StatusCode, Option<String>, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri("/domains/55/address-record")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    if let Some(permissions) = permissions {
        request.extensions_mut().insert(auth(permissions));
    }
    request.extensions_mut().insert(metadata());
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .map(|value| value.to_str().unwrap().to_string());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    (status, content_type, json)
}

const WRITE: [Permission; 2] = [Permission::DomainsWrite, Permission::DnsProvidersWrite];
const READ: [Permission; 2] = [Permission::DomainsRead, Permission::DnsProvidersRead];

#[tokio::test]
async fn address_record_requires_authentication() {
    for method in [Method::GET, Method::POST] {
        let dns = zone_dns(None);
        let (status, _, _) = address_record_call(
            address_record_router(None, dns.clone(), Arc::default()),
            method.clone(),
            None,
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}");
        assert!(dns.writes.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn address_record_permissions_are_checked_before_any_lookup() {
    // The database has no domain row queued: a guard moved below the
    // lookup would fail on the empty mock instead of answering 403.
    for (method, permissions) in [
        (Method::GET, vec![Permission::DomainsRead]),
        (Method::GET, vec![Permission::DnsProvidersRead]),
        (Method::POST, vec![Permission::DomainsWrite]),
        (Method::POST, vec![Permission::DnsProvidersWrite]),
        (Method::POST, READ.to_vec()),
    ] {
        let dns = zone_dns(None);
        let audit = Arc::new(RecordingAudit::default());
        let (status, content_type, problem) = address_record_call(
            address_record_router(None, dns.clone(), audit.clone()),
            method.clone(),
            Some(permissions.clone()),
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {permissions:?}");
        assert_eq!(content_type.as_deref(), Some("application/problem+json"));
        assert!(problem["title"].is_string(), "{problem}");
        assert!(dns.writes.lock().unwrap().is_empty());
        assert!(audit.operations.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn address_record_plan_names_provider_zone_and_value() {
    let (status, _, plan) = address_record_call(
        address_record_router(
            Some(http01_domain("app.apps.example.com")),
            zone_dns(None),
            Arc::default(),
        ),
        Method::GET,
        Some(READ.to_vec()),
        "",
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["availability"], "ready");
    assert_eq!(plan["name"], "app.apps.example.com");
    assert_eq!(plan["record_type"], "A");
    assert_eq!(plan["value"], "203.0.113.10");
    assert_eq!(plan["zone"], "example.com");
    assert_eq!(plan["provider"]["name"], "Cloudflare");
    assert_eq!(plan["proxy"]["default_proxied"], false);
}

#[tokio::test]
async fn address_record_is_created_and_audited() {
    let dns = zone_dns(None);
    let audit = Arc::new(RecordingAudit::default());
    let (status, _, created) = address_record_call(
        address_record_router(
            Some(http01_domain("app.example.com")),
            dns.clone(),
            audit.clone(),
        ),
        Method::POST,
        Some(WRITE.to_vec()),
        "{}",
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["name"], "app.example.com");
    assert_eq!(created["record_type"], "A");
    assert_eq!(created["value"], "203.0.113.10");
    assert_eq!(created["proxied"], false);
    assert_eq!(created["zone"], "example.com");
    assert_eq!(*dns.writes.lock().unwrap(), vec!["app.example.com"]);
    assert_eq!(
        *audit.operations.lock().unwrap(),
        vec!["DOMAIN_ADDRESS_RECORD_CREATED"]
    );
}

#[tokio::test]
async fn address_record_outside_the_provider_scope_is_a_problem_naming_record_and_scope() {
    let dns = zone_dns(Some(vec!["apps.example.com"]));
    let audit = Arc::new(RecordingAudit::default());
    let (status, content_type, problem) = address_record_call(
        address_record_router(
            Some(http01_domain("evilapps.example.com")),
            dns.clone(),
            audit.clone(),
        ),
        Method::POST,
        Some(WRITE.to_vec()),
        "{}",
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(content_type.as_deref(), Some("application/problem+json"));
    assert!(problem["title"].is_string(), "{problem}");
    let detail = problem["detail"].as_str().unwrap();
    assert!(detail.contains("'evilapps.example.com'"), "{detail}");
    assert!(detail.contains("apps.example.com"), "{detail}");
    assert!(dns.writes.lock().unwrap().is_empty());
    assert_eq!(
        *audit.operations.lock().unwrap(),
        vec!["DOMAIN_ADDRESS_RECORD_CREATE_FAILED"]
    );
}

#[tokio::test]
async fn address_record_over_an_unowned_record_is_a_conflict_naming_its_value() {
    let (status, content_type, problem) = address_record_call(
        address_record_router(
            Some(http01_domain("taken.example.com")),
            zone_dns(None),
            Arc::default(),
        ),
        Method::POST,
        Some(WRITE.to_vec()),
        "{}",
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(content_type.as_deref(), Some("application/problem+json"));
    let detail = problem["detail"].as_str().unwrap();
    assert!(detail.contains("'taken'"), "{detail}");
    assert!(detail.contains("198.51.100.7"), "{detail}");
}

#[tokio::test]
async fn address_record_for_a_missing_domain_is_not_found() {
    let (status, content_type, problem) = address_record_call(
        address_record_router(None, zone_dns(None), Arc::default()),
        Method::POST,
        Some(WRITE.to_vec()),
        "{}",
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
    assert_eq!(content_type.as_deref(), Some("application/problem+json"));
    assert!(problem["detail"].as_str().unwrap().contains("55"));
}

/// Starts an HTTP-01 challenge, or cannot place the order at all.
struct Http01Provider {
    reachable: bool,
}

const VALIDATION_URL: &str = "https://acme.test/challenge/1";

#[async_trait]
impl CertificateProvider for Http01Provider {
    async fn provision(
        &self,
        domain: &str,
        challenge: ChallengeType,
        _email: &str,
    ) -> Result<ProvisioningResult, ProviderError> {
        assert_eq!(challenge, ChallengeType::Http01);
        if !self.reachable {
            return Err(ProviderError::Acme("the CA did not answer".to_string()));
        }
        Ok(ProvisioningResult::Challenge(ChallengeData {
            challenge_type: ChallengeType::Http01,
            domain: domain.to_string(),
            token: "challenge-token".to_string(),
            key_authorization: "challenge-token.thumbprint".to_string(),
            validation_url: Some(VALIDATION_URL.to_string()),
            dns_txt_records: vec![],
            order_url: Some("https://acme.test/order/1".to_string()),
        }))
    }

    async fn complete_challenge(
        &self,
        _domain: &str,
        _challenge_data: &ChallengeData,
        _email: &str,
    ) -> Result<Certificate, ProviderError> {
        panic!("provisioning over HTTP-01 starts the challenge and does not complete it")
    }

    fn supported_challenges(&self) -> Vec<ChallengeType> {
        vec![ChallengeType::Http01]
    }

    async fn validate_prerequisites(
        &self,
        _domain: &str,
        _email: &str,
    ) -> Result<ValidationResult, ProviderError> {
        Ok(ValidationResult {
            is_valid: true,
            errors: vec![],
            warnings: vec![],
        })
    }

    async fn cancel_order(&self, _domain: &str) -> Result<(), ProviderError> {
        Ok(())
    }
}

#[derive(Default)]
struct RecordingTelemetry(Mutex<Vec<String>>);

impl temps_core::telemetry::TelemetryReporter for RecordingTelemetry {
    fn report(&self, event: temps_core::telemetry::TelemetryEvent) {
        self.0.lock().unwrap().push(event.event_type);
    }

    fn is_enabled(&self) -> bool {
        true
    }
}

/// `POST /domains/{domain}/provision` for an HTTP-01 domain, then the domain
/// and its ACME order as the API shows them. `None` without Docker.
async fn provision_http01(
    reachable: bool,
) -> Option<(
    StatusCode,
    serde_json::Value,
    serde_json::Value,
    serde_json::Value,
    Vec<String>,
)> {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping HTTP-01 provisioning test: {error}");
            return None;
        }
        Err(error) => panic!("failed to create test database: {error}"),
    };
    let db = test_db.db.clone();
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
    let repository = Arc::new(DefaultCertificateRepository::new(
        db.clone(),
        encryption.clone(),
    ));
    let provider = Arc::new(Http01Provider { reachable });
    let telemetry = Arc::new(RecordingTelemetry::default());
    // Wired as the plugin wires it: both report to the same telemetry.
    let domain_service = Arc::new(
        DomainService::new(db.clone(), provider.clone(), repository.clone(), encryption)
            .with_telemetry(telemetry.clone()),
    );
    domain_service
        .create_domain("app.example.com", "http-01")
        .await
        .expect("create domain");
    let state = Arc::new(DomainAppState {
        tls_service: Arc::new(TlsService::new(repository.clone(), provider).unwrap()),
        repository,
        domain_service,
        dns_provider_service: None,
        audit_service: Arc::new(RecordingAudit::default()),
        telemetry: telemetry.clone(),
        sensitive_action_authorizer: Arc::new(AllowAllSensitiveActions),
        address_records: unused_address_records(),
    });
    let router = temps_domains::configure_routes().with_state(state);
    let call = |method: Method, uri: &str| {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(auth(vec![
            Permission::DomainsRead,
            Permission::DomainsWrite,
        ]));
        request.extensions_mut().insert(metadata());
        let router = router.clone();
        async move {
            let response = router.oneshot(request).await.unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            )
        }
    };
    let (status, body) = call(Method::POST, "/domains/app.example.com/provision").await;
    let (_, domain) = call(Method::GET, "/domains/by-host/app.example.com").await;
    let (_, order) = call(Method::GET, &format!("/domains/{}/order", domain["id"])).await;
    let events = std::mem::take(&mut *telemetry.0.lock().unwrap());
    Some((status, body, domain, order, events))
}

/// #2507: a challenge that was started is pending, not a failure with a
/// success status.
#[tokio::test]
async fn a_started_http01_challenge_answers_202_pending() {
    let Some((status, body, domain, order, events)) = provision_http01(true).await else {
        return;
    };
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        body,
        serde_json::json!({
            "type": "pending",
            "domain": "app.example.com",
            "txt_records": [],
            "status": "challenge_requested",
        })
    );
    assert!(
        events.is_empty(),
        "nothing failed or was issued: {events:?}"
    );
    assert_eq!(domain["status"], "challenge_requested", "{domain}");
    assert_eq!(domain["last_error"], serde_json::Value::Null, "{domain}");
    assert_eq!(domain["last_error_type"], serde_json::Value::Null);
    // The order is stored, so finalizing it (what the CLI and the console
    // offer next) finds it.
    assert_eq!(
        order["order"]["order_url"], "https://acme.test/order/1",
        "{order}"
    );
    assert_eq!(order["order"]["status"], "pending", "{order}");
}

#[tokio::test]
async fn an_http01_order_that_cannot_be_placed_is_still_a_failure() {
    let Some((status, body, _, _, events)) = provision_http01(false).await else {
        return;
    };
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["type"], "error", "{body}");
    assert_eq!(body["code"], "PROVISION_FAILED", "{body}");
    assert_eq!(
        events,
        [temps_core::telemetry::TelemetryEventKind::SslCertificateFailed.as_str()]
    );
}

/// What happens while the CA is asked to finalize a renewal's order.
#[derive(Clone, Copy, PartialEq)]
enum WhileFinalizing {
    Cancelled,
    Imported,
    /// The CA rejects the challenge, for good.
    Invalidated,
    /// The CA cannot be reached; the order stays.
    Unreachable,
}

struct InterruptedProvider {
    then: WhileFinalizing,
    order: Http01Provider,
    service: std::sync::OnceLock<Arc<DomainService>>,
    repository: Arc<DefaultCertificateRepository>,
}

#[async_trait]
impl CertificateProvider for InterruptedProvider {
    async fn provision(
        &self,
        domain: &str,
        challenge: ChallengeType,
        email: &str,
    ) -> Result<ProvisioningResult, ProviderError> {
        self.order.provision(domain, challenge, email).await
    }

    async fn complete_challenge(
        &self,
        domain: &str,
        _challenge_data: &ChallengeData,
        _email: &str,
    ) -> Result<Certificate, ProviderError> {
        let certificate = |pem: &str| Certificate {
            id: 0,
            domain: domain.to_string(),
            certificate_pem: pem.to_string(),
            private_key_pem: format!("{pem} key"),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(90),
            last_renewed: Some(chrono::Utc::now()),
            is_wildcard: false,
            verification_method: "manual".to_string(),
            status: temps_domains::tls::CertificateStatus::Active,
        };
        match self.then {
            WhileFinalizing::Cancelled => {
                let service = self.service.get().expect("the service");
                service.cancel_order(domain).await.expect("cancel");
            }
            WhileFinalizing::Imported => {
                self.repository
                    .save_certificate(certificate("imported certificate"))
                    .await
                    .expect("import");
            }
            WhileFinalizing::Invalidated => {
                return Err(ProviderError::ChallengeInvalidated {
                    domain: domain.to_string(),
                    order_url: "https://acme.test/order/1".to_string(),
                    detail: "the challenge file was not found".to_string(),
                })
            }
            WhileFinalizing::Unreachable => {
                return Err(ProviderError::Network("connection reset".to_string()))
            }
        }
        Ok(certificate("renewed certificate"))
    }

    fn supported_challenges(&self) -> Vec<ChallengeType> {
        self.order.supported_challenges()
    }

    async fn validate_prerequisites(
        &self,
        domain: &str,
        email: &str,
    ) -> Result<ValidationResult, ProviderError> {
        self.order.validate_prerequisites(domain, email).await
    }

    async fn cancel_order(&self, _domain: &str) -> Result<(), ProviderError> {
        Ok(())
    }
}

/// `POST /domains/{domain}/renew` answers 202 only while its order can still
/// be finalized. Once it was cancelled or invalidated, or another certificate
/// took its place, there is nothing to wait for: the caller hears so with a 409.
#[tokio::test]
async fn a_renewal_overtaken_while_finalizing_is_a_conflict_not_pending() {
    for (then, expected, title) in [
        (
            WhileFinalizing::Cancelled,
            StatusCode::CONFLICT,
            "ACME Order Replaced",
        ),
        (
            WhileFinalizing::Imported,
            StatusCode::CONFLICT,
            "Newer Certificate Kept",
        ),
        (
            WhileFinalizing::Invalidated,
            StatusCode::CONFLICT,
            "ACME Challenge No Longer Valid",
        ),
        (WhileFinalizing::Unreachable, StatusCode::ACCEPTED, ""),
    ] {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping renewal conflict test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        let db = test_db.db.clone();
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repository = Arc::new(DefaultCertificateRepository::new(
            db.clone(),
            encryption.clone(),
        ));
        let provider = Arc::new(InterruptedProvider {
            then,
            order: Http01Provider { reachable: true },
            service: std::sync::OnceLock::new(),
            repository: repository.clone(),
        });
        let domain_service = Arc::new(DomainService::new(
            db.clone(),
            provider.clone(),
            repository.clone(),
            encryption,
        ));
        assert!(provider.service.set(domain_service.clone()).is_ok());
        let domain = domain_service
            .create_domain("app.example.com", "http-01")
            .await
            .expect("create domain");
        let state = Arc::new(DomainAppState {
            tls_service: Arc::new(TlsService::new(repository.clone(), provider).unwrap()),
            repository: repository.clone(),
            domain_service,
            dns_provider_service: None,
            audit_service: Arc::new(RecordingAudit::default()),
            telemetry: Arc::new(RecordingTelemetry::default()),
            sensitive_action_authorizer: Arc::new(AllowAllSensitiveActions),
            address_records: unused_address_records(),
        });
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/domains/app.example.com/renew")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(auth(vec![Permission::DomainsWrite]));
        request.extensions_mut().insert(metadata());

        let response = temps_domains::configure_routes()
            .with_state(state)
            .oneshot(request)
            .await
            .unwrap();

        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, expected, "{body}");
        let order = repository
            .find_acme_order_by_domain(domain.id)
            .await
            .expect("read the order");
        if then == WhileFinalizing::Unreachable {
            assert_eq!(body["status"], "challenge_requested", "{body}");
            assert_eq!(order.expect("the order to retry").status, "pending");
        } else {
            assert_eq!(body["title"], title, "{body}");
            assert!(order.is_none_or(|order| order.status == "invalid"));
        }
    }
}

/// Provider that fails order creation immediately, so the HTTP create-domain
/// path returns its stored row without leaving the test network.
struct FailingProvisionProvider;

#[async_trait]
impl CertificateProvider for FailingProvisionProvider {
    async fn provision(
        &self,
        _domain: &str,
        _challenge: ChallengeType,
        _email: &str,
    ) -> Result<ProvisioningResult, ProviderError> {
        Err(ProviderError::Acme(
            "simulated provisioning failure".to_string(),
        ))
    }

    async fn complete_challenge(
        &self,
        _domain: &str,
        _challenge_data: &ChallengeData,
        _email: &str,
    ) -> Result<Certificate, ProviderError> {
        unimplemented!("create-domain test never completes a challenge")
    }

    fn supported_challenges(&self) -> Vec<ChallengeType> {
        vec![ChallengeType::Http01, ChallengeType::Dns01]
    }

    async fn validate_prerequisites(
        &self,
        _domain: &str,
        _email: &str,
    ) -> Result<ValidationResult, ProviderError> {
        Ok(ValidationResult {
            is_valid: true,
            errors: vec![],
            warnings: vec![],
        })
    }

    async fn cancel_order(&self, _domain: &str) -> Result<(), ProviderError> {
        Ok(())
    }
}

#[tokio::test]
async fn create_domain_http_normalizes_mixed_trailing_whitespace_and_dots() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
        return;
    };
    let db = test_db.db.clone();
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
    let repository = Arc::new(DefaultCertificateRepository::new(
        db.clone(),
        encryption.clone(),
    ));
    let provider = Arc::new(FailingProvisionProvider);
    let domain_service = Arc::new(DomainService::new(
        db.clone(),
        provider.clone(),
        repository.clone(),
        encryption,
    ));
    let state = Arc::new(DomainAppState {
        tls_service: Arc::new(TlsService::new(repository.clone(), provider).unwrap()),
        repository,
        domain_service,
        dns_provider_service: None,
        audit_service: Arc::new(RecordingAudit::default()),
        telemetry: Arc::new(NoopTelemetryReporter),
        sensitive_action_authorizer: Arc::new(AllowAllSensitiveActions),
        address_records: unused_address_records(),
    });
    let router = temps_domains::configure_routes().with_state(state);

    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/domains")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"domain":"example.com ."}"#))
        .unwrap();
    request
        .extensions_mut()
        .insert(auth(vec![temps_auth::Permission::DomainsCreate]));
    request.extensions_mut().insert(metadata());
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["domain"], "example.com");

    // The handler's challenge request and re-read found the stored row under
    // the canonical name; the simulated provider error is persisted on it.
    let row = temps_entities::domains::Entity::find()
        .filter(temps_entities::domains::Column::Domain.eq("example.com"))
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("normalized domain row exists");
    assert_eq!(row.domain, "example.com");
    assert!(row
        .last_error
        .as_deref()
        .is_some_and(|error| error.contains("simulated provisioning failure")));
}

/// While `POST /domains` audits the row it made, someone deletes that row and
/// adds the name again.
struct RecreatingAudit(Arc<sea_orm::DatabaseConnection>);

#[async_trait]
impl AuditLogger for RecreatingAudit {
    async fn create_audit_log(
        &self,
        _operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        use sea_orm::{ActiveModelTrait, EntityTrait, Set};
        temps_entities::domains::Entity::delete_many()
            .exec(self.0.as_ref())
            .await
            .expect("delete");
        temps_entities::domains::ActiveModel {
            domain: Set("app.example.com".to_string()),
            status: Set("pending".to_string()),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        }
        .insert(self.0.as_ref())
        .await
        .expect("add it again");
        Ok(())
    }
}

/// The request orders for the row it made, never for one that has its name
/// by then.
#[tokio::test]
async fn creating_a_domain_never_orders_for_a_row_added_since() {
    use sea_orm::EntityTrait;
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping recreated domain test: {error}");
            return;
        }
        Err(error) => panic!("failed to create test database: {error}"),
    };
    let db = test_db.db.clone();
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
    let repository = Arc::new(DefaultCertificateRepository::new(
        db.clone(),
        encryption.clone(),
    ));
    let provider = Arc::new(FailingProvisionProvider);
    let state = Arc::new(DomainAppState {
        tls_service: Arc::new(TlsService::new(repository.clone(), provider.clone()).unwrap()),
        repository: repository.clone(),
        domain_service: Arc::new(DomainService::new(
            db.clone(),
            provider,
            repository,
            encryption,
        )),
        dns_provider_service: None,
        audit_service: Arc::new(RecreatingAudit(db.clone())),
        telemetry: Arc::new(NoopTelemetryReporter),
        sensitive_action_authorizer: Arc::new(AllowAllSensitiveActions),
        address_records: unused_address_records(),
    });
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/domains")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"domain":"App.example.com"}"#))
        .unwrap();
    request
        .extensions_mut()
        .insert(auth(vec![temps_auth::Permission::DomainsCreate]));
    request.extensions_mut().insert(metadata());

    let response = temps_domains::configure_routes()
        .with_state(state)
        .oneshot(request)
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let rows = temps_entities::domains::Entity::find()
        .all(db.as_ref())
        .await
        .unwrap();
    let [added] = rows.as_slice() else {
        panic!("{rows:?}");
    };
    assert_ne!(json["id"], added.id, "{json}");
    assert_eq!(added.last_error, None, "nothing was ordered for it");
}
