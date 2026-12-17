// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Handler tests through the router: authentication, permissions, project
//! confinement, response shapes, Problem Details and audit records.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, MockDatabase, Statement};
use serde_json::{json, Value};
use temps_authz::{ApiKeyScope, AuthContext, Permission, Role};
use temps_core::RequestMetadata;
use temps_email::ProviderService;
use temps_email_tracking::SnsVerifier;
use tower::ServiceExt;

use super::*;
use crate::mime::fixtures::multipart_message;
use crate::notification::fixtures::receipt_json;
use crate::services::test_support::{
    database, encryption, fixture, FakeAws, FakeFactory, FakeMx, Fixture, RecordingQueue,
};
use crate::services::{
    AwsFactory, HealthService, IngestQueue, IngestService, MailboxService, MxResolver,
    ProbeService, SetupService,
};

const PUBLIC_URL: &str = "https://temps.example.com";

// ── Auth contexts ───────────────────────────────────────────────────────

fn user() -> temps_entities::users::Model {
    temps_entities::users::Model {
        id: 1,
        name: "Admin".to_string(),
        email: "admin@example.com".to_string(),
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
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn admin() -> AuthContext {
    AuthContext::new_session(user(), Role::Admin)
}

fn api_key(permissions: Vec<Permission>) -> AuthContext {
    AuthContext::new_api_key(user(), None, Some(permissions), "key".into(), 7)
}

fn inbound_permissions() -> Vec<Permission> {
    vec![
        Permission::EmailDomainsRead,
        Permission::EmailDomainsWrite,
        Permission::EmailDomainsDelete,
        Permission::EmailsRead,
    ]
}

/// A team member (not an administrator) with every inbound permission;
/// which projects they reach is up to the [`HiddenProjects`] checker.
fn member() -> AuthContext {
    api_key(inbound_permissions())
}

/// A key confined to one project.
fn project_key(project_id: i32) -> AuthContext {
    api_key(inbound_permissions()).with_api_key_scope(Some(ApiKeyScope {
        project_id,
        environment_id: None,
    }))
}

/// Team-based access: every project but `hidden` is reachable.
struct HiddenProjects(Vec<i32>);

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for HiddenProjects {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(!self.0.contains(&project_id))
    }

    async fn hidden_project_ids(
        &self,
        _user_id: i32,
    ) -> Result<Option<Vec<i32>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Some(self.0.clone()))
    }
}

fn deployment_token(project_id: i32) -> AuthContext {
    AuthContext::new_deployment_token(project_id, None, None, 3, "deploy".into(), Vec::new())
}

// ── Plumbing ────────────────────────────────────────────────────────────

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<(String, String)>>);

impl RecordingAudit {
    fn operations(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(op, _)| op.clone())
            .collect()
    }

    fn body(&self, operation: &str) -> Value {
        let records = self.0.lock().unwrap();
        let (_, body) = records
            .iter()
            .find(|(op, _)| op == operation)
            .unwrap_or_else(|| panic!("no {operation} audit record"));
        serde_json::from_str(body).unwrap()
    }
}

#[async_trait::async_trait]
impl temps_core::AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.0
            .lock()
            .unwrap()
            .push((operation.operation_type(), operation.serialize()?));
        Ok(())
    }
}

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "203.0.113.9".to_string(),
        user_agent: "temps-tests/1.0".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: PUBLIC_URL.to_string(),
        scheme: "https".to_string(),
        host: "temps.example.com".to_string(),
        is_secure: true,
    }
}

fn server_config() -> Arc<temps_config::ServerConfig> {
    Arc::new(temps_config::ServerConfig {
        address: "127.0.0.1:3000".to_string(),
        database_url: "postgres://test".to_string(),
        tls_address: None,
        console_address: "127.0.0.1:0".to_string(),
        console_admin_address: None,
        console_ingress_address: None,
        admin_allowed_ips: Vec::new(),
        admin_allowed_hosts: Vec::new(),
        admin_trust_forwarded_for: false,
        data_dir: std::path::PathBuf::from("/tmp/temps-test"),
        auth_secret: "test-secret".to_string(),
        encryption_key: "test-key".to_string(),
        api_base_url: "/api".to_string(),
        postgres_max_connections: None,
        postgres_min_connections: None,
        postgres_connect_timeout_secs: None,
        postgres_acquire_timeout_secs: None,
        postgres_idle_timeout_secs: None,
        postgres_max_lifetime_secs: None,
        clickhouse_url: None,
        clickhouse_database: None,
        clickhouse_user: None,
        clickhouse_password: None,
        docker_extra_networks: Vec::new(),
    })
}

