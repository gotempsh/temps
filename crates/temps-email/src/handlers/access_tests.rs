// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may change instance-wide email settings, checked through the router.
//!
//! Every refusal is checked three ways: the status, that no provider was
//! contacted (the stand-ins count connections), and that no row or audit
//! record was written.

use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, EntityTrait, QueryOrder};
use serde_json::{json, Value};
use temps_authz::{AuthContext, Permission, Role};
use temps_core::{AuditLogger, AuditOperation};
use temps_dns::services::DnsProviderService;
use temps_entities::{
    deployment_tokens::DeploymentTokenPermission, email_domains, email_providers,
};
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

use super::emails::tests::{create_test_project, setup_test_env, test_request_metadata, test_user};
use super::types::AppState;
use crate::providers::{EmailProviderType, SesCredentials, SmtpCredentials, SmtpEncryption};
use crate::services::{CreateProviderRequest, ProviderCredentials};

// ── Callers ─────────────────────────────────────────────────────────────

pub(super) fn session(role: Role) -> AuthContext {
    AuthContext::new_session(test_user(), role)
}

/// A key with its own permission list. Such a key carries no role, so one an
/// administrator owns looks the same as anyone else's.
pub(super) fn custom_key(permissions: Vec<Permission>) -> AuthContext {
    AuthContext::new_api_key(
        test_user(),
        None,
        Some(permissions),
        "custom key".to_string(),
        1,
    )
}

fn deployment_token() -> AuthContext {
    AuthContext::new_deployment_token(
        1,
        None,
        None,
        1,
        "deployment token".to_string(),
        vec![DeploymentTokenPermission::FullAccess],
    )
}

fn administrators() -> [(&'static str, AuthContext); 2] {
    [
        ("admin", session(Role::Admin)),
        ("platform admin", session(Role::PlatformAdmin)),
    ]
}

/// Everyone who does not administer the instance, whatever they may do with
/// email.
pub(super) fn not_administrators() -> [(&'static str, AuthContext); 4] {
    [
        ("user session", session(Role::User)),
        (
            "a user's custom key",
            custom_key(vec![
                Permission::EmailProvidersRead,
                Permission::EmailProvidersWrite,
                Permission::EmailProvidersCreate,
                Permission::EmailDomainsRead,
                Permission::EmailDomainsWrite,
                Permission::EmailDomainsCreate,
            ]),
        ),
        (
            "an administrator's custom key",
            custom_key(Permission::all()),
        ),
        ("deployment token", deployment_token()),
    ]
}

// ── Plumbing ────────────────────────────────────────────────────────────

/// Keeps every audit record written, as `(operation, body)`.
#[derive(Default)]
pub(super) struct RecordingAudit(Mutex<Vec<(String, Value)>>);

impl RecordingAudit {
    pub(super) fn operations(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(operation, _)| operation.clone())
            .collect()
    }

    pub(super) fn last(&self, operation: &str) -> Value {
        self.0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(recorded, _)| recorded == operation)
            .map(|(_, body)| body.clone())
            .unwrap_or_else(|| panic!("no {operation} audit record"))
    }
}

#[async_trait::async_trait]
impl AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        let body = serde_json::from_str(&operation.serialize()?).unwrap();
        self.0
            .lock()
            .unwrap()
            .push((operation.operation_type(), body));
        Ok(())
    }
}

/// Stands in for a provider and counts the connections it gets: AWS's SESv2
/// and SNS answers over HTTP, and for a relay just the count.
pub(super) struct StandIn {
    port: u16,
    connections: Arc<AtomicUsize>,
    silent: Arc<AtomicBool>,
}