struct App {
    router: Router,
    audit: Arc<RecordingAudit>,
    ingest: Arc<IngestService>,
}

fn build(
    db: Arc<DatabaseConnection>,
    aws: FakeAws,
    jobs: RecordingQueue,
    checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
) -> App {
    let provider_service = Arc::new(ProviderService::new(db.clone(), encryption()));
    let factory: Arc<dyn AwsFactory> = Arc::new(FakeFactory(aws));
    let mx: Arc<dyn MxResolver> = Arc::new(FakeMx::default());
    let ingest = Arc::new(IngestService::new(
        db.clone(),
        provider_service.clone(),
        factory.clone(),
        Arc::new(jobs),
    ));
    let audit = Arc::new(RecordingAudit::default());
    let state = Arc::new(InboundAppState {
        setup_service: Arc::new(SetupService::new(
            db.clone(),
            provider_service.clone(),
            factory.clone(),
            mx.clone(),
        )),
        mailbox_service: Arc::new(MailboxService::new(
            db.clone(),
            provider_service.clone(),
            factory.clone(),
        )),
        health_service: Arc::new(HealthService::new(
            db.clone(),
            provider_service.clone(),
            factory.clone(),
            mx,
        )),
        stats_service: Arc::new(crate::services::InboundStatsService::new(db.clone())),
        probe_service: Arc::new(ProbeService::new(db.clone(), provider_service, factory)),
        ingest_queue: IngestQueue::start(ingest.clone()),
        sns_verifier: Arc::new(SnsVerifier::new().unwrap()),
        config_service: Arc::new(temps_config::ConfigService::new(server_config(), db)),
        audit_service: audit.clone(),
        project_access_checker: checker,
    });
    App {
        router: configure_routes()
            .merge(configure_public_routes())
            .with_state(state),
        audit,
        ingest,
    }
}

/// An app whose database answers nothing: for requests refused before any
/// query runs.
fn offline_app() -> Router {
    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    build(db, FakeAws::default(), RecordingQueue::default(), None).router
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    auth: Option<AuthContext>,
) -> (StatusCode, HeaderMap, Value) {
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
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, headers, value)
}

const AUTHENTICATED_ROUTES: &[(&str, &str)] = &[
    ("GET", "/email-inbound/capability"),
    ("POST", "/email-inbound/setup/plan"),
    ("GET", "/email-inbound/domains"),
    ("POST", "/email-inbound/domains"),
    ("GET", "/email-inbound/domains/1"),
    ("PATCH", "/email-inbound/domains/1"),
    ("DELETE", "/email-inbound/domains/1"),
    ("POST", "/email-inbound/domains/1/recheck"),
    ("GET", "/email-inbound/domains/1/health"),
    ("POST", "/email-inbound/domains/1/round-trip"),
    (
        "GET",
        "/email-inbound/domains/1/round-trip/7f1d0a7e-1b1c-4c55-9c0e-2b8c3f6a9d10",
    ),
    ("GET", "/email-inbound/domains/1/unrouted"),
    ("POST", "/email-inbound/domains/1/addresses"),
    ("GET", "/email-inbound/addresses"),
    ("PATCH", "/email-inbound/addresses/1"),
    ("DELETE", "/email-inbound/addresses/1"),
    ("GET", "/email-inbound/messages"),
    ("GET", "/email-inbound/stats"),
    (
        "GET",
        "/email-inbound/messages/7f1d0a7e-1b1c-4c55-9c0e-2b8c3f6a9d10",
    ),
    (
        "GET",
        "/email-inbound/messages/7f1d0a7e-1b1c-4c55-9c0e-2b8c3f6a9d10/attachments/1",
    ),
];

fn body_for(method: &str, uri: &str) -> Option<Value> {
    match (method, uri) {
        ("POST", "/email-inbound/setup/plan") | ("POST", "/email-inbound/domains") => {
            Some(json!({"email_domain_id": 1}))
        }
        ("PATCH", "/email-inbound/domains/1") => Some(json!({"retention_days": 10})),
        ("POST", "/email-inbound/domains/1/addresses") => {
            Some(json!({"project_id": 1, "local_part": "support"}))
        }
        ("PATCH", "/email-inbound/addresses/1") => Some(json!({"name": "x"})),
        _ => None,
    }
}

// ── Without a database ──────────────────────────────────────────────────

#[tokio::test]
async fn every_route_requires_authentication() {
    let app = offline_app();
    for (method, uri) in AUTHENTICATED_ROUTES {
        let (status, _, _) = send(&app, method, uri, body_for(method, uri), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
}

#[tokio::test]
async fn every_route_requires_its_permission() {
    let app = offline_app();
    let outsider = api_key(vec![Permission::ProjectsRead]);
    for (method, uri) in AUTHENTICATED_ROUTES {
        let (status, _, body) = send(
            &app,
            method,
            uri,
            body_for(method, uri),
            Some(outsider.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {body}");
        assert_eq!(
            body["type"],
            "https://temps.sh/probs/insufficient-permissions"
        );
    }
}

#[tokio::test]
async fn a_reader_cannot_set_up_receiving() {
    let app = offline_app();
    let reader = api_key(vec![Permission::EmailDomainsRead]);
    for (method, uri) in [
        ("POST", "/email-inbound/setup/plan"),
        ("POST", "/email-inbound/domains"),
        ("PATCH", "/email-inbound/domains/1"),
        ("DELETE", "/email-inbound/domains/1"),
        ("POST", "/email-inbound/domains/1/round-trip"),
    ] {
        let (status, _, _) = send(
            &app,
            method,
            uri,
            body_for(method, uri),
            Some(reader.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
    }
}

#[tokio::test]
async fn deployment_tokens_cannot_administer_domains() {
    let app = offline_app();
    let (status, _, body) = send(
        &app,
        "GET",
        "/email-inbound/domains",
        None,
        Some(deployment_token(1)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn project_scoped_keys_cannot_use_the_instance_api() {
    // Receiving is administered across projects, so a key confined to one
    // project is refused here before any handler runs.
    let app = offline_app();
    for (method, uri) in AUTHENTICATED_ROUTES {
        let (status, _, body) = send(
            &app,
            method,
            uri,
            body_for(method, uri),
            Some(project_key(1)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(body["type"], "https://temps.sh/probs/api-key-scope-denied");
    }
}

#[tokio::test]
async fn the_sns_endpoint_rejects_garbage_and_foreign_topics() {
    let app = offline_app();
    let request = Request::builder()
        .method("POST")
        .uri("/t/webhook/ses-inbound")
        .body(Body::from("not json"))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // An envelope without a topic never reaches the database.
    let envelope = json!({
        "Type": "Notification",
        "MessageId": "m-1",
        "Message": "{}",
        "Timestamp": "2026-12-15T00:00:00.000Z",
        "Signature": "c2ln",
        "SignatureVersion": "2",
        "SigningCertURL": "https://sns.us-east-1.amazonaws.com/cert.pem"
    });
    let request = Request::builder()
        .method("POST")
        .uri("/t/webhook/ses-inbound")
        .body(Body::from(envelope.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[test]
fn every_error_maps_to_its_status() {
    use crate::aws::AwsCallError;
    let cases: Vec<(InboundError, StatusCode)> = vec![
        (
            InboundError::DomainNotFound { id: 4 },
            StatusCode::NOT_FOUND,
        ),
        (
            InboundError::AddressExists {
                domain: "in.example.com".into(),
                local_part: "support".into(),
            },
            StatusCode::CONFLICT,
        ),
        (
            InboundError::Validation {
                field: "local_part",
                reason: "empty".into(),
            },
            StatusCode::BAD_REQUEST,
        ),
        (
            InboundError::aws(
                "create the S3 bucket",
                "in.example.com",
                AwsCallError {
                    operation: "s3:CreateBucket",
                    code: Some("AccessDenied".into()),
                    message: "denied".into(),
                },
            ),
            StatusCode::BAD_GATEWAY,
        ),
        (
            InboundError::EditNotPermitted {
                inbound_domain_id: 3,
                domain: "in.example.com".into(),
            },
            StatusCode::FORBIDDEN,
        ),
        (
            InboundError::Database(sea_orm::DbErr::Custom("connection reset".into())),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ];
    for (error, status) in cases {
        let message = error.to_string();
        let problem = Problem::from(error);
        assert_eq!(problem.status_code, status, "{message}");
    }
}

// ── Against a real database ─────────────────────────────────────────────

async fn insert_project(db: &DatabaseConnection) -> i32 {
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "INSERT INTO projects(name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) \
                 VALUES('Other','','','.','main','dockerfile','other-{}',now(),now()) RETURNING id",
                uuid::Uuid::new_v4().simple()
            ),
        ))
        .await
        .unwrap()
        .unwrap();
    row.try_get("", "id").unwrap()
}

struct Live {
    _db: temps_test_utils::TestDatabase,
    fx: Fixture,
    aws: FakeAws,
    jobs: RecordingQueue,
    app: App,
    /// A project [`member`] cannot reach.
    other: i32,
}

impl Live {
    async fn new() -> Option<Self> {
        let test_db = database().await?;
        let db = test_db.db.clone();
        let settings = temps_config::AppSettings {
            external_url: Some(PUBLIC_URL.to_string()),
            ..Default::default()
        };
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO settings (id, data, created_at, updated_at) VALUES (1, $1, now(), now())
             ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data",
            [settings.to_json().into()],
        ))
        .await
        .unwrap();
        let fx = fixture(&db, None).await;
        let other = insert_project(&db).await;
        let aws = FakeAws::default();
        let jobs = RecordingQueue::default();
        let app = build(
            db.clone(),
            aws.clone(),
            jobs.clone(),
            Some(Arc::new(HiddenProjects(vec![other]))),
        );
        Some(Self {
            _db: test_db,
            fx,
            aws,
            jobs,
            app,
            other,
        })
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        auth: AuthContext,
    ) -> (StatusCode, HeaderMap, Value) {
        send(&self.app.router, method, uri, body, Some(auth)).await
    }

    async fn set_up(&self) -> Value {
        let (status, _, body) = self
            .send(
                "POST",
                "/email-inbound/domains",
                Some(json!({"email_domain_id": self.fx.email_domain.id})),
                admin(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Deliver one message to `to` through ingest, as SNS would.
    async fn deliver(&self, domain: &Value, to: &str) {
        let bucket = domain["bucket"].as_str().unwrap();
        let topic = domain["topic_arn"].as_str().unwrap();
        let key = format!("mail/{}", uuid::Uuid::new_v4());
        self.aws.put_object(bucket, &key, &multipart_message(to));
        let notification = receipt_json(
            &uuid::Uuid::new_v4().to_string(),
            &[to],
            bucket,
            &key,
            topic,
        );
        self.app.ingest.ingest(topic, &notification).await.unwrap();
    }
}

#[tokio::test]
async fn setting_up_a_domain_again_needs_write_permission() {
    let Some(live) = Live::new().await else {
        return;
    };
    let creator = api_key(vec![
        Permission::EmailDomainsRead,
        Permission::EmailDomainsCreate,
    ]);
    let setup =
        |days: i32| json!({"email_domain_id": live.fx.email_domain.id, "retention_days": days});

    // Creating receiving for a new domain needs only create.
    let (status, _, domain) = live
        .send(
            "POST",
            "/email-inbound/domains",
            Some(setup(30)),
            creator.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{domain}");
    assert_eq!(domain["retention_days"], 30);

    // Running it again would shorten what is already stored: refused.
    let (status, _, body) = live
        .send("POST", "/email-inbound/domains", Some(setup(1)), creator)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("email_domains:write"), "{body}");
    let id = domain["id"].as_i64().unwrap();
    let (_, _, after) = live
        .send(
            "GET",
            &format!("/email-inbound/domains/{id}"),
            None,
            admin(),
        )
        .await;
    assert_eq!(after["retention_days"], 30, "{after}");

    // With write permission it goes through.
    let editor = api_key(vec![
        Permission::EmailDomainsCreate,
        Permission::EmailDomainsWrite,
    ]);
    let (status, _, body) = live
        .send("POST", "/email-inbound/domains", Some(setup(7)), editor)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["retention_days"], 7);
}

#[tokio::test]
async fn setup_is_planned_applied_and_audited() {
    let Some(live) = Live::new().await else {
        return;
    };

    let (status, _, plan) = live
        .send(
            "POST",
            "/email-inbound/setup/plan",
            Some(json!({"email_domain_id": live.fx.email_domain.id})),
            admin(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(
        plan["webhook_url"],
        format!("{PUBLIC_URL}/api/t/webhook/ses-inbound")
    );
    assert_eq!(plan["rule_set"]["kind"], "create_and_activate");
    assert_eq!(
        plan["mx_record"]["value"],
        "inbound-smtp.us-east-1.amazonaws.com"
    );
    assert!(plan["blockers"].as_array().unwrap().is_empty(), "{plan}");
    // Planning changes nothing.
    assert!(live.audit_is_empty());
    assert!(live.aws.state.lock().unwrap().topics.is_empty());

    let domain = live.set_up().await;
    assert_eq!(domain["status"], "active");
    assert_eq!(domain["rule_set_owned_by_temps"], true);
    assert_eq!(
        live.app.audit.operations(),
        vec!["EMAIL_INBOUND_DOMAIN_SETUP".to_string()]
    );
    let record = live.app.audit.body("EMAIL_INBOUND_DOMAIN_SETUP");
    assert_eq!(record["domain"], "in.example.com");
    assert_eq!(record["status"], "active");

    let (status, _, capability) = live
        .send("GET", "/email-inbound/capability", None, admin())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(capability["configured"], true);
    assert_eq!(capability["active_domains"], 1);

    // Setting up the same domain twice is idempotent, not a conflict.
    live.set_up().await;
}

#[tokio::test]
async fn retention_changes_are_validated_and_audited() {
    let Some(live) = Live::new().await else {
        return;
    };
    let domain = live.set_up().await;
    let uri = format!("/email-inbound/domains/{}", domain["id"]);

    let (status, _, problem) = live
        .send("PATCH", &uri, Some(json!({"retention_days": 0})), admin())
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["field"], "retention_days");

    let (status, _, updated) = live
        .send("PATCH", &uri, Some(json!({"retention_days": 7})), admin())
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["retention_days"], 7);
    let record = live.app.audit.body("EMAIL_INBOUND_DOMAIN_UPDATED");
    assert_eq!(record["old_retention_days"], 30);
    assert_eq!(record["new_retention_days"], 7);
}

#[tokio::test]
async fn unknown_domains_are_problem_details_404s() {
    let Some(live) = Live::new().await else {
        return;
    };
    let (status, headers, problem) = live
        .send("GET", "/email-inbound/domains/987654", None, admin())
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        headers.get("content-type").unwrap(),
        "application/problem+json"
    );
    assert_eq!(problem["title"], "Receiving Domain Not Found");
    assert!(problem["detail"].as_str().unwrap().contains("987654"));
}

#[tokio::test]
async fn addresses_are_created_listed_updated_and_deleted() {
    let Some(live) = Live::new().await else {
        return;
    };
    let domain = live.set_up().await;
    let create_uri = format!("/email-inbound/domains/{}/addresses", domain["id"]);
    let project_id = live.fx.project_id;

    let (status, _, address) = live
        .send(
            "POST",
            &create_uri,
            Some(json!({"project_id": project_id, "local_part": "Support", "name": "Help"})),
            member(),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{address}");
    assert_eq!(address["address"], "support@in.example.com");

    let (status, _, problem) = live
        .send(
            "POST",
            &create_uri,
            Some(json!({"project_id": project_id, "local_part": "support"})),
            admin(),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(problem["title"], "Address Already Exists");

    // A member cannot give a project they cannot reach an address, and
    // does not see the one an administrator gave it.
    let (status, _, problem) = live
        .send(
            "POST",
            &create_uri,
            Some(json!({"project_id": live.other, "local_part": "billing"})),
            member(),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(
        problem["type"],
        "https://temps.sh/probs/project-access-denied"
    );
    let (status, _, hidden) = live
        .send(
            "POST",
            &create_uri,
            Some(json!({"project_id": live.other, "local_part": "billing"})),
            admin(),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{hidden}");
    let (_, _, list) = live
        .send("GET", "/email-inbound/addresses", None, member())
        .await;
    assert_eq!(list["total"], 1, "{list}");
    assert_eq!(list["page_size"], 20);
    let (_, _, list) = live
        .send("GET", "/email-inbound/addresses", None, admin())
        .await;
    assert_eq!(list["total"], 2, "{list}");

    let hidden_uri = format!("/email-inbound/addresses/{}", hidden["id"]);
    for method in ["PATCH", "DELETE"] {
        let (status, _, _) = live
            .send(
                method,
                &hidden_uri,
                Some(json!({"deliver_suspicious": true})),
                member(),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method}");
    }

    let address_uri = format!("/email-inbound/addresses/{}", address["id"]);
    let (status, _, updated) = live
        .send(
            "PATCH",
            &address_uri,
            Some(json!({"name": "", "deliver_suspicious": true})),
            member(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], Value::Null);
    assert_eq!(updated["deliver_suspicious"], true);

    let (status, _, _) = live.send("DELETE", &address_uri, None, member()).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        live.app.audit.operations(),
        vec![
            "EMAIL_INBOUND_DOMAIN_SETUP",
            "EMAIL_INBOUND_ADDRESS_CREATED",
            "EMAIL_INBOUND_ADDRESS_CREATED",
            "EMAIL_INBOUND_ADDRESS_UPDATED",
            "EMAIL_INBOUND_ADDRESS_DELETED",
        ]
    );
    let record = live.app.audit.body("EMAIL_INBOUND_ADDRESS_UPDATED");
    assert_eq!(record["old_name"], "Help");
    assert_eq!(record["new_name"], Value::Null);
    // The neighbour survives the delete.
    let (status, _, _) = live
        .send(
            "PATCH",
            &hidden_uri,
            Some(json!({"name": "still here"})),
            admin(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn received_mail_is_readable_only_by_who_reaches_its_project() {
    let Some(live) = Live::new().await else {
        return;
    };
    let domain = live.set_up().await;
    let addresses = format!("/email-inbound/domains/{}/addresses", domain["id"]);
    for (project_id, local_part) in [(live.fx.project_id, "support"), (live.other, "billing")] {
        let (status, _, body) = live
            .send(
                "POST",
                &addresses,
                Some(json!({"project_id": project_id, "local_part": local_part})),
                admin(),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    live.deliver(&domain, "support+ticket-9@in.example.com")
        .await;
    live.deliver(&domain, "billing@in.example.com").await;
    live.deliver(&domain, "nobody@in.example.com").await;
    assert_eq!(live.jobs.received().len(), 2);

    let (status, _, list) = live
        .send("GET", "/email-inbound/messages", None, member())
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["total"], 1, "{list}");
    let summary = &list["data"][0];
    assert_eq!(summary["plus_tag"], "ticket-9");
    assert!(summary.get("text_body").is_none(), "lists carry no bodies");
    let message_uri = format!(
        "/email-inbound/messages/{}",
        summary["id"].as_str().unwrap()
    );

    let (status, _, message) = live.send("GET", &message_uri, None, member()).await;
    assert_eq!(status, StatusCode::OK, "{message}");
    assert!(message["text_body"].as_str().unwrap().contains("424242"));
    let download = message["attachments"][0]["download_path"]
        .as_str()
        .unwrap()
        .trim_start_matches("/api")
        .to_string();

    let (status, headers, _) = live.send("GET", &download, None, member()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("attachment; filename="));
    assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");

    // The other project's message: listed for an administrator, missing for
    // the member, body and attachment included.
    let (_, _, all) = live
        .send("GET", "/email-inbound/messages", None, admin())
        .await;
    assert_eq!(all["total"], 2, "{all}");
    let hidden = all["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["project_id"] == live.other)
        .unwrap();
    let hidden_uri = format!("/email-inbound/messages/{}", hidden["id"].as_str().unwrap());
    for uri in [hidden_uri.clone(), format!("{hidden_uri}/attachments/1")] {
        let (status, _, problem) = live.send("GET", &uri, None, member()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(problem["title"], "Received Email Not Found");
    }
    let (status, _, _) = live
        .send(
            "GET",
            &format!("/email-inbound/messages?project_id={}", live.other),
            None,
            member(),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Unrouted mail is logged for the domain's administrators.
    let (status, _, unrouted) = live
        .send(
            "GET",
            &format!("/email-inbound/domains/{}/unrouted", domain["id"]),
            None,
            admin(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unrouted["total"], 1);
    assert_eq!(unrouted["data"][0]["recipient"], "nobody@in.example.com");

    // Stats count only the mail the caller reaches. The unrouted log is
    // domain-level: counted for whoever reads domains, never when looking at
    // one project.
    let (status, _, stats) = live
        .send("GET", "/email-inbound/stats", None, admin())
        .await;
    assert_eq!(status, StatusCode::OK, "{stats}");
    assert_eq!(stats["totals"]["received"], 2, "{stats}");
    assert_eq!(stats["unrouted"], 1, "{stats}");
    assert_eq!(stats["days"], 30);
    assert_eq!(stats["daily"].as_array().unwrap().len(), 30);
    assert!(stats["since"].as_str().unwrap().ends_with('Z'), "{stats}");
    let (_, _, stats) = live
        .send("GET", "/email-inbound/stats?days=7", None, member())
        .await;
    assert_eq!(stats["totals"]["received"], 1, "{stats}");
    assert_eq!(stats["daily"].as_array().unwrap().len(), 7);
    let (status, _, stats) = live
        .send(
            "GET",
            &format!("/email-inbound/stats?project_id={}", live.fx.project_id),
            None,
            admin(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{stats}");
    assert_eq!(stats["totals"]["received"], 1, "{stats}");
    assert!(stats["unrouted"].is_null(), "{stats}");
    let (status, _, _) = live
        .send(
            "GET",
            &format!("/email-inbound/stats?project_id={}", live.other),
            None,
            member(),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The verdict filter: the delivered mail passed every check.
    for (verdict, expected) in [("clean", 2), ("suspicious", 0), ("spam", 0)] {
        let (status, _, list) = live
            .send(
                "GET",
                &format!("/email-inbound/messages?verdict={verdict}"),
                None,
                admin(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["total"], expected, "{verdict}: {list}");
    }
    let (status, _, _) = live
        .send(
            "GET",
            "/email-inbound/messages?verdict=bogus",
            None,
            admin(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn deleting_a_domain_reports_what_stays_in_aws() {
    let Some(live) = Live::new().await else {
        return;
    };
    let domain = live.set_up().await;
    let (status, _, body) = live
        .send(
            "DELETE",
            &format!("/email-inbound/domains/{}", domain["id"]),
            None,
            admin(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let left = body["left_in_aws"].as_array().unwrap();
    assert!(
        left.iter().any(|v| v.as_str().unwrap().contains("bucket")),
        "{body}"
    );
    let record = live.app.audit.body("EMAIL_INBOUND_DOMAIN_DELETED");
    assert_eq!(record["domain"], "in.example.com");
}

#[tokio::test]
async fn the_sns_endpoint_refuses_topics_no_domain_uses() {
    let Some(live) = Live::new().await else {
        return;
    };
    live.set_up().await;
    let envelope = json!({
        "Type": "Notification",
        "MessageId": "m-1",
        "TopicArn": "arn:aws:sns:us-east-1:123456789012:someone-elses-topic",
        "Message": "{}",
        "Timestamp": "2026-12-15T00:00:00.000Z",
        "Signature": "c2ln",
        "SignatureVersion": "2",
        "SigningCertURL": "https://sns.us-east-1.amazonaws.com/cert.pem"
    });
    let request = Request::builder()
        .method("POST")
        .uri("/t/webhook/ses-inbound")
        .body(Body::from(envelope.to_string()))
        .unwrap();
    let response = live.app.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

impl Live {
    fn audit_is_empty(&self) -> bool {
        self.app.audit.operations().is_empty()
    }
}