impl StandIn {
    /// On its own thread, not a task: it must outlive nothing but the test
    /// process, whichever runtime asks.
    pub(super) fn start() -> Self {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        let silent = Arc::new(AtomicBool::new(false));
        let waits = silent.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                count.fetch_add(1, Ordering::SeqCst);
                let waits = waits.clone();
                std::thread::spawn(move || {
                    let mut request = [0_u8; 16384];
                    let mut read = 0;
                    // SNS names the operation in the body, which may arrive
                    // after the headers.
                    while read < request.len() {
                        let Ok(n) = stream.read(&mut request[read..]) else {
                            return;
                        };
                        read += n;
                        let text = String::from_utf8_lossy(&request[..read]);
                        let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                            let length = head
                                .lines()
                                .filter_map(|line| line.split_once(':'))
                                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                                .and_then(|(_, value)| value.trim().parse::<usize>().ok());
                            body.len() >= length.unwrap_or(0)
                        });
                        if n == 0 || complete {
                            break;
                        }
                    }
                    while waits.load(Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    let text = String::from_utf8_lossy(&request[..read]);
                    let (kind, body) = if text.contains("Action=CreateTopic") {
                        (
                            "text/xml",
                            "<CreateTopicResponse xmlns=\"http://sns.amazonaws.com/doc/2010-03-31/\">\
                             <CreateTopicResult><TopicArn>arn:aws:sns:us-east-1:123456789012:events\
                             </TopicArn></CreateTopicResult></CreateTopicResponse>",
                        )
                    } else if text.contains("Action=Subscribe") {
                        (
                            "text/xml",
                            "<SubscribeResponse xmlns=\"http://sns.amazonaws.com/doc/2010-03-31/\">\
                             <SubscribeResult><SubscriptionArn>pending confirmation\
                             </SubscriptionArn></SubscribeResult></SubscribeResponse>",
                        )
                    } else {
                        ("application/json", "{}")
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\
                         connection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        Self {
            port,
            connections,
            silent,
        }
    }

    /// Keep what asks from now on waiting for its answer, or stop that.
    pub(super) fn keep_waiting(&self, silent: bool) {
        self.silent.store(silent, Ordering::SeqCst);
    }

    pub(super) fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

pub(super) struct Env {
    pub(super) db: TestDatabase,
    state: Arc<AppState>,
    pub(super) audit: Arc<RecordingAudit>,
}

impl Env {
    /// `None` when no container runtime is available.
    pub(super) async fn new() -> Option<Self> {
        let (db, base) = setup_test_env().await?;
        let audit = Arc::new(RecordingAudit::default());
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let encryption = Arc::new(temps_core::EncryptionService::new(key).unwrap());
        let state = Arc::new(AppState {
            provider_service: base.provider_service.clone(),
            domain_service: base.domain_service.clone(),
            email_service: base.email_service.clone(),
            validation_service: base.validation_service.clone(),
            tracking_service: base.tracking_service.clone(),
            audit_service: audit.clone(),
            project_access_checker: None,
            dns_provider_service: Some(Arc::new(DnsProviderService::new(
                db.db.clone(),
                encryption,
            ))),
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            tracking_setup_service: base.tracking_setup_service.clone(),
            config_service: base.config_service.clone(),
        });
        Some(Self { db, state, audit })
    }

    pub(super) async fn call(
        &self,
        auth: Option<AuthContext>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let app: Router = super::configure_routes().with_state(self.state.clone());
        let mut request = Request::builder().method(method).uri(uri);
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let mut request = request
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        request.extensions_mut().insert(test_request_metadata());
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    pub(super) async fn smtp_provider(&self, relay: &StandIn) -> i32 {
        self.provider(
            EmailProviderType::Smtp,
            "",
            ProviderCredentials::Smtp(SmtpCredentials {
                host: "127.0.0.1".to_string(),
                port: relay.port,
                username: None,
                password: None,
                encryption: SmtpEncryption::None,
                accept_invalid_certs: false,
            }),
        )
        .await
    }

    pub(super) async fn ses_provider(&self, aws: &StandIn) -> i32 {
        self.provider(
            EmailProviderType::Ses,
            "us-east-1",
            ProviderCredentials::Ses(SesCredentials {
                access_key_id: "test".to_string(),
                secret_access_key: "test".to_string(),
                endpoint_url: Some(format!("http://127.0.0.1:{}", aws.port)),
            }),
        )
        .await
    }

    async fn provider(
        &self,
        provider_type: EmailProviderType,
        region: &str,
        credentials: ProviderCredentials,
    ) -> i32 {
        self.state
            .provider_service
            .create(CreateProviderRequest {
                name: format!("Provider {}", uuid::Uuid::new_v4()),
                provider_type,
                region: region.to_string(),
                credentials,
            })
            .await
            .unwrap()
            .id
    }

    /// Every provider and sender domain row.
    async fn rows(&self) -> (Vec<email_providers::Model>, Vec<email_domains::Model>) {
        (
            email_providers::Entity::find()
                .order_by_asc(email_providers::Column::Id)
                .all(self.db.db.as_ref())
                .await
                .unwrap(),
            email_domains::Entity::find()
                .order_by_asc(email_domains::Column::Id)
                .all(self.db.db.as_ref())
                .await
                .unwrap(),
        )
    }

    /// Without credentials the answer is 401, and everyone who does not
    /// administer the instance gets 403. Nothing was contacted, stored or
    /// recorded.
    pub(super) async fn refuses_all_but_administrators(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        provider: &StandIn,
    ) {
        let rows = self.rows().await;
        let connections = provider.connections();
        let audits = self.audit.operations().len();

        let (status, _) = self.call(None, method, uri, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        for (caller, auth) in not_administrators() {
            let (status, problem) = self.call(Some(auth), method, uri, body.clone()).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{method} {uri} by {caller}: {problem}"
            );
            assert!(problem["detail"].is_string(), "{caller}: {problem}");
        }

        assert_eq!(provider.connections(), connections, "{method} {uri}");
        assert_eq!(self.audit.operations().len(), audits, "{method} {uri}");
        assert!(self.rows().await == rows, "{method} {uri} changed a row");
    }

    pub(super) async fn domain(
        &self,
        provider_id: i32,
        name: &str,
        status: &str,
    ) -> email_domains::Model {
        email_domains::ActiveModel {
            provider_id: Set(provider_id),
            domain: Set(name.to_string()),
            status: Set(status.to_string()),
            ..Default::default()
        }
        .insert(self.db.db.as_ref())
        .await
        .unwrap()
    }
}

// ── DNS setup ───────────────────────────────────────────────────────────

/// A DNS provider of the type that has no API, managing `zone`.
async fn dns_provider(env: &Env, zone: &str) -> i32 {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let credentials = temps_core::EncryptionService::new(key)
        .unwrap()
        .encrypt_string(r#"{"type":"cloudflare","api_token":"test","account_id":null}"#)
        .unwrap();
    let provider_id: i32 = env
        .db
        .db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO dns_providers (name, provider_type, credentials, is_active, created_at, updated_at) \
             VALUES ('Zone', 'manual', $1, true, now(), now()) RETURNING id",
            [credentials.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();
    env.db
        .db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO dns_managed_domains (provider_id, domain, auto_manage, verified, created_at, updated_at) \
             VALUES ($1, $2, true, true, now(), now())",
            [provider_id.into(), zone.into()],
        ))
        .await
        .unwrap();
    provider_id
}

#[tokio::test]
async fn dns_setup_needs_the_dns_permission_as_well() {
    let Some(env) = Env::new().await else {
        return;
    };
    let relay = env.smtp_provider(&StandIn::start()).await;
    let domain = env.domain(relay, "mail.example.test", "pending").await;
    let zone = dns_provider(&env, "example.test").await;
    let uri = format!("/email-domains/{}/setup-dns", domain.id);
    let body = json!({ "dns_provider_id": zone });

    let (status, _) = env.call(None, "POST", &uri, Some(body.clone())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for (caller, auth) in [
        (
            "email permission only",
            custom_key(vec![Permission::EmailDomainsWrite]),
        ),
        (
            "DNS permission only",
            custom_key(vec![Permission::DnsProvidersWrite]),
        ),
        // The user role holds `email_domains:write` and no DNS permission.
        ("user", session(Role::User)),
        ("reader", session(Role::Reader)),
        ("deployment token", deployment_token()),
    ] {
        let (status, problem) = env.call(Some(auth), "POST", &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{caller}: {problem}");
    }
    assert!(env.audit.operations().is_empty());

    for (caller, auth) in [
        (
            "both permissions",
            custom_key(vec![
                Permission::EmailDomainsWrite,
                Permission::DnsProvidersWrite,
            ]),
        ),
        ("admin", session(Role::Admin)),
        ("platform admin", session(Role::PlatformAdmin)),
    ] {
        let (status, answer) = env.call(Some(auth), "POST", &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{caller}: {answer}");
        let record = env.audit.last("EMAIL_DOMAIN_DNS_SETUP");
        assert_eq!(record["domain_id"], domain.id, "{caller}");
        assert_eq!(record["dns_provider_id"], zone);
        assert_eq!(record["zone"], "example.test");
    }
    assert_eq!(env.audit.operations().len(), 3);
}

/// The permission is checked before a DNS provider is looked up: which
/// providers exist, and whether any is configured, is not revealed.
#[tokio::test]
async fn dns_setup_is_refused_before_any_provider_is_looked_up() {
    let Some((_db, state)) = setup_test_env().await else {
        return;
    };
    assert!(state.dns_provider_service.is_none());
    let app = super::configure_routes().with_state(state);
    let mut request = Request::builder()
        .method("POST")
        .uri("/email-domains/999/setup-dns")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "dns_provider_id": 999 }).to_string()))
        .unwrap();
    request.extensions_mut().insert(test_request_metadata());
    request
        .extensions_mut()
        .insert(custom_key(vec![Permission::EmailDomainsWrite]));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

// ── Domains nobody can check ────────────────────────────────────────────

#[tokio::test]
async fn only_an_administrator_verifies_a_domain_on_an_smtp_relay() {
    let Some(env) = Env::new().await else {
        return;
    };
    let relay = StandIn::start();
    let provider = env.smtp_provider(&relay).await;
    let domain = env.domain(provider, "mail.example.test", "pending").await;
    let uri = format!("/email-domains/{}/verify", domain.id);

    env.refuses_all_but_administrators("POST", &uri, None, &relay)
        .await;
    let (_, problem) = env
        .call(Some(session(Role::User)), "POST", &uri, None)
        .await;
    assert_eq!(problem["title"], "Sender Domain Needs An Administrator");
    let detail = problem["detail"].as_str().unwrap();
    assert!(detail.contains("mail.example.test"), "{detail}");

    for (index, (caller, auth)) in administrators().into_iter().enumerate() {
        let name = format!("mail{index}.example.test");
        let domain = env.domain(provider, &name, "pending").await;
        let uri = format!("/email-domains/{}/verify", domain.id);
        let (status, answer) = env.call(Some(auth), "POST", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{caller}: {answer}");
        assert_eq!(answer["domain"]["status"], "verified", "{caller}");
        assert_eq!(
            env.audit.last("EMAIL_DOMAIN_VERIFIED")["domain_id"],
            domain.id
        );
    }
}

#[tokio::test]
async fn only_an_administrator_imports_a_domain_on_an_smtp_relay() {
    let Some(env) = Env::new().await else {
        return;
    };
    let relay = StandIn::start();
    let provider = env.smtp_provider(&relay).await;
    let body = |name: &str| {
        Some(json!({ "provider_id": provider, "domain": name, "provider_identity_id": null }))
    };

    env.refuses_all_but_administrators(
        "POST",
        "/email-domains/import",
        body("mail.example.test"),
        &relay,
    )
    .await;

    for (index, (caller, auth)) in administrators().into_iter().enumerate() {
        let name = format!("mail{index}.example.test");
        let (status, answer) = env
            .call(Some(auth), "POST", "/email-domains/import", body(&name))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{caller}: {answer}");
        assert_eq!(answer["domain"]["status"], "verified", "{caller}");
        assert_eq!(env.audit.last("EMAIL_DOMAIN_IMPORTED")["domain"], name);
    }
}

/// SES and Scaleway check DNS records themselves, so whoever may change email
/// domains still verifies and imports theirs.
#[tokio::test]
async fn a_user_verifies_and_imports_where_the_provider_checks() {
    let Some(env) = Env::new().await else {
        return;
    };
    let aws = StandIn::start();
    let provider = env.ses_provider(&aws).await;
    let domain = env.domain(provider, "mail.example.test", "pending").await;

    let connections = aws.connections();
    let (status, answer) = env
        .call(
            Some(session(Role::User)),
            "POST",
            &format!("/email-domains/{}/verify", domain.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(aws.connections() > connections);

    let (status, answer) = env
        .call(
            Some(session(Role::User)),
            "POST",
            "/email-domains/import",
            Some(json!({ "provider_id": provider, "domain": "other.example.test" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(
        env.audit.operations(),
        ["EMAIL_DOMAIN_VERIFIED", "EMAIL_DOMAIN_IMPORTED"]
    );
}

// ── Provider actions ────────────────────────────────────────────────────

#[tokio::test]
async fn only_an_administrator_sets_up_event_tracking() {
    let Some(env) = Env::new().await else {
        return;
    };
    let aws = StandIn::start();
    let provider = env.ses_provider(&aws).await;
    let uri = format!("/email-providers/{provider}/tracking/setup");

    env.refuses_all_but_administrators("POST", &uri, None, &aws)
        .await;

    for (caller, auth) in administrators() {
        let connections = aws.connections();
        let (status, answer) = env.call(Some(auth), "POST", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{caller}: {answer}");
        assert_eq!(answer["event_destination_attached"], true, "{caller}");
        assert!(aws.connections() > connections, "{caller}");
        let record = env.audit.last("EMAIL_PROVIDER_TRACKING_SETUP");
        assert_eq!(record["provider_id"], provider);
    }
}

#[tokio::test]
async fn only_an_administrator_sends_a_test_email() {
    let Some(env) = Env::new().await else {
        return;
    };
    let aws = StandIn::start();
    let provider = env.ses_provider(&aws).await;
    let uri = format!("/email-providers/{provider}/test");
    let body = Some(json!({ "from": "noreply@mail.example.test" }));

    env.refuses_all_but_administrators("POST", &uri, body.clone(), &aws)
        .await;

    for (caller, auth) in administrators() {
        let connections = aws.connections();
        let (status, answer) = env.call(Some(auth), "POST", &uri, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{caller}: {answer}");
        assert!(aws.connections() > connections, "{caller}");
        assert_eq!(
            env.audit.last("EMAIL_PROVIDER_TESTED")["provider_id"],
            provider
        );
    }
}

fn smtp_settings(relay: &StandIn) -> Value {
    json!({
        "host": "127.0.0.1",
        "port": relay.port,
        "username": "relay",
        "password": "rotated",
        "encryption": "none",
    })
}

#[tokio::test]
async fn only_an_administrator_changes_how_an_smtp_provider_connects() {
    let Some(env) = Env::new().await else {
        return;
    };
    let relay = StandIn::start();
    let provider = env.smtp_provider(&relay).await;
    let domain = env.domain(provider, "mail.example.test", "verified").await;
    let uri = format!("/email-providers/{provider}");
    // Sent together with a change anyone may make: nothing of it applies.
    let body = Some(json!({ "name": "Renamed", "smtp_credentials": smtp_settings(&relay) }));

    env.refuses_all_but_administrators("PATCH", &uri, body.clone(), &relay)
        .await;

    for (caller, auth) in administrators() {
        let (status, answer) = env.call(Some(auth), "PATCH", &uri, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{caller}: {answer}");
    }
    // As before: new credentials put the provider's domains back to pending.
    let (_, domains) = env.rows().await;
    assert_eq!(domains[0].id, domain.id);
    assert_eq!(domains[0].status, "pending");
}

#[tokio::test]
async fn other_provider_changes_stay_open_to_users() {
    let Some(env) = Env::new().await else {
        return;
    };
    let relay = env.smtp_provider(&StandIn::start()).await;
    env.domain(relay, "mail.example.test", "verified").await;
    let (status, answer) = env
        .call(
            Some(session(Role::User)),
            "PATCH",
            &format!("/email-providers/{relay}"),
            Some(json!({ "name": "Renamed relay", "is_active": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["name"], "Renamed relay");
    let (_, domains) = env.rows().await;
    assert_eq!(
        domains[0].status, "verified",
        "no other edit resets a domain"
    );

    let aws = env.ses_provider(&StandIn::start()).await;
    let (status, answer) = env
        .call(
            Some(session(Role::User)),
            "PATCH",
            &format!("/email-providers/{aws}"),
            Some(json!({ "name": "Renamed SES", "region": "us-east-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}

// ── Domains to review ───────────────────────────────────────────────────

/// A relay that accepts every message, and counts them.
fn accepting_relay() -> (u16, Arc<AtomicUsize>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let count = count.clone();
            std::thread::spawn(move || {
                let Ok(reading) = stream.try_clone() else {
                    return;
                };
                let _ = stream.write_all(b"220 relay.example.test\r\n");
                let mut in_message = false;
                for line in BufReader::new(reading).lines() {
                    let Ok(line) = line else { return };
                    let command = line.to_ascii_uppercase();
                    let answer: &[u8] = if in_message {
                        if line != "." {
                            continue;
                        }
                        in_message = false;
                        count.fetch_add(1, Ordering::SeqCst);
                        b"250 accepted\r\n"
                    } else if command.starts_with("DATA") {
                        in_message = true;
                        b"354 go on\r\n"
                    } else if command.starts_with("QUIT") {
                        let _ = stream.write_all(b"221 bye\r\n");
                        return;
                    } else {
                        b"250 ok\r\n"
                    };
                    if stream.write_all(answer).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, accepted)
}

/// A domain verified before Temps recorded confirmations is reported and
/// still sends, for a user, an unscoped key and an authorized project's
/// deployment token. An administrator's verification settles it.
#[tokio::test]
async fn an_unconfirmed_smtp_domain_is_reported_and_still_sends() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (port, accepted) = accepting_relay();
    let relay = StandIn {
        port,
        connections: accepted.clone(),
        silent: Arc::default(),
    };
    let provider = env.smtp_provider(&relay).await;
    let domain = env.domain(provider, "mail.example.test", "verified").await;
    assert_eq!(domain.trust_confirmed_at, None);
    let project = create_test_project(&env.db.db).await;
    env.state
        .domain_service
        .authorize_project(domain.id, project)
        .await
        .unwrap();

    let reported = |listed: &Value| listed[0]["needs_review"].clone();
    let user = || Some(session(Role::User));
    let (status, listed) = env.call(user(), "GET", "/email-domains", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(reported(&listed), true, "{listed}");
    let uri = format!("/email-domains/{}", domain.id);
    let (_, shown) = env.call(user(), "GET", &uri, None).await;
    assert_eq!(shown["domain"]["needs_review"], true, "{shown}");
    let (_, named) = env
        .call(
            user(),
            "GET",
            "/email-domains/by-domain/mail.example.test",
            None,
        )
        .await;
    assert_eq!(named["domain"]["needs_review"], true, "{named}");

    let message = json!({
        "from": "noreply@mail.example.test",
        "to": ["recipient@example.test"],
        "subject": "Hello",
        "text": "Hello",
    });
    let key = AuthContext::new_api_key(test_user(), Some(Role::User), None, "key".to_string(), 2);
    let token = AuthContext::new_deployment_token(
        project,
        None,
        None,
        1,
        "deployment token".to_string(),
        vec![DeploymentTokenPermission::FullAccess],
    );
    for (sent, (caller, auth)) in [
        ("user session", session(Role::User)),
        ("unscoped key", key),
        ("deployment token", token),
    ]
    .into_iter()
    .enumerate()
    {
        let mut request = Request::builder()
            .method("POST")
            .uri("/emails")
            .header("content-type", "application/json")
            .header("idempotency-key", format!("send-{sent}"))
            .body(Body::from(message.to_string()))
            .unwrap();
        request.extensions_mut().insert(test_request_metadata());
        request.extensions_mut().insert(auth);
        let app = super::configure_routes().with_state(env.state.clone());
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::CREATED, "{caller}: {answer}");
        assert_eq!(answer["status"], "sent", "{caller}: {answer}");
        assert_eq!(accepted.load(Ordering::SeqCst), sent + 1, "{caller}");
    }

    // Reading and sending confirm nothing.
    let (_, listed) = env.call(user(), "GET", "/email-domains", None).await;
    assert_eq!(reported(&listed), true, "{listed}");

    let (status, confirmed) = env
        .call(
            Some(session(Role::Admin)),
            "POST",
            &format!("{uri}/verify"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert_eq!(confirmed["domain"]["needs_review"], false);
    assert_eq!(confirmed["domain"]["status"], "verified");
    let (_, listed) = env.call(user(), "GET", "/email-domains", None).await;
    assert_eq!(reported(&listed), false, "{listed}");
}

/// Only verified domains on a provider that cannot check are reported, and an
/// import by an administrator is a confirmation. New SMTP credentials take
/// the confirmation back along with the verification.
#[tokio::test]
async fn only_unconfirmed_domains_on_a_relay_need_review() {
    let Some(env) = Env::new().await else {
        return;
    };
    let relay = StandIn::start();
    let smtp = env.smtp_provider(&relay).await;
    let ses = env.ses_provider(&StandIn::start()).await;
    env.domain(smtp, "old.example.test", "verified").await;
    env.domain(smtp, "pending.example.test", "pending").await;
    env.domain(ses, "ses.example.test", "verified").await;
    let admin = || Some(session(Role::Admin));
    let (status, imported) = env
        .call(
            admin(),
            "POST",
            "/email-domains/import",
            Some(json!({ "provider_id": smtp, "domain": "new.example.test" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    assert_eq!(imported["domain"]["needs_review"], false);

    let (_, listed) = env.call(admin(), "GET", "/email-domains", None).await;
    let to_review: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .filter(|domain| domain["needs_review"] == true)
        .map(|domain| domain["domain"].as_str().unwrap())
        .collect();
    assert_eq!(to_review, ["old.example.test"]);

    let (status, answer) = env
        .call(
            admin(),
            "PATCH",
            &format!("/email-providers/{smtp}"),
            Some(json!({ "smtp_credentials": smtp_settings(&relay) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    for domain in env.rows().await.1 {
        if domain.provider_id == smtp {
            assert_eq!(domain.status, "pending", "{}", domain.domain);
            assert_eq!(domain.trust_confirmed_at, None, "{}", domain.domain);
        }
    }
}

/// What releases before `trust_confirmed_at` write when a provider's
/// connection changes and when a domain is verified again. They do not know
/// the column, so these are their statements rather than today's services.
async fn older_release_changes_relay(env: &Env, provider_id: i32) {
    for statement in [
        format!(
            "UPDATE email_providers SET credentials = 'another relay', updated_at = now() \
             WHERE id = {provider_id}"
        ),
        format!(
            "UPDATE email_domains SET status = 'pending', \
             verification_error = 'Provider credentials changed; domain must be re-verified', \
             last_verified_at = NULL \
             WHERE provider_id = {provider_id} AND status <> 'pending'"
        ),
    ] {
        env.db.db.execute_unprepared(&statement).await.unwrap();
    }
}

async fn older_release_verifies(env: &Env, domain_id: i32) {
    env.db
        .db
        .execute_unprepared(&format!(
            "UPDATE email_domains SET status = 'verified', verification_error = NULL, \
             last_verified_at = now(), updated_at = now() WHERE id = {domain_id}"
        ))
        .await
        .unwrap();
}

/// A confirmation covers the relay it was given for. When an install goes
/// back to an older release, the relay changes there and the domain is
/// verified again, the next upgrade asks for a review; a domain only checked
/// again there keeps its confirmation.
#[tokio::test]
async fn a_relay_changed_by_an_older_release_needs_review_again() {
    let Some(env) = Env::new().await else {
        return;
    };
    let relay = StandIn::start();
    let changed = env.smtp_provider(&relay).await;
    let unchanged = env.smtp_provider(&relay).await;
    let moved = env.domain(changed, "moved.example.test", "pending").await;
    let kept = env.domain(unchanged, "kept.example.test", "pending").await;
    for domain in [&moved, &kept] {
        let (status, confirmed) = env
            .call(
                Some(session(Role::Admin)),
                "POST",
                &format!("/email-domains/{}/verify", domain.id),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{confirmed}");
        assert_eq!(confirmed["domain"]["needs_review"], false, "{confirmed}");
    }

    older_release_changes_relay(&env, changed).await;
    older_release_verifies(&env, moved.id).await;
    older_release_verifies(&env, kept.id).await;

    let (_, rows) = env.rows().await;
    assert!(
        rows.iter().all(|domain| domain.status == "verified"),
        "both keep sending: {rows:?}"
    );
    let review = env.state.domain_service.needing_review(&rows).await;
    assert_eq!(review.unwrap(), [moved.id].into());

    // Checked again on this release, a confirmed domain stays confirmed.
    let (status, checked) = env
        .call(
            Some(session(Role::Admin)),
            "POST",
            &format!("/email-domains/{}/verify", kept.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{checked}");
    assert_eq!(checked["domain"]["needs_review"], false, "{checked}");
}
